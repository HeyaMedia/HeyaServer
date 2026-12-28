use super::plan::{Action, DynamicRange, Plan, Profile, Rendition};
use crate::{
    accelerator::{self, Route},
    library::{probe, volume::MediaInput},
};
use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
};
use uuid::Uuid;

pub const SEGMENT: u64 = 4000;
const MAX_CHUNK: u64 = 32 << 20;
/// Tone mapped frames must not claim the source's HDR levels.
const DROP_HDR_METADATA: [&str; 2] = [
    "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA",
    "sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL",
];
/// How long before a segment a picture subtitle can begin and still show in it.
const SUBTITLE_PREROLL: u64 = 12_000;
const MAX_CACHE: usize = 128 << 20;
/// Copied video keeps the source rate, so its segments need more room.
const MAX_COPY_CHUNK: u64 = 128 << 20;
/// Samples in one AAC frame.
const FRAME: u64 = 1024;
/// How far before a converted piece its sound is read, so that the encoder and
/// the source's decoder are in full swing where the piece begins.
const SOUND_PREROLL: u64 = 400;
/// Shift MP4 times so that the decode time of the first B-frames stays positive.
const MP4_OFFSET: f64 = 1.0;
pub(super) static COPIES: Semaphore = Semaphore::const_new(4);

#[derive(Clone, Copy, Default)]
struct Filters {
    zscale: bool,
    /// jellyfin-ffmpeg's fast tone map on the processor.
    tonemapx: bool,
    vaapi: bool,
    overlay_vaapi: bool,
    scale_bitmap: bool,
}

async fn filters(plan: &Plan) -> Filters {
    if !plan.tone_map && !plan.burn_subtitle {
        return Filters::default();
    }
    static FILTERS: tokio::sync::Mutex<Option<(Instant, Filters)>> =
        tokio::sync::Mutex::const_new(None);
    let mut cached = FILTERS.lock().await;
    if let Some((until, filters)) = *cached
        && until > Instant::now()
    {
        return filters;
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-filters"]);
    let bytes = tokio::time::timeout(Duration::from_secs(3), probe::output(cmd, 256 << 10))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or_default();
    let list = String::from_utf8_lossy(&bytes);
    let has = |name| {
        list.lines()
            .any(|line| line.split_whitespace().nth(1) == Some(name))
    };
    let filters = Filters {
        zscale: has("zscale") && has("tonemap"),
        tonemapx: has("tonemapx"),
        vaapi: has("tonemap_vaapi") && has("scale_vaapi") && has("procamp_vaapi"),
        overlay_vaapi: has("overlay_vaapi") && has("scale_vaapi"),
        scale_bitmap: has("scale2ref"),
    };
    let ttl = if bytes.is_empty() { 30 } else { 300 };
    *cached = Some((Instant::now() + Duration::from_secs(ttl), filters));
    filters
}

// Without the filter, a Dolby Vision copy falls back to conversion.
async fn can_strip_dolby_vision() -> bool {
    static FOUND: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    FOUND
        .get_or_try_init(|| async {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-hide_banner", "-bsfs"]);
            let bytes = tokio::time::timeout(Duration::from_secs(3), probe::output(cmd, 256 << 10))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .unwrap_or_default();
            let list = String::from_utf8_lossy(&bytes);
            let has = |name| list.lines().any(|line| line.trim() == name);
            (has("dovi_rpu") && has("filter_units"))
                .then_some(())
                .ok_or(())
        })
        .await
        .is_ok()
}

fn input(
    program: &Path,
    path: &MediaInput,
    start: u64,
    route: Option<&Route>,
    native: Option<(&str, &str)>,
    tone_map: bool,
) -> Command {
    let threads = if tone_map {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        (cpus / accelerator::active_jobs().max(1) as usize).clamp(2, 10)
    } else {
        2
    }
    .to_string();
    let mut cmd = Command::new(program);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-abort_on",
        "empty_output",
        "-filter_threads",
        &threads,
        "-filter_complex_threads",
        &threads,
        "-threads",
        "2",
    ]);
    if let Some(route) = route {
        route.input(&mut cmd, native.is_some());
    }
    if let Some((format, _)) = native {
        cmd.args(["-hwaccel_output_format", format]);
    }
    source(&mut cmd, path, start);
    cmd
}

/// Read the file from `start` milliseconds on.
fn source(cmd: &mut Command, path: &MediaInput, start: u64) {
    cmd.args([
        "-protocol_whitelist",
        path.protocols(),
        "-format_whitelist",
        probe::FORMATS,
        "-ss",
        &format!("{:.3}", start as f64 / 1000.),
        "-i",
    ])
    .arg(path);
}

/// Read what the calibration samples will read, without converting it. The
/// first read of a large source on a share can take longer than a whole sample,
/// and every path would fail for that reason alone. The loopback or the system
/// keeps the blocks, so the samples then time decoding, filtering and encoding.
async fn warm(path: &MediaInput, work: Segment<'_>) {
    let Some(video) = work.plan.video else {
        return;
    };
    if accelerator::calibrated(&work.workload()) {
        return;
    }
    let mut cmd = input(Path::new("ffmpeg"), path, work.start, None, None, false);
    cmd.args(["-map", &format!("0:{video}")]);
    if let Some(audio) = work.plan.audio {
        cmd.args(["-map", &format!("0:{audio}")]);
    }
    cmd.args(["-c", "copy", "-t", "2", "-f", "null", "-"]);
    // A failure shows in the samples.
    let _ = probe::output_with_timeout(cmd, 4096, Duration::from_secs(30)).await;
}

#[derive(Clone, Copy)]
struct Segment<'a> {
    plan: &'a Plan,
    rendition: Rendition,
    start: u64,
    end: u64,
    /// Where MP4 segment reading begins, at or before the segment.
    preroll: u64,
    /// The segment reaches the end of the file.
    last: bool,
    /// Write MP4 fragments with source times, for `mp4::fragments` to cut.
    cut: bool,
    filters: Filters,
}

impl Segment<'_> {
    /// One piece of a converted film. Pieces are made apart from each other and
    /// play as one stream: they share the clock of the file, and each keeps only
    /// the pictures and the sound frames that begin inside it.
    fn joined(self) -> bool {
        joins(self.plan) && !self.cut
    }

    /// The rate of converted sound in pieces. Its frames need one for the file.
    fn sound_rate(self) -> u64 {
        self.plan.audio_sample_rate.map_or(48_000, u64::from)
    }

    /// The first sound frame that begins at or after `ms`.
    fn frame_at(self, ms: u64) -> u64 {
        (ms * self.sound_rate()).div_ceil(1000 * FRAME)
    }

    /// Put the sound on the frames of the whole file, from the frame `first` on.
    fn on_frames(self, first: u64) -> String {
        let rate = self.sound_rate();
        let mut filter = String::new();
        // Matroska rounds times to milliseconds, so two pieces can place the
        // same sound a little apart. Frames of a known length undo that.
        let source = match self.plan.audio_codec.as_str() {
            "aac" => 1024,
            "ac3" | "eac3" => 1536,
            "dts" | "dca" => 512,
            "mp3" => 1152,
            "opus" => 960,
            "flac" => 4096,
            _ => 0,
        };
        if source > 0 {
            let exact = format!("(round((PTS+S)/{source})*{source}-S)");
            filter = format!("asetpts='if(lt(abs({exact}-PTS),0.0012*SR),{exact},PTS)',");
        }
        // The first one changes the rate and closes gaps. It leaves a start that
        // is a little off as it is, so cut to the sample and fill to the sample.
        let first = first * FRAME;
        filter.push_str(&format!(
            "aresample={rate}:async=1,atrim=start_pts={first},\
             aresample=async=1:min_comp=0:min_hard_comp=0:first_pts={first}"
        ));
        filter
    }

    fn workload(self) -> String {
        let p = self.plan;
        let r = self.rendition;
        let mux = if p.fragmented() { "fmp4" } else { "ts" };
        let filter = if p.tone_map || p.deinterlace || p.burn_subtitle {
            "cpu-filter"
        } else {
            "scale"
        };
        let audio = if p.copy_audio { "copy" } else { "aac" };
        format!(
            "{}/{mux}/h264/{}x{}/{}/{filter}/zscale={}/tonemapx={}/vaapi-tone={}/vaapi-sub={}/metal-hdr={}/{audio}-{}ch",
            p.workload,
            r.width,
            r.height,
            r.kbps,
            self.filters.zscale,
            self.filters.tonemapx,
            self.filters.vaapi,
            self.filters.overlay_vaapi,
            metal_hdr(p).is_some(),
            p.channels
        )
    }
}

