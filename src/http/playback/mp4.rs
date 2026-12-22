//! The parts of fragmented MP4 that copied HLS segments need. One FFmpeg run
//! reads from before a segment to past it; only its own fragments are kept.
use anyhow::{Context, Result, ensure};
use std::{ops::Range, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

/// The video stream is mapped first.
const VIDEO_TRACK: u32 = 1;

/// Run `command` and return its initialization segment and the fragments whose
/// video starts inside `window`, in seconds before `offset` was added.
pub(super) async fn fragments(
    mut command: Command,
    offset: f64,
    window: Range<f64>,
    limit: u64,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start segment reader")?;
    let mut stdout = child.stdout.take().context("missing segment output")?;
    tokio::time::timeout(Duration::from_secs(60), async {
        let (mut init, mut media) = (Vec::new(), Vec::new());
        let (mut scale, mut pending, mut keep) = (0, None, false);
        let mut past = false;
        while let Some((kind, data)) = next_box(&mut stdout, limit).await? {
            match &kind {
                b"ftyp" => init.extend(data),
                b"moov" => {
                    scale = video_timescale(&data[8..]).context("missing video track")?;
                    init.extend(data);
                }
                b"moof" => {
                    ensure!(scale > 0, "fragment before its header");
                    // A trailing audio fragment follows the video before it.
                    if let Some(at) = video_time(&data[8..]) {
                        let at = at as f64 / f64::from(scale) - offset;
                        if at >= window.end {
                            past = true;
                            break;
                        }
                        keep = window.contains(&at);
                    }
                    pending = keep.then_some(data);
                }
                b"mdat" => {
                    if let Some(moof) = pending.take() {
                        ensure!(
                            (media.len() + moof.len() + data.len()) as u64 <= limit,
                            "segment exceeds size limit"
                        );
                        media.extend(moof);
                        media.extend(data);
                    }
                }
                _ => {}
            }
        }
        ensure!(past || child.wait().await?.success(), "segment failed");
        ensure!(!init.is_empty() && !media.is_empty(), "empty segment");
        Ok((init, media))
    })
    .await
    .context("segment timed out")?
}

/// One top-level box, with its 8 byte header. `None` at the end of the output.
async fn next_box(
    input: &mut (impl AsyncRead + Unpin),
    limit: u64,
) -> Result<Option<([u8; 4], Vec<u8>)>> {
    let mut header = [0; 8];
    if input.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut header[1..]).await?;
    let size = u64::from(be32(&header, 0).unwrap_or_default());
    ensure!((8..=limit).contains(&size), "invalid MP4 box");
    let mut data = vec![0; size as usize];
    data[..8].copy_from_slice(&header);
    input.read_exact(&mut data[8..]).await?;
    Ok(Some(([header[4], header[5], header[6], header[7]], data)))
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// The bodies of the child boxes named `name`.
fn children<'a>(mut data: &'a [u8], name: &'a [u8; 4]) -> impl Iterator<Item = &'a [u8]> {
    std::iter::from_fn(move || {
        loop {
            let size = be32(data, 0)? as usize;
            let body = data.get(8..size)?;
            let found = data.get(4..8) == Some(name);
            data = &data[size..];
            if found {
                return Some(body);
            }
        }
    })
}

fn child<'a>(data: &'a [u8], name: &'a [u8; 4]) -> Option<&'a [u8]> {
    children(data, name).next()
}

fn video_timescale(moov: &[u8]) -> Option<u32> {
    let track = children(moov, b"trak").find(|track| {
        child(track, b"tkhd").is_some_and(|head| {
            be32(head, if head.first() == Some(&1) { 20 } else { 12 }) == Some(VIDEO_TRACK)
        })
    })?;
    let header = child(child(track, b"mdia")?, b"mdhd")?;
    be32(header, if header.first() == Some(&1) { 20 } else { 12 }).filter(|n| *n > 0)
}

/// Presentation time of the first video sample, which is a keyframe.
fn video_time(moof: &[u8]) -> Option<i64> {
    let track = children(moof, b"traf")
        .find(|track| child(track, b"tfhd").and_then(|h| be32(h, 4)) == Some(VIDEO_TRACK))?;
    let decode = child(track, b"tfdt")?;
    let decode = if decode.first() == Some(&1) {
        u64::from_be_bytes(decode.get(4..12)?.try_into().ok()?)
    } else {
        u64::from(be32(decode, 4)?)
    };
    let run = child(track, b"trun")?;
    let flags = be32(run, 0)? & 0xff_ffff;
    let mut at = 8;
    // Data offset, first sample flags, then the first sample's own fields.
    for flag in [0x1, 0x4, 0x100, 0x200, 0x400] {
        if flags & flag != 0 {
            at += 4;
        }
    }
    let shift = if flags & 0x800 != 0 {
        be32(run, at)? as i32
    } else {
        0
    };
    i64::try_from(decode).ok()?.checked_add(shift.into())
}

/// The RFC 6381 name of the video in an initialization segment.
pub(super) fn video_codec(init: &[u8]) -> Option<String> {
    let config = |name: &[u8; 4]| {
        let at = init.windows(4).position(|w| w == name)?;
        init.get(at + 4..)
    };
    if let Some(c) = config(b"avcC") {
        // Profile, compatibility and level.
        Some(format!(
            "avc1.{:02X}{:02X}{:02X}",
            c.get(1)?,
            c.get(2)?,
            c.get(3)?
        ))
    } else if let Some(c) = config(b"hvcC") {
        let profile = *c.get(1)?;
        let space = ["", "A", "B", "C"][usize::from(profile >> 6)];
        let tier = if profile & 0x20 != 0 { 'H' } else { 'L' };
        let mut name = format!(
            "hvc1.{space}{}.{:X}.{tier}{}",
            profile & 0x1f,
            be32(c, 2)?.reverse_bits(),
            c.get(12)?
        );
        let constraints = c.get(6..12)?;
        let used = constraints
            .iter()
            .rposition(|b| *b != 0)
            .map_or(0, |n| n + 1);
        for byte in &constraints[..used] {
            name.push_str(&format!(".{byte:X}"));
        }
        Some(name)
    } else if let Some(c) = config(b"av1C") {
        let (first, second) = (*c.get(1)?, *c.get(2)?);
        let depth = match (second & 0x40 != 0, second & 0x20 != 0) {
            (true, true) => 12,
            (true, false) => 10,
            _ => 8,
        };
        let tier = if second & 0x80 != 0 { 'H' } else { 'M' };
        Some(format!(
            "av01.{}.{:02}{tier}.{depth:02}",
            first >> 5,
            first & 0x1f
        ))
    } else {
        // Version and flags precede the profile, level and depth.
        let c = config(b"vpcC")?;
        Some(format!(
            "vp09.{:02}.{:02}.{:02}",
            c.get(4)?,
            c.get(5)?,
            c.get(6)? >> 4
        ))
    }
}
