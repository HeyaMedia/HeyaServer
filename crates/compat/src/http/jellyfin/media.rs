//! The files of a title and the tracks in them.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    address,
    answer::{Answer, Refusal, id},
    session::Caller,
};
use crate::library::inventory::facts;

#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MediaSource {
    #[serde(skip)]
    pub file: Uuid,
    /// The account may not have the file itself, only a smaller stream of it.
    #[serde(skip)]
    pub above_limits: bool,
    /// Signed for the sign-in, because it can open the file.
    pub id: String,
    pub path: String,
    pub name: String,
    pub container: Option<String>,
    pub size: i64,
    pub run_time_ticks: Option<i64>,
    pub bitrate: Option<i64>,
    pub media_streams: Vec<MediaStream>,
    pub default_audio_stream_index: Option<usize>,
    pub default_subtitle_stream_index: Option<usize>,
    #[serde(rename = "ETag")]
    e_tag: String,
    protocol: &'static str,
    #[serde(rename = "Type")]
    kind: &'static str,
    video_type: Option<&'static str>,
    pub supports_direct_play: bool,
    pub supports_direct_stream: bool,
    pub supports_transcoding: bool,
    supports_probing: bool,
    is_remote: bool,
    is_infinite_stream: bool,
    read_at_native_framerate: bool,
    ignore_dts: bool,
    ignore_index: bool,
    gen_pts_input: bool,
    requires_opening: bool,
    requires_closing: bool,
    requires_looping: bool,
    use_most_compatible_transcoding_profile: bool,
    has_segments: bool,
    media_attachments: [(); 0],
    formats: [(); 0],
    required_http_headers: HashMap<String, String>,
    pub transcoding_sub_protocol: &'static str,
    pub transcoding_container: Option<&'static str>,
    pub transcoding_url: Option<String>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MediaStream {
    #[serde(rename = "Type")]
    pub kind: &'static str,
    /// The row of a subtitle that is a file of its own.
    #[serde(skip)]
    pub stored: Option<Uuid>,
    /// The number that FFprobe gives a track inside the file.
    #[serde(skip)]
    pub probed: Option<u32>,
    pub index: usize,
    pub codec: Option<String>,
    language: Option<String>,
    title: Option<String>,
    display_title: String,
    time_base: &'static str,
    video_range: &'static str,
    pub video_range_type: &'static str,
    audio_spatial_format: &'static str,
    pub profile: Option<String>,
    pub level: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    aspect_ratio: Option<String>,
    pub bit_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pixel_format: Option<String>,
    color_space: Option<String>,
    color_transfer: Option<String>,
    color_primaries: Option<String>,
    pub average_frame_rate: Option<f64>,
    real_frame_rate: Option<f64>,
    reference_frame_rate: Option<f64>,
    pub channels: Option<i64>,
    channel_layout: Option<String>,
    pub sample_rate: Option<i64>,
    is_default: bool,
    is_forced: bool,
    is_hearing_impaired: bool,
    is_original: bool,
    pub is_interlaced: bool,
    pub is_anamorphic: Option<bool>,
    #[serde(rename = "IsAVC")]
    is_avc: Option<bool>,
    is_external: bool,
    pub is_text_subtitle_stream: bool,
    supports_external_stream: bool,
    path: Option<String>,
    pub delivery_method: Option<&'static str>,
    pub delivery_url: Option<String>,
    pub is_external_url: Option<bool>,
}

impl MediaSource {
    fn preselect(&mut self, chosen: crate::http::playback::Preselected) {
        let number = |kind: &str, probed: Option<u32>, stored: Option<Uuid>| {
            let mut all = self.media_streams.iter().filter(|s| s.kind == kind);
            all.find(|s| match stored {
                Some(row) => s.stored == Some(row),
                None => probed.is_some() && s.probed == probed,
            })
            .map(|s| s.index)
        };
        let audio = number("Audio", chosen.audio, None);
        let subtitle = number("Subtitle", chosen.subtitle, chosen.stored_subtitle);
        if audio.is_some() {
            self.default_audio_stream_index = audio;
        }
        self.default_subtitle_stream_index = subtitle;
    }