/// Whether pieces continue each other without a new start of the player's clock.
pub(super) fn joins(plan: &Plan) -> bool {
    !plan.fragmented() && (!plan.copies_video() || plan.cuts_fragments())
}

/// HDR10, also as the base layer of Dolby Vision. Why the plan converts the
/// video does not matter: the tone map ignores the Dolby Vision data.
fn hdr10_layer(plan: &Plan) -> bool {
    plan.tone_map && plan.workload.contains("/smpte2084/") && !plan.reshapes_dolby_vision()
}

/// HDR10 that any hardware tone map may convert.
fn plain_hdr10(plan: &Plan) -> bool {
    hdr10_layer(plan) && plan.source_dynamic_range != Some(DynamicRange::DolbyVision)
}

/// The FFmpeg with a Metal tone map, when it is installed and the source is HDR10.
/// The common FFmpeg has none, so its VideoToolbox path converts on the processor.
fn metal_hdr(plan: &Plan) -> Option<accelerator::Reshaper> {
    plain_hdr10(plan)
        .then(accelerator::reshaper)
        .flatten()
        .filter(|program| program.metal)
}

fn segment(path: &MediaInput, work: Segment<'_>, route: Option<&Route>, sample: bool) -> Command {
    let Segment {
        plan,
        rendition,
        start,
        end,
        preroll,
        last,
        cut,
        filters: available,
    } = work;
    // A restarted MP4 stream that copies video starts on the keyframe at `start`.
    let resumed = plan.fragmented() && plan.action != Action::Transcode && start > 0;
    let joined = work.joined();
    let until = if sample {
        start + accelerator::SAMPLE_SECONDS * 1000
    } else if last {
        // The length can be rounded down.
        end + 1000
    } else {
        end
    };
    let audio_rate = if plan.video.is_some() && !plan.copy_audio {
        (rendition.kbps / 4).clamp(48, 160)
    } else {
        rendition.kbps.min(160)
    };
    // Profile 5 runs on another FFmpeg, which the plan found present.
    let reshaper = plan
        .reshapes_dolby_vision()
        .then(accelerator::reshaper)
        .flatten();
    let hdr10 = plain_hdr10(plan);
    let metal = metal_hdr(plan);
    // Only OpenCL can do that on a VA-API card. What it can was asked of the
    // common FFmpeg.
    let reshapes_on_card = reshaper
        .as_ref()
        .is_some_and(|reshaper| reshaper.program == Path::new("ffmpeg"))
        && available.vaapi
        && route.is_some_and(Route::opencl);
    let native = route
        .filter(|_| !plan.deinterlace && rendition.width > 0)
        .filter(|route| {
            !plan.burn_subtitle
                || available.overlay_vaapi
                    && (reshaper.is_none() || reshapes_on_card)
                    && route.native_vaapi().is_some()
        })
        .and_then(|route| {
            let videotoolbox = || {
                route
                    .native_scale()
                    .filter(|(format, _)| *format == "videotoolbox_vld")
            };
            if reshapes_on_card {
                route.native_vaapi()
            } else if let Some(reshaper) = &reshaper {
                videotoolbox().filter(|_| reshaper.metal)
            } else if !plan.tone_map {
                route.native_scale()
            } else if metal.is_some() && videotoolbox().is_some() {
                videotoolbox()
            } else if available.vaapi && (hdr10 || route.opencl() && hdr10_layer(plan)) {
                route.native_vaapi()
            } else {
                None
            }
        });
    let seek = if cut || resumed {
        preroll
    } else if joined {
        // Transport streams have no index, so a seek can land between keyframes.
        start.saturating_sub(if plan.container == "mpegts" {
            12_000
        } else {
            SOUND_PREROLL + 100
        })
    } else {
        start
    };
    // HDR10 moves to the other FFmpeg only for the path that tone maps on Metal.
    let other = reshaper.or_else(|| metal.filter(|_| native.is_some()));
    let program = other
        .as_ref()
        .map_or(Path::new("ffmpeg"), |r| r.program.as_path());
    let mut cmd = input(program, path, seek, route, native, plan.tone_map);
    let burned = plan.subtitle.filter(|_| plan.burn_subtitle);
    // Bitmap events can begin before this segment. Only they are read from
    // earlier on, by an input of their own: the video converts nothing extra.
    let early = start.min(SUBTITLE_PREROLL);
    if burned.is_some() {
        source(&mut cmd, path, start - early);
    }
    if cut || resumed || joined {
        // Keep source times, so separate processes share one timeline.
        cmd.args(["-copyts", "-start_at_zero"]);
    }
    // Input seeking rewinds to the preceding video keyframe. The decoder
    // discards pre-roll, but copied AAC packets otherwise start too early.
    if start > 0 && route.is_some() && plan.audio.is_some() && plan.copy_audio && !cut && !joined {
        cmd.args(["-ss", "0"]);
    }
    if let Some(video) = plan.video {
        if let Some(route) = route {
            let mut filters = Vec::new();
            filters.extend(plan.copy.missing_colors.clone());
            if plan.deinterlace {
                filters.push("yadif".to_string());
            }
            if joined {
                filters.push(format!(
                    "trim=start={:.3}:end={:.3}",
                    start as f64 / 1000.,
                    until as f64 / 1000.
                ));
                // Exact times. The rate of the film would round them.
                cmd.args(["-enc_time_base:v", "1:90000"]);
            }
            // Scale high-bit-depth frames before the tone map, and any frames
            // before bitmap subtitles, which are fitted to the final size.
            let early_scale =
                native.is_none() && (plan.tone_map || plan.burn_subtitle) && rendition.width > 0;
            let on_card = native.is_some_and(|(format, _)| format == "vaapi");
            let opencl = on_card && plan.tone_map && route.opencl();
            if opencl {
                filters.push(format!(
                    "scale_vaapi=w={}:h={}:format=p010,setsar=1",
                    rendition.width, rendition.height
                ));
            }
            if early_scale {
                filters.push(format!(
                    "scale={}:{},setsar=1",
                    rendition.width, rendition.height
                ));
            }
            if plan.tone_map {
                let on_opencl = accelerator::opencl_tone_map(plan.reshapes_dolby_vision());
                let tone_map = if opencl {
                    &on_opencl
                } else if other.is_some() {
                    if native.is_some() {
                        // Scale first: the Metal tone map follows below.
                        ""
                    } else {
                        "tonemapx=tonemap=bt2390:t=bt709:m=bt709:p=bt709:r=tv:format=yuv420p"
                    }
                } else if native.is_some() {
                    // This filter alone turns shadows black.
                    "procamp_vaapi=b=16:c=1,tonemap_vaapi=format=nv12:p=bt709:t=bt709:m=bt709"
                } else if available.tonemapx {
                    "tonemapx=tonemap=bt2390:t=bt709:m=bt709:p=bt709:r=tv:format=yuv420p:apply_dovi=0"
                } else if available.zscale {
                    "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=mobius:desat=2,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                } else {
                    "scale=out_transfer=linear,format=gbrpf32le,tonemap=mobius:desat=2,scale=out_primaries=bt709:out_transfer=bt709:out_color_matrix=bt709:out_range=tv,format=yuv420p"
                };
                if !tone_map.is_empty() {
                    filters.push(tone_map.into());
                    filters.extend(DROP_HDR_METADATA.map(String::from));
                }
                cmd.args([
                    "-color_primaries",
                    "bt709",
                    "-color_trc",
                    "bt709",
                    "-color_range",
                    "tv",
                ]);
                // FFmpeg adds a software scaler for this option, which refuses
                // VA-API frames. Their tone map sets the color space itself.
                if !on_card && (native.is_none() || other.is_some()) {
                    cmd.args(["-colorspace", "bt709"]);
                }
            }
            if on_card && !opencl {
                // H.264 encoders on a graphics card refuse 10-bit frames.
                filters.push(format!(
                    "scale_vaapi=w={}:h={}:format=nv12,setsar=1",
                    rendition.width, rendition.height
                ));
            }
            let bitmaps = burned.map(|subtitle| {
                let early = if joined { 0. } else { early as f64 / 1000. };
                format!("[1:{subtitle}]setpts=PTS-{early:.3}/TB")
            });
            let prefix = if let Some(bitmaps) = &bitmaps
                && rendition.width > 0
            {
                let (w, h) = (rendition.width, rendition.height);
                // DVD and DVB bitmaps cover the coded picture. Those of a
                // Blu-ray cover its whole screen, also when the file leaves out
                // the black bars: keep their shape, at the bottom.
                let fit = if plan.workload.contains("/sub=dvd_subtitle/")
                    || plan.workload.contains("/sub=dvb_subtitle/")
                {
                    format!("scale={w}:{h},format=bgra")
                } else {
                    format!(
                        "scale={w}:{h}:force_original_aspect_ratio=decrease,format=bgra,pad={w}:{h}:(ow-iw)/2:oh-ih:color=black@0:eval=frame"
                    )
                };
                let (upload, overlay) = if on_card {
                    (",hwupload", "overlay_vaapi")
                } else {
                    ("", "overlay")
                };
                let prefix = format!(
                    "[0:{video}]{}[base];{bitmaps},{fit}{upload}[bitmap];[base][bitmap]",
                    filters.join(",")
                );
                filters.clear();
                filters.push(format!("{overlay}=eof_action=pass:shortest=0:repeatlast=0"));
                Some(prefix)
            } else if let Some(bitmaps) = &bitmaps {
                if filters.is_empty() {
                    filters.push("null".into());
                }
                // DVD and DVB can describe a smaller bitmap canvas than
                // the coded picture. Align both before resizing the result.
                let overlay = if available.scale_bitmap
                    && (plan.workload.contains("/sub=dvd_subtitle/")
                        || plan.workload.contains("/sub=dvb_subtitle/"))
                {
                    "[raw][base]scale2ref=w=iw:h=ih[bitmap][picture];[picture][bitmap]"
                } else {
                    "[base][raw]"
                };
                let prefix = format!(
                    "[0:{video}]{}[base];{bitmaps}[raw];{overlay}",
                    filters.join(",")
                );
                filters.clear();
                filters.push("overlay=eof_action=pass:shortest=0:repeatlast=0".into());
                Some(prefix)
            } else {
                None
            };
            if on_card {
                // Scaled above.
            } else if let Some((_, filter)) = native {
                let eight_bit = if filter == "scale_cuda" {
                    ":format=nv12"
                } else {
                    ""
                };
                filters.push(format!(
                    "{filter}=w={}:h={}{eight_bit}",
                    rendition.width, rendition.height
                ));
                filters.push("setsar=1".into());
                if other.is_some() {
                    filters.push(
                        "tonemap_videotoolbox=tonemap=bt2390:t=bt709:m=bt709:p=bt709:r=tv:format=nv12"
                            .into(),
                    );
                    filters.extend(DROP_HDR_METADATA.map(String::from));
                }
            } else if rendition.width > 0 && !early_scale {
                filters.push(format!(
                    "scale={}:{},setsar=1",
                    rendition.width, rendition.height
                ));
            } else if !early_scale {
                let max_width = if plan.tone_map { 1920 } else { 3840 };
                filters.push(format!(
                    "scale='min(iw,{max_width})':'min(ih,{})':force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1",
                    rendition.height.max(2)
                ));
            }
            route.video(&mut cmd, &mut filters, native.is_some());
            if let Some(prefix) = prefix {
                cmd.args([
                    "-filter_complex",
                    &format!("{prefix}{}[out]", filters.join(",")),
                    "-map",
                    "[out]",
                ]);
            } else {
                cmd.args(["-map", &format!("0:{video}"), "-vf", &filters.join(",")]);
            }
            let reserve = if plan.audio.is_some() { audio_rate } else { 0 };
            let budget = rendition.kbps.saturating_sub(reserve).clamp(96, 24000);
            let rate = format!("{budget}k");
            cmd.args([
                "-b:v",
                &rate,
                "-maxrate",
                &rate,
                "-bufsize",
                &format!("{}k", budget),
                "-profile:v",
                "high",
                "-g",
                "96",
                "-bf",
                "0",
            ]);
        } else {
            cmd.args(["-map", &format!("0:{video}"), "-c:v", "copy"]);
            if plan.video_codec == "hevc" {
                cmd.args(["-tag:v", "hvc1"]);
            }
            let mut bitstream = Vec::new();
            if resumed {
                bitstream.push(drop_before(start));
            }
            if plan.copy.dolby_strip {
                // Type 63 holds the profile 7 enhancement layer.
                bitstream.push("filter_units=remove_types=63,dovi_rpu=strip=1".into());
            }
            if !bitstream.is_empty() {
                cmd.args(["-bsf:v", &bitstream.join(",")]);
            }
        }
    }
    if let Some(audio) = plan.audio {
        cmd.args(["-map", &format!("0:{audio}")]);
        if plan.copy_audio {
            cmd.args(["-c:a", "copy"]);
            if resumed {
                // A custom filter stops FFmpeg from adding the AAC one that
                // transport stream sources need.
                let adts = if plan.audio_codec == "aac" {
                    ",aac_adtstoasc"
                } else {
                    ""
                };
                cmd.args(["-bsf:a", &format!("{}{adts}", drop_before(start))]);
            } else if joined {
                cmd.args([
                    "-bsf:a",
                    &format!(
                        "noise=drop=lt(pts*tb\\,{:.3})+gte(pts*tb\\,{:.3})",
                        start as f64 / 1000.,
                        until as f64 / 1000.
                    ),
                ]);
            }
        } else {
            if resumed {
                cmd.args(["-af", &format!("atrim=start={:.3}", start as f64 / 1000.)]);
            }
            cmd.args([
                "-c:a",
                "aac",
                "-ac",
                &plan.channels.to_string(),
                "-b:a",
                &format!("{audio_rate}k"),
            ]);
            if joined {
                // An AAC frame is made of its own samples and those before it.
                // Encode some frames more at both ends and leave them out.
                let (from, to) = (work.frame_at(start), work.frame_at(until));
                let before = (SOUND_PREROLL * work.sound_rate() / 1000 / FRAME).clamp(1, 6);
                cmd.args([
                    "-af",
                    &format!(
                        "{},atrim=end_pts={}",
                        work.on_frames(from.saturating_sub(before)),
                        (to + 4) * FRAME
                    ),
                    "-bsf:a",
                    &format!(
                        "noise=drop=lt(pts\\,{})+gte(pts\\,{})",
                        from * FRAME,
                        to * FRAME
                    ),
                ]);
            } else if cut {
                cmd.args(["-af", &work.on_frames(work.frame_at(preroll))]);
            } else if plan.video.is_some() && !resumed && (start > 0 || plan.burn_subtitle) {
                cmd.args(["-af", "aresample=async=1:first_pts=0"]);
            }
            if joined || cut {
                cmd.args(["-ar", &work.sound_rate().to_string()]);
            } else if let Some(rate) = plan.audio_sample_rate {
                cmd.args(["-ar", &rate.to_string()]);
            }
        }
    }
    cmd.args(["-map_metadata", "-1", "-map_chapters", "-1", "-sn", "-dn"]);
    if joined {
        // Copied sound ends here. The filters end the rest.
        cmd.args(["-to", &format!("{:.3}", until as f64 / 1000. + 1.)]);
    }
    if sample && joined {
        cmd.args(["-f", "null", "-"]);
    } else if sample {
        // Long enough that decoding and filtering outweigh starting a device.
        let seconds = accelerator::SAMPLE_SECONDS.to_string();
        cmd.args(["-t", &seconds, "-f", "null", "-"]);
    } else if cut {
        // Read past the next boundary so the last fragment here is complete.
        if !last {
            cmd.args([
                "-to",
                &format!(
                    "{:.3}",
                    end as f64 / 1000. + plan.copy.origin_us as f64 / 1e6 + 1.
                ),
            ]);
        }
        cmd.args([
            "-output_ts_offset",
            &format!("{MP4_OFFSET:.3}"),
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-avoid_negative_ts",
            "disabled",
            "-use_editlist",
            "0",
            "-movflags",
            "+empty_moov+delay_moov+default_base_moof+frag_keyframe+frag_discont+skip_trailer",
            "-f",
            "mp4",
            "pipe:1",
        ]);
    } else if plan.fragmented() {
        if resumed {
            cmd.args([
                "-output_ts_offset",
                &format!("-{:.3}", start as f64 / 1000.),
            ]);
        }
        cmd.args([
            "-movflags",
            "+empty_moov+default_base_moof+frag_keyframe+skip_trailer",
            "-frag_duration",
            "1000000",
            "-flush_packets",
            "1",
            "-f",
            "mp4",
            "pipe:1",
        ]);
    } else if joined {
        cmd.args([
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-avoid_negative_ts",
            "disabled",
            // Each piece counts its packets from zero.
            "-mpegts_flags",
            "+resend_headers+initial_discontinuity",
            "-f",
            "mpegts",
            "pipe:1",
        ]);
    } else {
        cmd.args([
            "-t",
            &format!("{:.3}", (end - start) as f64 / 1000.),
            "-output_ts_offset",
            &format!("{:.3}", start as f64 / 1000.),
            "-muxdelay",
            "0",
            "-mpegts_flags",
            "+resend_headers",
            "-f",
            "mpegts",
            "pipe:1",
        ]);
    }
    cmd
}

// Copied video must start at a real random access point. Use a transcoded
// timeline when the source has sparse, missing or unreadable keyframes.
pub(super) async fn keyframes(
    path: &MediaInput,
    video: u32,
    duration: u64,
    budget: Duration,
) -> Result<Vec<i64>> {
    let _slot = COPIES.acquire().await?;
    let mut command = crate::background::tool("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            path.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-select_streams",
            &video.to_string(),
            "-show_entries",
            "packet=pts_time,flags",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(path);
    let bytes = probe::output_or_reason(command, 16 << 20, budget)
        .await
        .context("no keyframe index")?;
    let mut offsets = vec![0];
    let mut first = None;
    for line in std::str::from_utf8(&bytes)?.lines() {
        let Some((pts, flags)) = line.split_once(',') else {
            continue;
        };
        if !flags.starts_with('K') {
            continue;
        }
        let Ok(t) = pts.parse::<f64>() else {
            continue;
        };
        let origin = *first.get_or_insert(t);
        let ms = ((t - origin) * 1000.).round() as i64;
        if ms >= offsets.last().unwrap() + SEGMENT as i64 - 50 && ms < duration as i64 - 150 {
            offsets.push(ms);
        }
    }
    offsets.push(duration as i64);
    ensure!(first.is_some(), "no usable keyframe timestamps");
    Ok(offsets)
}

pub async fn boundaries(
    path: &MediaInput,
    plan: &mut Plan,
    profile: &Profile,
    file: Uuid,
    stamp: &str,
) -> Result<Vec<i64>, &'static str> {
    if plan.copy.dolby_strip && !can_strip_dolby_vision().await {
        plan.convert_video(profile, "dolby_vision")?;
    }
    let near = path.near().await;
    let near = near.as_ref().unwrap_or(path);
    if plan.fragmented() {
        // A copy can only start on a keyframe. Report the one that is used.
        if let Some(video) = plan.video
            && plan.action != Action::Transcode
            && plan.stream_start_ms > 0
        {
            match keyframe_before(near, video, plan.stream_start_ms).await {
                Some(start) => plan.stream_start_ms = start,
                None => plan.convert_video(profile, "precise_seek")?,
            }
        }
        return Ok(vec![]);
    }
    if plan.action == Action::Direct {
        return Ok(vec![]);
    }
    if let Some(video) = plan.video
        && plan.action != Action::Transcode
    {
        let index = super::prepared::Video::new(file, stamp, video, plan.duration_ms);
        let budget = Duration::from_secs(15);
        // Remember sparse indexes too, so another play can choose the safe
        // transcode fallback without walking the same packets again.
        if let Ok(Ok(v)) = tokio::time::timeout(budget, index.boundaries(path, budget)).await
            && v.windows(2).all(|p| p[1] - p[0] <= 12_000)
        {
            if !plan.cuts_fragments() {
                return Ok(v);
            }
            // Allow a quarter above the average rate for the longest segment.
            let longest = v.windows(2).map(|p| p[1] - p[0]).max().unwrap_or(0) as u64;
            let bytes = u64::from(plan.copy.source_kbps.unwrap_or(0)) * longest / 8;
            if bytes + bytes / 4 > MAX_COPY_CHUNK {
                plan.convert_video(profile, "segment_size")?;
            } else if let Some(origin) = keyframe_origin(near, video).await {
                plan.copy.origin_us = origin;
                return Ok(v);
            } else {
                plan.keyframe_fallback(profile)?;
            }
        } else {
            plan.keyframe_fallback(profile)?;
        }
    }
    let mut times: Vec<_> = (0..plan.duration_ms)
        .step_by(SEGMENT as usize)
        .map(|v| v as i64)
        .collect();
    if times.len() > 1 && plan.duration_ms - (*times.last().unwrap() as u64) < 250 {
        times.pop();
    }
    // Keep later four-second boundaries aligned across renditions. Deliver
    // the first second promptly on expensive SDR conversions.
    if plan.tone_map && plan.height >= 720 && plan.duration_ms >= SEGMENT {
        times.insert(1, 1000);
    }
    times.push(plan.duration_ms as i64);
    Ok(times)
}