    pub(super) fn subtitles(&mut self) -> impl Iterator<Item = &mut MediaStream> {
        self.media_streams
            .iter_mut()
            .filter(|stream| stream.kind == "Subtitle")
    }

    /// Whether it has a picture. A song has none.
    pub(super) fn video(&self) -> bool {
        self.media_streams.iter().any(|s| s.kind == "Video")
    }

    pub(super) fn has_subtitles(&self) -> bool {
        self.media_streams.iter().any(|s| s.kind == "Subtitle")
    }

    /// The container as a title names it: with all the names of its family.
    pub(super) fn family(&self) -> Option<String> {
        let own = self.container.as_deref()?;
        Some(match own {
            "mp4" | "m4v" | "mov" => "mov,mp4,m4a,3gp,3g2,mj2".into(),
            _ => own.to_owned(),
        })
    }

    /// The width and height of the picture.
    pub(super) fn size(&self) -> Option<(i64, i64)> {
        let video = self.media_streams.iter().find(|s| s.kind == "Video")?;
        video.width.zip(video.height)
    }
}

#[derive(sqlx::FromRow)]
struct FileRow {
    entity_id: Uuid,
    id: Uuid,
    path: String,
    library: String,
    size_bytes: i64,
    duration_ms: Option<i64>,
    container: Option<String>,
    content_stamp: String,
    edition_label: Option<String>,
    several: bool,
    song: bool,
}

#[derive(sqlx::FromRow)]
struct External {
    id: Uuid,
    file_id: Uuid,
    codec: Option<String>,
    language: Option<String>,
    title: Option<String>,
    is_forced: bool,
    hearing_impaired: bool,
    external_path: String,
}