// Seek boundaries count from the first keyframe, but FFmpeg times count from
// the start of the file. MP4 segment selection needs the difference.
async fn keyframe_origin(path: &MediaInput, video: u32) -> Option<u64> {
    let _slot = COPIES.acquire().await.ok()?;
    let mut command = crate::background::tool("ffprobe");
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            path.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-select_streams",
            &video.to_string(),
            "-read_intervals",
            "%+#200",
            "-show_entries",
            "packet=pts_time,flags:format=start_time",
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
    let bytes = probe::output_with_timeout(command, 1 << 20, Duration::from_secs(10))
        .await
        .ok()??;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let seconds = |v: &serde_json::Value| v.as_str()?.parse::<f64>().ok();
    let first = value["packets"].as_array()?.iter().find_map(|packet| {
        packet["flags"]
            .as_str()?
            .starts_with('K')
            .then(|| seconds(&packet["pts_time"]))?
    })?;
    let start = seconds(&value["format"]["start_time"]).unwrap_or(0.);
    Some(((first - start).max(0.) * 1e6).round() as u64)
}

// Video before the keyframe would not decode, so a restarted copy drops it.
fn drop_before(start: u64) -> String {
    format!(
        "noise=drop=lt(pts*tb\\,{:.3})",
        start as f64 / 1000. - 0.002
    )
}

/// The last keyframe at or before `at_ms`, found with a few one-packet reads.
/// `None` leaves the restart to conversion.
async fn keyframe_before(path: &MediaInput, video: u32, at_ms: u64) -> Option<u64> {
    let _slot = COPIES.acquire().await.ok()?;
    let read = async |interval: Option<String>| -> Option<serde_json::Value> {
        let mut command = crate::background::tool("ffprobe");
        command.args([
            "-v",
            "error",
            "-protocol_whitelist",
            path.protocols(),
            "-format_whitelist",
            probe::FORMATS,
            "-select_streams",
            &video.to_string(),
            "-of",
            "json",
        ]);
        match interval {
            Some(interval) => command.args([
                "-read_intervals",
                &interval,
                "-show_entries",
                "packet=pts_time,flags",
            ]),
            None => command.args(["-show_entries", "format=start_time"]),
        };
        command.arg("-i").arg(path);
        let bytes = probe::output_with_timeout(command, 1 << 20, Duration::from_secs(5))
            .await
            .ok()??;
        serde_json::from_slice(&bytes).ok()
    };
    let seconds = |v: &serde_json::Value| v.as_str()?.parse::<f64>().ok();
    let start = seconds(&read(None).await?["format"]["start_time"]).unwrap_or(0.);
    let at = start + at_ms as f64 / 1000.;
    // A seek can land after the position when decode and display order differ.
    for back in [0., 3., 10.] {
        let value = read(Some(format!("{:.3}%+#1", (at - back).max(0.)))).await?;
        let packet = &value["packets"][0];
        let Some(time) = seconds(&packet["pts_time"]) else {
            continue;
        };
        let key = packet["flags"].as_str().is_some_and(|f| f.starts_with('K'));
        // Longer gaps would replay too much.
        if key && time <= at + 0.001 && at - time <= 12. {
            return Some(((time - start).max(0.) * 1000.).round() as u64);
        }
    }
    None
}

/// Put one segment's MP4 fragments into MPEG-TS, on the playlist's timeline.
async fn transport_stream(mut input: Vec<u8>, media: Vec<u8>, offset: f64) -> Result<Vec<u8>> {
    input.extend(media);
    let mut command = Command::new("ffmpeg");
    command.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "pipe",
        "-copyts",
        "-f",
        "mp4",
        "-i",
        "pipe:0",
        "-map",
        "0",
        "-c",
        "copy",
        // A segment can open on a keyframe that is not an IDR picture, so
        // repeat the decoder parameters on every keyframe.
        "-bsf:v",
        "h264_mp4toannexb,dump_extra=freq=keyframe",
        "-output_ts_offset",
        &format!("{:.3}", -offset),
        "-muxdelay",
        "0",
        "-muxpreload",
        "0",
        // A shift of one segment alone would make it overlap the next.
        "-avoid_negative_ts",
        "disabled",
        "-mpegts_flags",
        "+resend_headers+initial_discontinuity",
        "-f",
        "mpegts",
        "pipe:1",
    ]);
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start segment muxer")?;
    let mut stdin = child.stdin.take().context("missing muxer input")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing muxer output")?
        .take(MAX_COPY_CHUNK + 1);
    tokio::time::timeout(Duration::from_secs(30), async {
        let write = async move {
            stdin.write_all(&input).await?;
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).await?;
            ensure!(
                output.len() as u64 <= MAX_COPY_CHUNK,
                "segment exceeds size limit"
            );
            Ok::<_, anyhow::Error>(output)
        };
        let ((), output) = tokio::try_join!(write, read)?;
        ensure!(child.wait().await?.success(), "segment failed");
        Ok(output)
    })
    .await
    .context("segment muxer timed out")?
}

/// The media playlist for copied video in MP4. Times continue across segments.
pub fn playlist_mp4(times: &[i64], ticket: &str) -> String {
    use std::fmt::Write as _;
    let target = times.windows(2).map(|p| p[1] - p[0]).max().unwrap_or(0);
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"segments/init.mp4?ticket={ticket}\"\n",
        (target + 999) / 1000
    );
    for (n, p) in times.windows(2).enumerate() {
        let seconds = (p[1] - p[0]) as f64 / 1000.;
        let _ = writeln!(
            text,
            "#EXTINF:{seconds:.3},\nsegments/{n}.m4s?ticket={ticket}"
        );
    }
    text.push_str("#EXT-X-ENDLIST\n");
    text
}

/// A master playlist that declares the codecs and range of copied video.
pub fn master_mp4(plan: &Plan, times: &[i64], first: &Chunk, ticket: &str) -> Result<String> {
    let mut codecs = super::mp4::video_codec(&first.init).context("unknown video codec")?;
    if let Some(audio) = &plan.copy.audio_codec {
        codecs.push(',');
        codecs.push_str(audio);
    }
    let duration = times
        .get(1)
        .context("missing segment")?
        .saturating_sub(times[0])
        .max(1) as u64;
    // Bits per millisecond equal kilobits per second.
    let observed = first.data.len() as u64 * 8 / duration * 1000;
    let average = u64::from(plan.copy.source_kbps.unwrap_or(0)) * 1250;
    let bandwidth = observed.max(average).max(1);
    let output = plan.output.as_ref().context("missing output")?;
    let size = output
        .width
        .zip(output.height)
        .map_or_else(String::new, |(w, h)| format!(",RESOLUTION={w}x{h}"));
    let range = match output.dynamic_range {
        Some(DynamicRange::Hdr10) => "PQ",
        Some(DynamicRange::Hlg) => "HLG",
        _ => "SDR",
    };
    Ok(format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},CODECS=\"{codecs}\"{size},VIDEO-RANGE={range}\nindex.m3u8?ticket={ticket}&rendition=0\n"
    ))
}

pub fn master(renditions: &[Rendition], ticket: &str) -> String {
    use std::fmt::Write as _;
    let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for (n, rendition) in renditions.iter().enumerate() {
        let _ = writeln!(
            text,
            "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={}x{}\nindex.m3u8?ticket={ticket}&rendition={n}",
            rendition.bandwidth(),
            rendition.width,
            rendition.height,
        );
    }
    text
}

/// The media playlist for pieces in MPEG-TS. Times continue across `joined` ones.
pub fn playlist(
    times: &[i64],
    ticket: &str,
    variant: Option<usize>,
    independent: bool,
    joined: bool,
) -> String {
    let target = times.windows(2).map(|p| p[1] - p[0]).max().unwrap_or(0);
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n",
        (target + 999) / 1000
    );
    if independent {
        text.push_str("#EXT-X-INDEPENDENT-SEGMENTS\n");
    }
    let query = variant.map_or_else(
        || format!("ticket={ticket}"),
        |n| format!("ticket={ticket}&rendition={n}"),
    );
    for (n, p) in times.windows(2).enumerate() {
        let seconds = (p[1] - p[0]) as f64 / 1000.;
        if n > 0 && !joined {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        text.push_str(&format!("#EXTINF:{seconds:.3},\nsegments/{n}.ts?{query}\n"));
    }
    text.push_str("#EXT-X-ENDLIST\n");
    text
}

#[derive(Clone)]
pub struct Chunk {
    pub data: Bytes,
    /// The MP4 initialization segment. Empty for MPEG-TS.
    pub init: Bytes,
    pub decoder: String,
    pub encoder: String,
    pub retries: usize,
}
#[derive(Default)]
struct Cache {
    entries: VecDeque<(SegmentKey, Chunk)>,
    bytes: usize,
}
type SegmentKey = (Uuid, usize, Option<usize>);
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);
static LOCKS: LazyLock<Vec<tokio::sync::Mutex<()>>> =
    LazyLock::new(|| (0..64).map(|_| tokio::sync::Mutex::new(())).collect());