/// The versions of each title, the best picture first. A file above the account's
/// limits comes last, for the stream that Heya can make of it, and is left out
/// when the account may not have one.
pub(super) async fn sources(
    pool: &PgPool,
    caller: &Caller,
    titles: &[Uuid],
) -> Answer<HashMap<Uuid, Vec<MediaSource>>> {
    let files: Vec<FileRow> = sqlx::query_as(
        "SELECT m.entity_id,f.id,f.path,l.name AS library,f.size_bytes,f.duration_ms,f.container,
                f.content_stamp,m.edition_label,count(*) OVER (PARTITION BY m.entity_id)>1 AS several,
                l.kind='music' AS song
         FROM entity_files m JOIN library_files f ON f.id=m.file_id AND f.status='ok' AND f.class='primary'
         JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
         WHERE m.entity_id=ANY($1) AND f.library_id=ANY($2) AND m.part_number=1
           AND f.probed_at IS NOT NULL AND NOT f.rescan_needed
           -- A file can hold several titles, and all of them count.
           AND ((SELECT age_ceiling($3))=32767 OR age_allows_file($3,f.id))
         ORDER BY m.entity_id,f.id",
    )
    .bind(titles)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = files.iter().map(|file| file.id).collect();
    let mut conn = pool.acquire().await?;
    let facts = facts::load(&mut conn, &ids).await.map_err(|error| {
        tracing::error!(target: "heya::http::jellyfin::media", %error, "could not read the tracks of a file");
        Refusal::Unavailable
    })?;
    let mut external: HashMap<Uuid, Vec<External>> = HashMap::new();
    for row in sqlx::query_as::<_, External>(
        "SELECT id,file_id,codec,language,title,is_forced,hearing_impaired,external_path
         FROM file_streams WHERE file_id=ANY($1) AND source<>'embedded' AND kind='subtitle'
         ORDER BY file_id,external_path,stream_index",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    {
        external.entry(row.file_id).or_default().push(row);
    }
    let mut found: HashMap<Uuid, Vec<MediaSource>> = HashMap::new();
    for file in files {
        let Some(facts) = facts.get(&file.id) else {
            continue;
        };
        let limits = &caller.rights.limits;
        let above_limits = !limits.allows_original(&facts.probe);
        // Heya makes a smaller copy of a song, which is another right than a
        // stream of a film.
        let converts = if file.song {
            !above_limits || limits.music_copy().is_some()
        } else {
            limits.may_convert_video
        };
        if above_limits && !converts {
            continue;
        }
        let external = external.remove(&file.id).unwrap_or_default();
        let title = file.entity_id;
        let name = address::of(caller.session, file.id)?;
        let mut source = source(file, name, &facts.probe, external);
        source.above_limits = above_limits;
        source.supports_direct_play = !above_limits;
        source.supports_direct_stream = !above_limits;
        source.supports_transcoding = converts;
        // One title is about to be shown or played: mark the tracks that Heya's
        // own players would take. A list keeps what the files mark.
        if titles.len() == 1 && source.video() {
            let account = caller.rights.account;
            let probe = &facts.probe;
            match crate::http::playback::preselect(pool, account, source.file, probe).await {
                Ok(chosen) => source.preselect(chosen),
                // A file without a picture has nothing to choose among.
                Err(error) if !error.status().is_server_error() => {}
                Err(error) => return Err(error.into()),
            }
        }
        found.entry(title).or_default().push(source);
    }
    for sources in found.values_mut() {
        sources.sort_by_key(|source| {
            let size = source.size().map(|(width, height)| width * height);
            // Songs have none, and the largest file is the best.
            let bytes = std::cmp::Reverse(source.size);
            (source.above_limits, std::cmp::Reverse(size), bytes)
        });
    }
    // Apps take the first: of one title, the version that Heya's players take.
    if let [title] = titles
        && let Some(sources) = found.get_mut(title)
        && sources.len() > 1
        && sources.iter().any(MediaSource::video)
    {
        let (account, limits) = (caller.rights.account, &caller.rights.limits);
        match crate::http::playback::preselect_version(pool, account, *title, limits).await {
            Ok(file) => sources.sort_by_key(|source| source.file != file),
            Err(error) if !error.status().is_server_error() => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(found)
}

/// The file that an app names among those of a title. None when it leaves the
/// choice to Heya.
pub(super) async fn chosen(
    pool: &PgPool,
    caller: &Caller,
    title: Uuid,
    named: Option<&str>,
) -> Answer<Option<Uuid>> {
    let files: Vec<Uuid> = sqlx::query_scalar(
        "SELECT f.id FROM entity_files m JOIN library_files f ON f.id=m.file_id
         WHERE m.entity_id=$1 AND f.library_id=ANY($2) AND f.class='primary' AND f.status='ok'
           AND age_allows_file($3,f.id)",
    )
    .bind(title)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await?;
    let known = named.map(|text| Uuid::parse_str(text).unwrap_or_default());
    if let Some(known) = known
        && let Some(file) = address::meanings(caller.session, known)?
            .into_iter()
            .find(|file| files.contains(file))
    {
        return Ok(Some(file));
    }
    pick(&files, title, known)
}

/// The title and the file for the ID of a file. In Jellyfin a version is an item
/// too, so an app can name it where the ID of the title belongs.
pub(super) async fn version(
    pool: &PgPool,
    caller: &Caller,
    named: Uuid,
) -> Answer<Option<(Uuid, Uuid)>> {
    Ok(sqlx::query_as(
        "SELECT e.id,f.id FROM library_files f JOIN entity_files m ON m.file_id=f.id
         JOIN entities e ON e.id=m.entity_id AND e.available
         WHERE f.id=ANY($1) AND f.library_id=ANY($2) AND f.class='primary' AND f.status='ok'
           AND age_allows_file($3,f.id)
         ORDER BY m.part_number,e.id LIMIT 1",
    )
    .bind(address::meanings(caller.session, named)?)
    .bind(&caller.rights.libraries)
    .bind(caller.rights.account)
    .fetch_optional(pool)
    .await?)
}

/// The file for an ID that is not signed for one of them. Apps keep IDs for
/// long, so an old one still means the only file. Some send the ID of the title
/// when they know no other.
fn pick(files: &[Uuid], title: Uuid, named: Option<Uuid>) -> Answer<Option<Uuid>> {
    match files {
        [only] => Ok(Some(*only)),
        _ if named.is_none_or(|named| named == title) => Ok(None),
        _ => Err(Refusal::Missing),
    }
}

/// The file that a player gets when it names none.
pub(super) async fn best(pool: &PgPool, caller: &Caller, title: Uuid) -> Answer<Uuid> {
    let found = sources(pool, caller, &[title]).await?;
    let mut sources = found.get(&title).into_iter().flatten();
    let first = sources.find(|source| !source.above_limits);
    Ok(first.ok_or(Refusal::Missing)?.file)
}

fn source(file: FileRow, signed: Uuid, probe: &Value, external: Vec<External>) -> MediaSource {
    let name = file.path.rsplit('/').next().unwrap_or(&file.path);
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let folder = format!("/{}", file.library);
    // Files beside the media come first, as in Jellyfin.
    let mut streams: Vec<MediaStream> = external
        .into_iter()
        .map(|row| subtitle_file(row, &folder))
        .collect();
    streams.extend(
        probe["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(embedded),
    );
    for (index, stream) in streams.iter_mut().enumerate() {
        stream.index = index;
    }
    let default = |kind: &str| {
        let mut all = streams.iter().filter(|s| s.kind == kind);
        all.clone()
            .find(|s| s.is_default)
            .or_else(|| all.next())
            .map(|s| s.index)
    };
    let height = streams
        .iter()
        .find(|s| s.kind == "Video")
        .and_then(|s| s.height);
    let bitrate = number(&probe["format"]["bit_rate"]).or_else(|| {
        let ms = file.duration_ms.filter(|ms| *ms > 0)?;
        file.size_bytes.checked_mul(8_000)?.checked_div(ms)
    });
    MediaSource {
        file: file.id,
        id: id(signed),
        name: match (file.edition_label, height) {
            (Some(label), _) => label,
            (None, Some(height)) if file.several => format!("{height}p"),
            _ => stem.to_owned(),
        },
        e_tag: hex::encode(&crate::account::digest(&file.content_stamp)[..16]),
        container: match extension {
            "" => file.container,
            extension => Some(extension.to_ascii_lowercase()),
        },
        size: file.size_bytes,
        run_time_ticks: file.duration_ms.map(|ms| ms * 10_000),
        bitrate,
        default_audio_stream_index: default("Audio"),
        default_subtitle_stream_index: streams
            .iter()
            .find(|s| s.kind == "Subtitle" && (s.is_default || s.is_forced))
            .map(|s| s.index),
        media_streams: streams,
        path: format!("{folder}/{}", file.path),
        protocol: "File",
        kind: "Default",
        video_type: height.map(|_| "VideoFile"),
        supports_probing: true,
        transcoding_sub_protocol: "http",
        ..Default::default()
    }
}

fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// A rate such as `24000/1001`.
fn rate(value: &Value) -> Option<f64> {
    let (over, under) = value.as_str()?.split_once('/')?;
    let rate = over.parse::<f64>().ok()? / under.parse::<f64>().ok()?;
    (rate.is_finite() && rate > 0.0).then_some(rate)
}

/// The shape of a picture, such as `16:9`.
fn ratio(width: i64, height: i64) -> Option<String> {
    let (mut a, mut b) = (width, height);
    while b > 0 {
        (a, b) = (b, a % b);
    }
    (a > 0 && height > 0).then(|| format!("{}:{}", width / a, height / a))
}

fn text_subtitle(codec: Option<&str>) -> bool {
    !matches!(
        codec,
        Some("hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub") | None
    )
}

/// The range names that the apps use to choose a player.
fn range(stream: &Value) -> (&'static str, &'static str) {
    let side = |key: &str| {
        stream["side_data_list"]
            .as_array()
            .is_some_and(|list| list.iter().any(|data| data.get(key).is_some()))
    };
    let transfer = stream["color_transfer"].as_str().unwrap_or_default();
    let profile = crate::library::probe::dolby_vision(stream);
    let vision = profile.is_some();
    let plus = side("hdr10plus") || stream["hdr10plus"] == true;
    // This one has no picture for other screens, whatever its transfer says.
    let alone = profile == Some(5);
    match (vision, transfer) {
        _ if alone => ("HDR", "DOVI"),
        (true, "smpte2084") if plus => ("HDR", "DOVIWithHDR10Plus"),
        (true, "smpte2084") => ("HDR", "DOVIWithHDR10"),
        (true, "arib-std-b67") => ("HDR", "DOVIWithHLG"),
        (true, _) => ("HDR", "DOVI"),
        (false, "smpte2084") if plus => ("HDR", "HDR10Plus"),
        (false, "smpte2084") => ("HDR", "HDR10"),
        (false, "arib-std-b67") => ("HDR", "HLG"),
        _ => ("SDR", "SDR"),
    }
}

fn embedded(stream: &Value) -> Option<MediaStream> {
    let kind = match stream["codec_type"].as_str()? {
        "video" if stream["disposition"]["attached_pic"] == 1 => return None,
        "video" => "Video",
        "audio" => "Audio",
        "subtitle" => "Subtitle",
        _ => return None,
    };
    let codec = text(&stream["codec_name"]);
    let (width, height) = (number(&stream["width"]), number(&stream["height"]));
    let (video_range, video_range_type) = match kind {
        "Video" => range(stream),
        _ => ("Unknown", "Unknown"),
    };
    let pixel_format = text(&stream["pix_fmt"]);
    let channels = number(&stream["channels"]);
    let layout = text(&stream["channel_layout"]).or_else(|| {
        Some(match channels? {
            1 => "mono".into(),
            2 => "stereo".into(),
            6 => "5.1".into(),
            8 => "7.1".into(),
            _ => return None,
        })
    });
    let language = text(&stream["tags"]["language"]).filter(|language| language != "und");
    let title = text(&stream["tags"]["title"]);
    let name = codec.as_deref().unwrap_or_default().to_uppercase();
    let mut words: Vec<String> = match kind {
        "Video" => vec![
            [
                height.map(|h| format!("{h}p")),
                Some(name),
                Some(video_range.into()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" "),
        ],
        _ => [title.clone(), language.clone(), Some(name), layout.clone()]
            .into_iter()
            .flatten()
            .collect(),
    };
    let is_default = stream["disposition"]["default"] == 1;
    let is_forced = stream["disposition"]["forced"] == 1;
    if kind != "Video" && is_default {
        words.push("Default".into());
    }
    if is_forced {
        words.push("Forced".into());
    }
    let frame_rate = rate(&stream["avg_frame_rate"]);
    let video = kind == "Video";
    let text_track = kind == "Subtitle" && text_subtitle(codec.as_deref());
    Some(MediaStream {
        kind,
        probed: stream["index"].as_u64().and_then(|n| u32::try_from(n).ok()),
        display_title: words.join(" - "),
        time_base: "1/1000",
        video_range,
        video_range_type,
        audio_spatial_format: "None",
        profile: text(&stream["profile"]),
        level: number(&stream["level"])
            .filter(|level| video && *level > 0)
            .map(|l| l as f64),
        aspect_ratio: text(&stream["display_aspect_ratio"])
            .or_else(|| ratio(width?, height?))
            .filter(|_| video),
        bit_rate: number(&stream["bit_rate"]),
        bit_depth: number(&stream["bits_per_raw_sample"]).or_else(|| {
            let format = pixel_format.as_deref()?;
            Some(match format {
                format if format.contains("12") => 12,
                format if format.contains("p10") => 10,
                _ => 8,
            })
        }),
        color_space: text(&stream["color_space"]),
        color_transfer: text(&stream["color_transfer"]),
        color_primaries: text(&stream["color_primaries"]),
        average_frame_rate: frame_rate,
        real_frame_rate: rate(&stream["r_frame_rate"]),
        reference_frame_rate: frame_rate,
        channel_layout: layout.filter(|_| kind == "Audio"),
        sample_rate: number(&stream["sample_rate"]),
        is_interlaced: stream["field_order"]
            .as_str()
            .is_some_and(|order| !matches!(order, "progressive" | "unknown")),
        is_anamorphic: video.then(|| {
            stream["sample_aspect_ratio"]
                .as_str()
                .is_some_and(|ratio| !matches!(ratio, "1:1" | "0:1"))
        }),
        is_avc: (codec.as_deref() == Some("h264"))
            .then(|| stream["codec_tag_string"].as_str() != Some("[0][0][0][0]")),
        is_text_subtitle_stream: text_track,
        supports_external_stream: text_track,
        pixel_format,
        channels,
        codec,
        language,
        title,
        width,
        height,
        is_default,
        is_forced,
        ..Default::default()
    })
}

fn subtitle_file(row: External, folder: &str) -> MediaStream {
    let codec = row.codec.or_else(|| {
        let extension = row.external_path.rsplit('.').next()?.to_ascii_lowercase();
        Some(if extension == "srt" {
            "subrip".into()
        } else {
            extension
        })
    });
    let text_track = text_subtitle(codec.as_deref());
    let words = [
        row.title.clone(),
        row.language.clone(),
        codec.as_deref().map(str::to_uppercase),
        row.is_forced.then(|| "Forced".into()),
        Some("External".into()),
    ];
    MediaStream {
        kind: "Subtitle",
        stored: Some(row.id),
        display_title: words.into_iter().flatten().collect::<Vec<_>>().join(" - "),
        time_base: "1/1000",
        video_range: "Unknown",
        video_range_type: "Unknown",
        audio_spatial_format: "None",
        path: Some(format!("{folder}/{}", row.external_path)),
        is_forced: row.is_forced,
        is_hearing_impaired: row.hearing_impaired,
        is_external: true,
        is_text_subtitle_stream: text_track,
        supports_external_stream: text_track,
        language: row.language,
        title: row.title,
        codec,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_the_range_of_a_picture() {
        let of = |value: Value| range(&value).1;
        assert_eq!(of(json!({})), "SDR");
        assert_eq!(of(json!({"color_transfer": "smpte2084"})), "HDR10");
        assert_eq!(of(json!({"color_transfer": "arib-std-b67"})), "HLG");
        assert_eq!(
            of(json!({"color_transfer": "smpte2084", "side_data_list": [{"dv_profile": 8}]})),
            "DOVIWithHDR10"
        );
        assert_eq!(
            of(json!({"color_transfer": "smpte2084", "side_data_list": [{"dv_profile": 5}]})),
            "DOVI"
        );
        // Marked by its codec tag only.
        assert_eq!(of(json!({"codec_tag_string": "dva1"})), "DOVI");
    }

    #[test]
    fn an_unknown_file_is_never_guessed_among_several() {
        let [title, one, two, old] = [1, 2, 3, 4].map(Uuid::from_u128);
        assert_eq!(pick(&[one, two], title, Some(title)).unwrap(), None);
        assert_eq!(pick(&[one, two], title, None).unwrap(), None);
        assert_eq!(pick(&[one], title, Some(old)).unwrap(), Some(one));
        assert_eq!(pick(&[one], title, None).unwrap(), Some(one));
        assert!(pick(&[one, two], title, Some(old)).is_err());
        assert!(pick(&[], title, Some(old)).is_err());
    }

    #[test]
    fn a_cover_is_no_video_track() {
        let cover = json!({"codec_type": "video", "disposition": {"attached_pic": 1}});
        assert!(embedded(&cover).is_none());
        let audio = json!({"codec_type": "audio", "codec_name": "aac", "channels": 6,
            "tags": {"language": "eng"}, "disposition": {"default": 1}});
        let audio = embedded(&audio).unwrap();
        assert_eq!(audio.display_title, "eng - AAC - 5.1 - Default");
        assert!(!text_subtitle(Some("hdmv_pgs_subtitle")) && text_subtitle(Some("ass")));
        assert_eq!(ratio(1920, 1080).as_deref(), Some("16:9"));
        assert_eq!(ratio(0, 0), None);
    }
}