pub fn clear(id: Uuid) {
    let mut cache = CACHE.lock().unwrap();
    cache.entries.retain(|((key, _, _), _)| *key != id);
    cache.bytes = cache.entries.iter().map(|(_, c)| c.data.len()).sum();
}

fn cached(key: &SegmentKey) -> Option<Chunk> {
    let cache = CACHE.lock().unwrap();
    let found = cache.entries.iter().find(|(k, _)| k == key);
    found.map(|(_, chunk)| chunk.clone())
}

pub async fn chunk(
    id: Uuid,
    index: usize,
    variant: Option<usize>,
    path: &MediaInput,
    plan: &Plan,
    times: &[i64],
) -> Result<Chunk> {
    let key = (id, index, variant);
    let stripe = ((id.as_u128() as usize) ^ index ^ (variant.unwrap_or(0) * 13)) % LOCKS.len();
    // What is made is served at once, also while its stripe makes another.
    if let Some(chunk) = cached(&key) {
        return Ok(chunk);
    }
    let _guard = LOCKS[stripe].lock().await;
    if let Some(chunk) = cached(&key) {
        return Ok(chunk);
    }
    let rendition = variant.map_or_else(|| plan.rendition(), |n| plan.renditions[n]);
    // MP4 and Matroska seek to the keyframe before the requested time. An MPEG
    // transport stream can land after it, so start at the previous boundary.
    let back = if plan.container == "mpegts" {
        times[index.saturating_sub(1)]
    } else {
        times[index]
    };
    let work = Segment {
        plan,
        rendition,
        start: times[index] as u64,
        end: times[index + 1] as u64,
        preroll: (back as u64).saturating_sub(1000),
        last: index + 2 == times.len(),
        cut: plan.cuts_fragments(),
        filters: filters(plan).await,
    };
    let chunk = match path.near().await {
        Some(near) => {
            let made = make(&near, work).await;
            if path.near().await.is_some() {
                made?
            } else {
                // The folder went away or the file changed under FFmpeg.
                tracing::warn!("making a part again from the share");
                make(path, work).await?
            }
        }
        None => make(path, work).await?,
    };
    remember(key, chunk.clone());
    Ok(chunk)
}

async fn make(path: &MediaInput, work: Segment<'_>) -> Result<Chunk> {
    let plan = work.plan;
    let transport = |bytes: &[u8]| {
        !bytes.is_empty()
            && bytes.len().is_multiple_of(188)
            && bytes
                .as_chunks::<188>()
                .0
                .iter()
                .all(|packet| packet[0] == 0x47)
    };
    let chunk = if work.cut {
        let _slot = COPIES.acquire().await?;
        // Boundaries are rounded to milliseconds.
        let at = |ms: u64| ms as f64 / 1000. + plan.copy.origin_us as f64 / 1e6 - 0.02;
        let from = if work.start == 0 {
            f64::NEG_INFINITY
        } else {
            at(work.start)
        };
        let until = if work.last {
            f64::INFINITY
        } else {
            at(work.end)
        };
        let (init, data) = super::mp4::fragments(
            segment(path, work, None, false),
            MP4_OFFSET,
            from..until,
            MAX_COPY_CHUNK,
        )
        .await?;
        let (init, data) = if plan.segmented_mp4() {
            (init, data)
        } else {
            // Keep half a second, so early decode times stay positive.
            let offset = MP4_OFFSET - 0.5 + plan.copy.origin_us as f64 / 1e6;
            (vec![], transport_stream(init, data, offset).await?)
        };
        Chunk {
            data: data.into(),
            init: init.into(),
            decoder: "copy".into(),
            encoder: if plan.copy_audio { "copy" } else { "aac" }.into(),
            retries: 0,
        }
    } else if plan.action == Action::Transcode {
        warm(path, work).await;
        let (data, chosen, retries) = accelerator::run_report(
            &work.workload(),
            true,
            true,
            MAX_CHUNK,
            Duration::from_millis(3 * (work.end - work.start)),
            |r, sample| segment(path, work, Some(r), sample),
            transport,
        )
        .await?;
        Chunk {
            data: data.into(),
            init: Bytes::new(),
            decoder: chosen.decoder,
            encoder: chosen.encoder,
            retries,
        }
    } else {
        let _slot = COPIES.acquire().await?;
        let data = probe::output(segment(path, work, None, false), MAX_CHUNK)
            .await?
            .context("segment failed")?;
        Chunk {
            data: data.into(),
            init: Bytes::new(),
            decoder: "copy".into(),
            encoder: if plan.copy_audio { "copy" } else { "aac" }.into(),
            retries: 0,
        }
    };
    ensure!(
        plan.segmented_mp4() || transport(&chunk.data),
        "invalid transport stream"
    );
    Ok(chunk)
}

pub(super) fn remember_first(id: Uuid, variant: Option<usize>, chunk: Chunk) {
    remember((id, 0, variant), chunk);
}

fn remember(key: SegmentKey, chunk: Chunk) {
    let mut cache = CACHE.lock().unwrap();
    while cache.bytes + chunk.data.len() > MAX_CACHE || cache.entries.len() >= 256 {
        let Some((_, old)) = cache.entries.pop_front() else {
            break;
        };
        cache.bytes -= old.data.len();
    }
    cache.bytes += chunk.data.len();
    cache.entries.push_back((key, chunk));
}

pub(super) struct Pipe {
    pub child: tokio::process::Child,
    pub stdout: tokio::process::ChildStdout,
    pub initial: Bytes,
    pub decoder: String,
    pub encoder: String,
    pub lease: Option<accelerator::Lease>,
    _copy: Option<tokio::sync::SemaphorePermit<'static>>,
    // A loopback input must outlive the process that reads it.
    _input: Option<MediaInput>,
}

async fn start_pipe(mut command: Command) -> Option<Pipe> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Validate a real fragment before committing the HTTP headers. An encoder
    // that only emits the initialization segment can still be retried here.
    let mut bytes = Vec::with_capacity(64 * 1024);
    tokio::time::timeout(Duration::from_secs(15), async {
        while bytes.len() < 512 * 1024 {
            if stdout.read_buf(&mut bytes).await.ok()? == 0 {
                return None;
            }
            if bytes.get(4..8) == Some(b"ftyp") && bytes.windows(4).any(|w| w == b"moof") {
                return Some(());
            }
        }
        None
    })
    .await
    .ok()??;
    Some(Pipe {
        child,
        stdout,
        initial: bytes.into(),
        decoder: "copy".into(),
        encoder: "copy".into(),
        lease: None,
        _copy: None,
        _input: None,
    })
}

pub(super) async fn stream(path: &MediaInput, plan: &Plan) -> Result<Pipe> {
    ensure!(
        plan.fragmented() && plan.stream_start_ms < plan.duration_ms,
        "invalid MP4 stream"
    );
    let work = Segment {
        plan,
        rendition: plan.rendition(),
        start: plan.stream_start_ms,
        end: plan.duration_ms,
        // Transport streams seek less exactly, so read further back.
        preroll: plan
            .stream_start_ms
            .saturating_sub(if plan.container == "mpegts" {
                12_000
            } else {
                1000
            }),
        last: true,
        cut: false,
        filters: filters(plan).await,
    };
    if plan.action == Action::Transcode {
        warm(path, work).await;
        let (mut pipe, selected, lease) = accelerator::launch(
            &work.workload(),
            true,
            true,
            Duration::ZERO,
            |r, sample| segment(path, work, Some(r), sample),
            start_pipe,
        )
        .await?;
        pipe.decoder = selected.decoder;
        pipe.encoder = selected.encoder;
        pipe.lease = Some(lease);
        pipe._input = Some(path.clone());
        Ok(pipe)
    } else {
        let permit = COPIES.acquire().await?;
        let mut pipe = start_pipe(segment(path, work, None, false))
            .await
            .context("MP4 remux failed")?;
        pipe._copy = Some(permit);
        pipe._input = Some(path.clone());
        Ok(pipe)
    }
}

pub(super) const MAX_VTT: u64 = 8 << 20;
pub(super) const MAX_SIDECAR: u64 = 4 << 20;

/// FFmpeg reads the whole file, so this has time for a large one over a network.
/// The caller limits how many run.
pub(super) async fn subtitle(path: &MediaInput, stream: u32) -> Result<Vec<u8>> {
    let budget = Duration::from_secs(30 * 60);
    let mut command = input(Path::new("ffmpeg"), path, 0, None, None, false);
    command.args(["-map", &format!("0:{stream}"), "-f", "webvtt", "pipe:1"]);
    let text = probe::output_with_timeout(command, MAX_VTT, budget).await?;
    path.reached()?;
    ensure!(path.unbroken(), "the file broke off");
    text.filter(|data| data.starts_with(b"WEBVTT"))
        .context("subtitle conversion failed")
}

/// Convert bytes obtained from the already checked descriptor. FFmpeg never
/// gets a sidecar pathname and can only open its input and output pipes.
pub(super) async fn sidecar_subtitle(bytes: &[u8], codec: &str) -> Result<Vec<u8>> {
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= MAX_SIDECAR,
        "invalid subtitle size"
    );
    let demuxer = match codec {
        "subrip" => "srt",
        "ass" => "ass",
        "webvtt" => "webvtt",
        _ => anyhow::bail!("unsupported subtitle sidecar"),
    };
    let _slot = COPIES.acquire().await?;
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args([
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        "pipe",
        "-f",
        demuxer,
        "-i",
        "pipe:0",
        "-map",
        "0:s:0",
        "-f",
        "webvtt",
        "pipe:1",
    ]);
    let mut child = ffmpeg
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("start subtitle converter")?;
    let mut stdin = child.stdin.take().context("missing subtitle input")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing subtitle output")?
        .take(MAX_VTT + 1);
    tokio::time::timeout(Duration::from_secs(15), async {
        let write = async move {
            stdin.write_all(bytes).await?;
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).await?;
            ensure!(
                output.len() as u64 <= MAX_VTT,
                "subtitle output exceeds size limit"
            );
            Ok::<_, anyhow::Error>(output)
        };
        let ((), output) = tokio::try_join!(write, read)?;
        ensure!(
            child.wait().await?.success() && output.starts_with(b"WEBVTT"),
            "subtitle conversion failed"
        );
        Ok(output)
    })
    .await
    .context("subtitle conversion timed out")?
}

/// Added to the scaling of still pictures from a source that needs reshaping.
/// JPEG viewers expect full-range BT.601.
const RESHAPE_STILL: &str = ",tonemapx=tonemap=bt2390:t=bt709:m=bt709:p=bt709:r=tv:format=yuv420p,\
    scale=in_color_matrix=bt709:out_color_matrix=bt601:out_range=pc,format=yuvj420p";

/// The FFmpeg for still pictures of this workload, and what follows scaling.
pub(super) fn stills(workload: &str) -> (PathBuf, &'static str) {
    match super::plan::reshaped(workload)
        .then(accelerator::reshaper)
        .flatten()
    {
        Some(reshaper) => (reshaper.program, RESHAPE_STILL),
        None => ("ffmpeg".into(), ""),
    }
}

pub async fn preview(path: &MediaInput, at: u64, video: u32, key: &str) -> Result<Vec<u8>> {
    let (program, filter) = stills(key);
    let near = path.near().await;
    let path = near.as_ref().unwrap_or(path);
    let (data, _) = accelerator::run(
        &format!("preview/{key}"),
        false,
        true,
        2 << 20,
        |route, sample| {
            let mut cmd = input(&program, path, at, Some(route), None, false);
            cmd.args([
                "-map",
                &format!("0:{video}"),
                "-an",
                "-sn",
                "-vf",
                &format!("scale='min(480,iw)':-2{filter}"),
                "-frames:v",
                "1",
                "-c:v",
                "mjpeg",
            ]);
            if sample {
                cmd.args(["-f", "null", "-"]);
            } else {
                cmd.args(["-f", "image2pipe", "pipe:1"]);
            }
            cmd
        },
        |bytes| bytes.starts_with(b"\xff\xd8") && bytes.ends_with(b"\xff\xd9"),
    )
    .await?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accelerator::Engine;

    fn command(plan: &Plan, start: u64, route: &Route) -> Vec<String> {
        let work = Segment {
            plan,
            rendition: plan.rendition(),
            start,
            end: start + 4000,
            preroll: start,
            last: false,
            cut: false,
            filters: Filters {
                zscale: true,
                tonemapx: true,
                overlay_vaapi: true,
                vaapi: true,
                scale_bitmap: true,
            },
        };
        let path = MediaInput::Path("film.mkv".into());
        segment(&path, work, Some(route), false)
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// What the probe says of a film in Dolby Vision. Only profile 5 names no
    /// colors, because it has no other layer.
    fn dolby_vision_film(profile: u8) -> serde_json::Value {
        let mut probe = serde_json::json!({
                "format":{"format_name":"matroska,webm","duration":"60","bit_rate":"40000000"},
                "streams":[
                    {"index":0,"codec_type":"video","codec_name":"hevc","pix_fmt":"yuv420p10le",
                     "width":3840,"height":1604,"color_transfer":"smpte2084",
                     "color_primaries":"bt2020","color_space":"bt2020nc",
                     "side_data_list":[{"side_data_type":"DOVI configuration record",
                        "dv_profile":profile,"dv_bl_signal_compatibility_id":1}]},
                    {"index":1,"codec_type":"audio","codec_name":"eac3","channels":6},
                    {"index":2,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"}]});
        if profile == 5 {
            let video = &mut probe["streams"][0];
            video["side_data_list"][0]["dv_bl_signal_compatibility_id"] = 0.into();
            for name in ["color_transfer", "color_primaries", "color_space"] {
                video[name] = "unknown".into();
            }
        }
        probe
    }

    /// The plan is the server's own, with the reasons that it gives.
    #[test]
    fn dolby_vision_without_another_layer_is_reshaped_on_the_card() {
        accelerator::assume_reshaper();
        let probe = dolby_vision_film(5);
        for subtitle in [None, Some(2)] {
            let player: Profile =
                serde_json::from_value(serde_json::json!({"subtitle_stream":subtitle})).unwrap();
            let limits = crate::rights::Limits::NONE;
            let plan = super::super::plan::decide(&probe, &player, "mkv", &limits).unwrap();
            assert!(plan.reshapes_dolby_vision() && plan.tone_map);
            assert_eq!(plan.burn_subtitle, subtitle.is_some());
            for engine in [Engine::QuickSync, Engine::Vaapi] {
                let arguments = command(&plan, 16_000, &Route::card(engine, true));
                let all = arguments.join(" ");
                assert!(all.contains("tonemap_opencl"), "{all}");
                assert!(all.contains("apply_dovi=1"), "{all}");
                assert!(all.contains("-hwaccel_output_format vaapi"), "{all}");
                assert_eq!(all.contains("overlay_vaapi"), subtitle.is_some(), "{all}");
                for refused in [
                    "tonemapx",
                    "tonemap_videotoolbox",
                    "-colorspace",
                    "hwdownload",
                ] {
                    assert!(!all.contains(refused), "{refused}: {all}");
                }
            }
            // The other filter of the card cannot do it, so the processor does.
            let plain = command(&plan, 0, &Route::card(Engine::Vaapi, false)).join(" ");
            assert!(plain.contains("tonemapx"), "{plain}");
            assert!(!plain.contains("apply_dovi=0"), "{plain}");
            assert!(!plain.contains("tonemap_vaapi"), "{plain}");
        }
    }

    /// The plan is the server's own, with the reasons that it gives.
    #[test]
    fn the_hdr10_layer_of_dolby_vision_stays_on_the_card() {
        for profile in [7, 8] {
            let probe = dolby_vision_film(profile);
            for subtitle in [None, Some(2)] {
                let player: Profile =
                    serde_json::from_value(serde_json::json!({"subtitle_stream":subtitle}))
                        .unwrap();
                let limits = crate::rights::Limits::NONE;
                let plan = super::super::plan::decide(&probe, &player, "mkv", &limits).unwrap();
                assert_eq!(plan.action, Action::Transcode);
                assert!(plan.tone_map);
                assert_eq!(plan.burn_subtitle, subtitle.is_some());
                assert!(
                    plan.reasons.iter().any(|r| r == "dolby_vision"),
                    "{:?}",
                    plan.reasons
                );
                for engine in [Engine::QuickSync, Engine::Vaapi] {
                    let arguments = command(&plan, 16_000, &Route::card(engine, true));
                    let all = arguments.join(" ");
                    assert!(all.contains("tonemap_opencl"), "{all}");
                    assert!(all.contains("apply_dovi=0"), "{all}");
                    assert!(all.contains("-hwaccel_output_format vaapi"), "{all}");
                    assert!(!all.contains("tonemapx"), "{all}");
                }
                // Without OpenCL, the other filter of the card refuses it.
                let plain = command(&plan, 0, &Route::card(Engine::Vaapi, false)).join(" ");
                assert!(plain.contains("tonemapx"), "{plain}");
            }
        }
    }

    #[test]
    fn only_a_picture_subtitle_is_read_from_before_its_segment() {
        let plan: Plan = serde_json::from_value(serde_json::json!({
            "action": "transcode", "reasons": [], "duration_ms": 60000,
            "container": "matroska", "video_codec": "h264", "audio_codec": "aac",
            "copy_audio": false, "width": 1920, "height": 800, "kbps": 6000,
            "channels": 2, "video": 0, "audio": 1, "tone_map": false, "deinterlace": false,
            "subtitle": 4, "burn_subtitle": true, "workload": "video/hevc/",
        }))
        .unwrap();
        for (start, [video, subtitle]) in [
            (0, ["0.000", "0.000"]),
            (4_000, ["3.500", "0.000"]),
            (16_000, ["15.500", "4.000"]),
        ] {
            let arguments = command(&plan, start, &Route::card(Engine::Vaapi, true));
            let seeks: Vec<_> = arguments
                .windows(2)
                .filter(|pair| pair[0] == "-ss")
                .map(|pair| pair[1].as_str())
                .collect();
            assert_eq!(seeks, [video, subtitle]);
            assert_eq!(arguments.iter().filter(|a| *a == "-i").count(), 2);
            let all = arguments.join(" ");
            // Both inputs keep the times of the file.
            assert!(all.contains("-copyts -start_at_zero"), "{all}");
            assert!(all.contains("[1:4]setpts=PTS-0.000/TB,scale="), "{all}");
            assert!(all.contains("[0:0]") && all.contains("-map 0:1"), "{all}");
        }
    }

    /// Either one makes FFmpeg fail, and the processor then converts the film.
    #[test]
    fn a_card_gets_no_option_that_its_frames_refuse() {
        let arguments = |tone_map: bool, burn: bool, opencl: bool, engine: Engine| {
            let plan: Plan = serde_json::from_value(serde_json::json!({
                "action": "transcode", "reasons": [], "duration_ms": 8000,
                "container": "mpegts", "video_codec": "h264", "audio_codec": "aac",
                "copy_audio": false, "width": 1920, "height": 800, "kbps": 6000,
                "channels": 2, "video": 0, "tone_map": tone_map, "deinterlace": false,
                "subtitle": 4, "burn_subtitle": burn,
                "workload": "video/hevc/yuv420p10le/1920x800/smpte2084/",
            }))
            .unwrap();
            let work = Segment {
                plan: &plan,
                rendition: plan.rendition(),
                start: 0,
                end: 4000,
                preroll: 0,
                last: false,
                cut: false,
                filters: Filters {
                    zscale: true,
                    tonemapx: true,
                    overlay_vaapi: true,
                    vaapi: true,
                    scale_bitmap: true,
                },
            };
            let route = Route::card(engine, opencl);
            let command = segment(
                &MediaInput::Path("film.mkv".into()),
                work,
                Some(&route),
                true,
            );
            command
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        for case in 0..16 {
            let [tone_map, burn, opencl, quick] = [1, 2, 4, 8].map(|bit| case & bit != 0);
            let engine = if quick {
                Engine::QuickSync
            } else {
                Engine::Vaapi
            };
            let arguments = arguments(tone_map, burn, opencl, engine);
            assert!(!arguments.iter().any(|a| a == "-colorspace"));
            let filters = arguments
                .iter()
                .find(|a| a.contains("scale_vaapi"))
                .expect("the card scales");
            let on_opencl = tone_map && opencl;
            assert_eq!(filters.contains("tonemap_opencl"), on_opencl);
            assert_eq!(
                filters.contains("procamp_vaapi=b=16:c=1,tonemap_vaapi"),
                tone_map && !opencl
            );
            // The encoder and the overlay take 8-bit frames.
            let scale = "scale_vaapi=w=1920:h=800:format=";
            let format = if on_opencl { "p010" } else { "nv12" };
            assert_eq!(filters.matches(scale).count(), 1);
            assert!(filters.contains(&format!("{scale}{format}")), "{filters}");
            // Subtitles keep their shape and never bring frames back to memory.
            assert_eq!(filters.contains(",hwupload[bitmap]"), burn);
            assert_eq!(filters.contains("[base][bitmap]overlay_vaapi="), burn);
            assert_eq!(filters.contains("force_original_aspect_ratio"), burn);
            assert!(!filters.contains("hwdownload"));
            // The filters are those of VA-API. Quick Sync only encodes.
            assert_eq!(
                filters.contains(",hwmap=derive_device=qsv,format=qsv"),
                quick,
                "{filters}"
            );
            assert!(
                arguments
                    .windows(2)
                    .any(|a| a == ["-filter_hw_device", "outdev"])
            );
        }
    }

    #[tokio::test]
    async fn a_made_segment_does_not_wait_for_another() {
        let id = Uuid::new_v4();
        let plan: Plan = serde_json::from_value(serde_json::json!({
            "action": "remux", "reasons": [], "duration_ms": 8000,
            "container": "mp4", "video_codec": "h264", "audio_codec": "aac",
            "copy_audio": true, "height": 1080, "kbps": 1000, "channels": 2,
            "tone_map": false, "deinterlace": false, "workload": "",
        }))
        .unwrap();
        let made = Chunk {
            data: Bytes::from_static(b"made"),
            init: Bytes::new(),
            decoder: String::new(),
            encoder: String::new(),
            retries: 0,
        };
        CACHE
            .lock()
            .unwrap()
            .entries
            .push_back(((id, 0, None), made));
        // All stripes are busy.
        let mut busy = Vec::new();
        for lock in LOCKS.iter() {
            busy.push(lock.lock().await);
        }
        let input = MediaInput::Path(PathBuf::from("/nowhere"));
        let found = tokio::time::timeout(
            Duration::from_secs(5),
            chunk(id, 0, None, &input, &plan, &[0, 4000]),
        )
        .await
        .expect("it waited for a stripe")
        .unwrap();
        assert_eq!(&found.data[..], b"made");
        clear(id);
    }
}
