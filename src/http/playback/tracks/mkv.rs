//! The text tracks of a Matroska file, without reading the whole file.
//!
//! FFmpeg finds the lines of a subtitle by reading everything between them. Most
//! files list each line in their index, the Cues, with its place. This reads the
//! index and then only the lines, and copies them unchanged into a small Matroska
//! file in memory. FFmpeg converts that one, so compression, markup and styles
//! are treated as before.
//!
//! The file is not trusted. Every size is checked against what holds it, and
//! anything unusual gives None: then FFmpeg reads the file itself.
use std::{
    collections::HashMap,
    ops::Range,
    process::Stdio,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
};

use crate::library::volume::{Error, MediaInput, Random};

const HEAD: usize = 512 << 10;
const MAX_CUES: u64 = 64 << 20;
const MAX_TAGS: u64 = 16 << 20;
const MAX_BLOCK: usize = 1 << 20;
const MAX_TEXT: usize = 32 << 20;
const MAX_LINES: usize = 200_000;
/// What is read for a line at first. Most lines are far shorter.
const LINE: usize = 4 << 10;
/// Lines of one track that are longer than that, and need another read.
const MAX_LONGER: usize = 400;
/// Lines that lie this close together are read at once.
const GAP: u64 = 32 << 10;
const GROUP: u64 = 256 << 10;
/// Reads at the same time. The line to a NAS at home is shared with players.
const WAYS: usize = 4;
/// Tracks at the same time.
static TRACKS_READ: Semaphore = Semaphore::const_new(2);

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const INFO: u32 = 0x1549_A966;
const TRACKS: u32 = 0x1654_AE6B;
const CLUSTER: u32 = 0x1F43_B675;
const CUES: u32 = 0x1C53_BB6B;
const TAGS: u32 = 0x1254_C367;
const TRACK: u32 = 0xAE;
const GROUPED: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const SIMPLE: u32 = 0xA3;

/// A variable-length number and its length. IDs keep the marker bit.
fn number(data: &[u8], marker: bool) -> Option<(u64, usize)> {
    let first = *data.first()?;
    let len = first.leading_zeros() as usize + 1;
    let bytes = data.get(..len.min(9))?;
    if len > 8 {
        return None;
    }
    let mut value = u64::from(if marker || len == 8 {
        first & if marker { 0xff } else { 0 }
    } else {
        first & (0xff >> len)
    });
    for byte in &bytes[1..] {
        value = value << 8 | u64::from(*byte);
    }
    // All ones means an unknown size.
    (marker || value != (1 << (7 * len)) - 1).then_some((value, len))
}

/// The ID, the length of the header and the size of the element that starts here.
fn header(data: &[u8]) -> Option<(u32, usize, u64)> {
    let (id, a) = number(data, true)?;
    let (size, b) = number(data.get(a..)?, false)?;
    Some((u32::try_from(id).ok()?, a + b, size))
}

/// The elements inside `data`, which must fill it exactly.
fn children(data: &[u8]) -> Option<Vec<(u32, Range<usize>)>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let (id, head, size) = header(&data[at..])?;
        let start = at + head;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        if end > data.len() {
            return None;
        }
        found.push((id, start..end));
        at = end;
    }
    Some(found)
}

fn child(data: &[u8], id: u32) -> Option<&[u8]> {
    children(data)?
        .into_iter()
        .find(|(found, _)| *found == id)
        .map(|(_, range)| &data[range])
}

fn unsigned(data: &[u8]) -> Option<u64> {
    (data.len() <= 8).then(|| data.iter().fold(0, |sum, byte| sum << 8 | u64::from(*byte)))
}

fn unsigned_child(data: &[u8], id: u32) -> Option<u64> {
    child(data, id).and_then(unsigned)
}

fn element(out: &mut Vec<u8>, id: u32, data: &[u8]) {
    let bytes = id.to_be_bytes();
    out.extend(&bytes[id.leading_zeros() as usize / 8..]);
    out.extend((data.len() as u64 | 1 << 56).to_be_bytes());
    out.extend(data);
}

struct Track {
    /// The whole entry, unchanged.
    entry: Vec<u8>,
    number: u64,
    uid: u64,
    kind: u64,
    codec: Vec<u8>,
}

fn tracks(data: &[u8]) -> Option<Vec<Track>> {
    let mut found = Vec::new();
    for (id, range) in children(data)? {
        if id != TRACK {
            continue;
        }
        let entry = &data[range];
        found.push(Track {
            number: unsigned_child(entry, 0xD7)?,
            uid: unsigned_child(entry, 0x73C5)?,
            kind: unsigned_child(entry, 0x83)?,
            codec: child(entry, 0x86)?.to_vec(),
            entry: entry.to_vec(),
        });
    }
    // FFmpeg counts its streams the same way for these kinds only.
    let known = |track: &Track| matches!(track.kind, 1 | 2 | 17) && !track.codec.is_empty();
    found.iter().all(known).then_some(found)
}

/// How many lines the writer of the file counted for this track.
fn counted(tags: &[u8], uid: u64) -> Option<usize> {
    for (_, range) in children(tags)?.into_iter().filter(|(id, _)| *id == 0x7373) {
        let tag = &tags[range];
        let target = child(tag, 0x63C0).and_then(|target| unsigned_child(target, 0x63C5));
        if target != Some(uid) {
            continue;
        }
        for (_, range) in children(tag)?.into_iter().filter(|(id, _)| *id == 0x67C8) {
            let simple = &tag[range];
            if child(simple, 0x45A3) == Some(b"NUMBER_OF_FRAMES") {
                let text = std::str::from_utf8(child(simple, 0x4487)?).ok()?;
                return text.trim_end_matches('\0').parse().ok();
            }
        }
    }
    None
}

/// One line in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    /// The cluster, and the distance from the start of its content.
    cluster: u64,
    relative: u64,
    time: u64,
}

impl Place {
    /// The first byte that the line can start at. The header of a cluster has 5
    /// to 12 bytes.
    fn earliest(&self) -> u64 {
        self.cluster + 5 + self.relative
    }
}

fn places(cues: &[u8], number: u64, segment: &Range<u64>) -> Option<Vec<Place>> {
    let mut found = Vec::new();
    for (_, range) in children(cues)?.into_iter().filter(|(id, _)| *id == 0xBB) {
        let point = &cues[range];
        let time = unsigned_child(point, 0xB3)?;
        for (_, range) in children(point)?.into_iter().filter(|(id, _)| *id == 0xB7) {
            let position = &point[range];
            if unsigned_child(position, 0xF7)? != number {
                continue;
            }
            let place = Place {
                cluster: segment.start.checked_add(unsigned_child(position, 0xF1)?)?,
                relative: unsigned_child(position, 0xF0)?,
                time,
            };
            let start = place.cluster.checked_add(place.relative)?;
            if start.checked_add(16)? > segment.end || found.len() >= MAX_LINES {
                return None;
            }
            found.push(place);
        }
    }
    found.sort_unstable();
    // A line cannot lie beyond the next cluster. The groups count on this order.
    let rising = found
        .windows(2)
        .all(|two| two[0].earliest() < two[1].earliest());
    rising.then_some(found)
}

enum Line {
    /// The element with its own time set to zero, and what that time was.
    Whole(Vec<u8>, i16),
    /// It is this long.
    Longer(usize),
}

/// The block at the start of `data`, if it is a plain one of this track.
fn line(data: &[u8], number: u64) -> Option<Line> {
    let (id, head, size) = header(data)?;
    if id != GROUPED && id != SIMPLE {
        return None;
    }
    let len = head.checked_add(usize::try_from(size).ok()?)?;
    if len > MAX_BLOCK {
        return None;
    }
    let block = |body: &[u8]| -> Option<(usize, i16)> {
        let (track, at) = self::number(body, false)?;
        let head = body.get(at..at + 3)?;
        // Laced blocks hold several lines.
        (track == number && head[2] & 0x06 == 0)
            .then(|| (at, i16::from_be_bytes([head[0], head[1]])))
    };
    if data.len() < len {
        // Enough to see that a block of this kind can start here.
        return (data.len() >= head + 2 && (id == SIMPLE || data[head] != 0))
            .then_some(Line::Longer(len));
    }
    let start = if id == SIMPLE {
        head
    } else {
        let inside = children(&data[head..len])?;
        let mut blocks = inside.iter().filter(|(id, _)| *id == BLOCK);
        let found = blocks.next()?;
        if blocks.next().is_some() || inside.iter().any(|(id, _)| *id == 0xAF) {
            return None;
        }
        head + found.1.start
    };
    let (at, time) = block(&data[start..len])?;
    let mut raw = data[..len].to_vec();
    raw[start + at..start + at + 2].fill(0);
    Some(Line::Whole(raw, time))
}

struct Found {
    /// EBML header, segment, info and the one track.
    head: Vec<u8>,
    number: u64,
    places: Vec<Place>,
    /// What FFmpeg takes as the start of the file, in milliseconds.
    start_ms: i64,
}

async fn body(file: &Random, at: u64, id: u32, limit: u64) -> Result<Option<Bytes>, Error> {
    let head = file.read(at, 12).await?;
    let Some((found, len, size)) = header(&head) else {
        return Ok(None);
    };
    let fits = at
        .checked_add(len as u64 + size)
        .is_some_and(|end| end <= file.size());
    if found != id || size > limit || !fits {
        return Ok(None);
    }
    file.read(at + len as u64, size as usize).await.map(Some)
}

/// The first time of a sound or picture, which FFmpeg makes the start. It does
/// not count what a sound codec needs to get going.
fn starts(cluster: &[u8], tracks: &[Track]) -> Option<i64> {
    let (id, mut at, _) = header(cluster)?;
    if id != CLUSTER {
        return None;
    }
    let mut base = None;
    let mut first: HashMap<u64, i64> = HashMap::new();
    let played = tracks.iter().filter(|track| track.kind != 17).count();
    while first.len() < played {
        let (id, head, size) = header(cluster.get(at..)?)?;
        let start = at + head;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        let block = match id {
            0xE7 => {
                base = Some(i64::try_from(unsigned(cluster.get(start..end)?)?).ok()?);
                None
            }
            SIMPLE => Some(start),
            GROUPED => {
                let (id, head, _) = header(cluster.get(start..)?)?;
                (id == BLOCK).then_some(start + head)
            }
            _ => None,
        };
        if let Some(block) = block {
            let (number, len) = number(cluster.get(block..)?, false)?;
            let time = cluster.get(block + len..block + len + 2)?;
            let time = i64::from(i16::from_be_bytes([time[0], time[1]]));
            if tracks.iter().any(|t| t.number == number && t.kind != 17) {
                first.entry(number).or_insert(base?.checked_add(time)?);
            }
        }
        at = end;
    }
    first.into_values().min()
}

async fn find(file: &Random, stream: u32) -> Result<Option<Found>, Error> {
    let head = file.read(0, HEAD).await?;
    let Some((EBML, ebml, size)) = header(&head) else {
        return Ok(None);
    };
    let top = ebml as u64 + size;
    let Some((SEGMENT, len, size)) = usize::try_from(top)
        .ok()
        .and_then(|top| header(head.get(top..)?))
    else {
        return Ok(None);
    };
    let start = top + len as u64;
    // One segment that ends with the file.
    if start.checked_add(size) != Some(file.size()) {
        return Ok(None);
    }
    let segment = start..file.size();
    let mut at = start;
    let (mut info, mut entries, mut cluster) = (None, None, None);
    let (mut cues, mut tags) = (None, None);
    // The elements before the first cluster. Attached fonts are passed over.
    for _ in 0..64 {
        if at + 12 > segment.end {
            break;
        }
        let near = usize::try_from(at).ok().filter(|at| at + 12 <= head.len());
        let next = match near {
            Some(at) => header(&head[at..]),
            None => header(&file.read(at, 12).await?),
        };
        let Some((id, len, size)) = next else {
            return Ok(None);
        };
        if id == CLUSTER {
            cluster = Some(at);
            break;
        }
        let Some(end) = (at + len as u64)
            .checked_add(size)
            .filter(|e| *e <= segment.end)
        else {
            return Ok(None);
        };
        match id {
            CUES => cues = Some(at),
            TAGS => tags = Some(at),
            INFO | TRACKS | SEEK_HEAD => {
                let Some(data) = body(file, at, id, 8 << 20).await? else {
                    return Ok(None);
                };
                match id {
                    INFO => info = Some(data),
                    TRACKS => entries = Some(data),
                    _ => {
                        let Some(seeks) = children(&data) else {
                            return Ok(None);
                        };
                        for (_, range) in seeks.into_iter().filter(|(id, _)| *id == 0x4DBB) {
                            let seek = &data[range];
                            let place = unsigned_child(seek, 0x53AC)
                                .and_then(|place| start.checked_add(place))
                                .filter(|place| place + 12 <= segment.end);
                            match unsigned_child(seek, 0x53AB) {
                                Some(id) if id == u64::from(CUES) => cues = place.or(cues),
                                Some(id) if id == u64::from(TAGS) => tags = place.or(tags),
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        at = end;
    }
    let (Some(info), Some(entries), Some(cluster), Some(cues), Some(tags)) =
        (info, entries, cluster, cues, tags)
    else {
        return Ok(None);
    };
    // Times in milliseconds, as nearly every file has them.
    if unsigned_child(&info, 0x2A_D7B1).unwrap_or(1_000_000) != 1_000_000 {
        return Ok(None);
    }
    let Some(all) = tracks(&entries) else {
        return Ok(None);
    };
    let Some(track) = usize::try_from(stream).ok().and_then(|at| all.get(at)) else {
        return Ok(None);
    };
    if track.kind != 17 || !track.codec.starts_with(b"S_TEXT/") {
        return Ok(None);
    }
    let Some(tags) = body(file, tags, TAGS, MAX_TAGS).await? else {
        return Ok(None);
    };
    let Some(count) = counted(&tags, track.uid).filter(|count| (1..=MAX_LINES).contains(count))
    else {
        return Ok(None);
    };
    let Some(cues) = body(file, cues, CUES, MAX_CUES).await? else {
        return Ok(None);
    };
    // A writer may list only some lines. The count must be the one in the tags.
    let Some(places) = places(&cues, track.number, &segment).filter(|p| p.len() == count) else {
        return Ok(None);
    };
    let first = file.read(cluster, HEAD).await?;
    let Some(start_ms) = starts(&first, &all) else {
        return Ok(None);
    };
    let mut out = head[..top as usize].to_vec();
    out.extend(SEGMENT.to_be_bytes());
    // The size of the segment stays open.
    out.extend([0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    element(&mut out, INFO, &info);
    let mut entry = Vec::new();
    element(&mut entry, TRACK, &track.entry);
    element(&mut out, TRACKS, &entry);
    Ok(Some(Found {
        head: out,
        number: track.number,
        places,
        start_ms,
    }))
}

/// Neighbours in one read.
fn groups(places: &[Place]) -> Vec<Range<usize>> {
    let mut groups: Vec<Range<usize>> = Vec::new();
    for (at, place) in places.iter().enumerate() {
        if let Some(group) = groups.last_mut() {
            let first = places[group.start].earliest();
            let last = places[group.end - 1].earliest() + LINE as u64;
            if place.earliest() <= last + GAP && place.earliest() + LINE as u64 - first <= GROUP {
                group.end = at + 1;
                continue;
            }
        }
        groups.push(at..at + 1);
    }
    groups
}

/// The lines of one group, each in a cluster of its own.
async fn lines(
    file: &Random,
    places: &[Place],
    number: u64,
    longer: &AtomicUsize,
) -> Result<Option<Lines>, Error> {
    let start = places[0].earliest();
    let last = places[places.len() - 1].earliest();
    let data = file.read(start, (last - start) as usize + LINE + 8).await?;
    let mut lines = Lines::default();
    for place in places {
        let from = (place.earliest() - start) as usize;
        let mut fits = None;
        // Where the line starts depends on the length of the cluster's header.
        // Only one of these places can hold a block of this track.
        for shift in 0..8 {
            let found = match data.get(from + shift..).and_then(|data| line(data, number)) {
                Some(Line::Longer(len)) => {
                    if longer.fetch_add(1, Ordering::Relaxed) >= MAX_LONGER {
                        return Ok(None);
                    }
                    let more = file.read(place.earliest() + shift as u64, len).await?;
                    line(&more, number)
                }
                found => found,
            };
            if let Some(Line::Whole(raw, time)) = found
                && fits.replace((raw, time)).is_some()
            {
                return Ok(None);
            }
        }
        let Some((raw, time)) = fits else {
            return Ok(None);
        };
        // All lines of a cluster agree on its time.
        let Some(base) = i64::try_from(place.time)
            .ok()
            .map(|at| at - i64::from(time))
        else {
            return Ok(None);
        };
        lines.bases.push((place.cluster, base));
        let mut cluster = Vec::with_capacity(raw.len() + 16);
        element(&mut cluster, 0xE7, &place.time.to_be_bytes());
        cluster.extend(raw);
        element(&mut lines.data, CLUSTER, &cluster);
    }
    Ok(Some(lines))
}

#[derive(Default)]
struct Lines {
    data: Vec<u8>,
    bases: Vec<(u64, i64)>,
}

/// A small file with only this track, and the start of the original.
async fn extract(file: &Random, stream: u32) -> Result<Option<(Vec<u8>, i64)>, Error> {
    let Some(found) = find(file, stream).await? else {
        return Ok(None);
    };
    let mut out = found.head;
    let mut bases = HashMap::new();
    let groups = groups(&found.places);
    let longer = AtomicUsize::new(0);
    let mut parts = stream::iter(groups)
        .map(|group| lines(file, &found.places[group], found.number, &longer))
        .buffered(WAYS);
    while let Some(part) = parts.try_next().await? {
        let Some(part) = part else {
            return Ok(None);
        };
        let agree = part
            .bases
            .iter()
            .all(|(cluster, base)| *base >= 0 && *bases.entry(*cluster).or_insert(*base) == *base);
        if !agree || out.len() + part.data.len() > MAX_TEXT {
            return Ok(None);
        }
        out.extend(part.data);
    }
    Ok(Some((out, found.start_ms)))
}

/// The track as FFmpeg writes it with these options, or None when FFmpeg has to
/// read the file itself.
pub(super) async fn read(
    input: &MediaInput,
    stream: u32,
    options: &[&str],
    limit: u64,
) -> Result<Option<Vec<u8>>> {
    let place = TRACKS_READ.acquire().await?;
    let file = input.random().await?;
    let Some((small, start_ms)) = extract(&file, stream).await? else {
        return Ok(None);
    };
    // The same version as at the start.
    input.random().await?;
    drop(place);
    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-protocol_whitelist", "pipe"])
        .args(["-f", "matroska", "-copyts", "-itsoffset"])
        .arg(format!("{:.3}", -start_ms as f64 / 1000.))
        .args(["-i", "pipe:0", "-map", "0:0"])
        .args(options)
        .arg("pipe:1")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("start subtitle converter")?;
    let mut stdin = ffmpeg.stdin.take().context("missing subtitle input")?;
    let stdout = ffmpeg.stdout.take().context("missing subtitle output")?;
    tokio::time::timeout(Duration::from_secs(60), async {
        let write = async move {
            stdin.write_all(&small).await?;
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            let mut output = Vec::new();
            stdout.take(limit + 1).read_to_end(&mut output).await?;
            ensure!(output.len() as u64 <= limit, "subtitle is too large");
            Ok(output)
        };
        let ((), output) = tokio::try_join!(write, read)?;
        ensure!(ffmpeg.wait().await?.success(), "subtitle conversion failed");
        Ok(Some(output))
    })
    .await
    .context("subtitle conversion timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_elements_keep_to_their_bounds() {
        assert_eq!(number(&[0x81], false), Some((1, 1)));
        assert_eq!(number(&[0x40, 0x02], false), Some((2, 2)));
        assert_eq!(
            number(&[0x1A, 0x45, 0xDF, 0xA3], true),
            Some((0x1A45_DFA3, 4))
        );
        // An unknown size, a number that is cut off, none at all.
        assert_eq!(number(&[0xff], false), None);
        assert_eq!(
            number(&[0x01, 255, 255, 255, 255, 255, 255, 255], false),
            None
        );
        assert_eq!(number(&[0x40], false), None);
        assert_eq!((number(&[0], false), number(&[], true)), (None, None));
        let mut data = Vec::new();
        element(&mut data, 0xD7, &[7]);
        element(&mut data, 0x22_B59C, b"dan");
        assert_eq!(unsigned_child(&data, 0xD7), Some(7));
        assert_eq!(child(&data, 0x22_B59C), Some(&b"dan"[..]));
        // One that is longer than what holds it.
        assert!(children(&data[..data.len() - 1]).is_none());
    }

    #[test]
    fn only_a_plain_block_of_the_track_is_a_line() {
        let mut simple = Vec::new();
        element(&mut simple, SIMPLE, b"\x83\x00\x05\x00text");
        let Some(Line::Whole(raw, 5)) = line(&simple, 3) else {
            panic!("not found");
        };
        assert!(raw.ends_with(b"\x83\x00\x00\x00text"));
        assert!(line(&simple, 4).is_none());
        assert!(matches!(line(&simple[..12], 3), Some(Line::Longer(n)) if n == simple.len()));
        let mut laced = Vec::new();
        element(&mut laced, SIMPLE, b"\x83\x00\x05\x06text");
        assert!(line(&laced, 3).is_none());
    }

    #[test]
    fn lines_beyond_the_next_cluster_are_refused() {
        let point = |time: u8, cluster: u16, relative: u16| {
            let (mut position, mut point, mut cue) = (Vec::new(), Vec::new(), Vec::new());
            element(&mut position, 0xF7, &[3]);
            element(&mut position, 0xF1, &cluster.to_be_bytes());
            element(&mut position, 0xF0, &relative.to_be_bytes());
            element(&mut point, 0xB3, &[time]);
            element(&mut point, 0xB7, &position);
            element(&mut cue, 0xBB, &point);
            cue
        };
        let read = |points: &[Vec<u8>]| places(&points.concat(), 3, &(100..60_000));
        let good = read(&[point(1, 0, 50), point(2, 0, 9000), point(3, 20_000, 10)]).unwrap();
        assert_eq!(groups(&good), std::slice::from_ref(&(0..3)));
        // The second starts after the third, in a cluster that comes before it.
        assert!(read(&[point(1, 0, 50), point(2, 0, 30_000), point(3, 20_000, 10)]).is_none());
        assert!(read(&[point(1, 0, 50), point(2, 0, 50)]).is_none());
        assert!(read(&[point(1, 50_000, 50_000)]).is_none());
    }

    async fn run(program: &mut Command) -> Vec<u8> {
        let out = program.output().await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn time(ms: u32) -> String {
        let (s, ms) = (ms / 1000, ms % 1000);
        format!("{:02}:{:02}:{:02},{ms:03}", s / 3600, s / 60 % 60, s % 60)
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs FFmpeg"]
    async fn the_index_gives_the_same_text_as_the_whole_file() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        let texts = [
            "Grüße, Ärger & Öl",
            "こんにちは、世界",
            "<i>kursiv</i> and <b>bold</b>",
            "two\nlines",
            "{\\an8}above",
            "a < b > c & d",
            "<font color=\"#ff0000\">red</font>",
        ];
        let srt: String = (0..60)
            .map(|n| {
                let start = 1500 + n * 2900;
                let end = start + if n % 7 == 0 { 3500 } else { 2100 };
                let text = texts[n as usize % texts.len()];
                format!(
                    "{}\n{} --> {}\n{text} {n}\n\n",
                    n + 1,
                    time(start),
                    time(end)
                )
            })
            .collect();
        std::fs::write(folder.join("a.srt"), srt).unwrap();
        let film = async |name: &str, count: &str, late: &str| {
            let path = folder.join(name);
            run(Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc2=s=320x180:r=10:d=180")
                .args(["-f", "lavfi", "-i", "sine=d=180", "-i"])
                .arg(folder.join("a.srt"))
                .args(["-map", "0", "-map", "1", "-map", "2", "-map", "2"])
                .args([
                    "-c:v", "mpeg4", "-c:a", "ac3", "-c:s:0", "srt", "-c:s:1", "ass",
                ])
                .args(["-output_ts_offset", late])
                .args(["-metadata:s:s:0", &format!("NUMBER_OF_FRAMES={count}")])
                .args(["-metadata:s:s:1", "NUMBER_OF_FRAMES=60"])
                .arg(&path))
            .await;
            path
        };
        for (name, late) in [("a.mkv", "0"), ("late.mkv", "0.4")] {
            let path = film(name, "60", late).await;
            let input = MediaInput::Path(path.clone());
            for (track, options) in [
                (2, &["-f", "webvtt"][..]),
                (3, &["-f", "webvtt"]),
                (3, &["-c", "copy", "-f", "ass"]),
            ] {
                let whole = run(Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&path)
                    .args(["-map", &format!("0:{track}")])
                    .args(options)
                    .arg("pipe:1"))
                .await;
                let text = read(&input, track, options, 1 << 20)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    String::from_utf8(text).unwrap(),
                    String::from_utf8(whole).unwrap()
                );
            }
            // Pictures and sound are not text.
            assert!(read(&input, 0, &[], 1 << 20).await.unwrap().is_none());
            assert!(read(&input, 9, &[], 1 << 20).await.unwrap().is_none());
        }
        // The index may lack lines when the counts differ.
        let short = MediaInput::Path(film("short.mkv", "61", "0").await);
        assert!(
            read(&short, 2, &["-f", "webvtt"], 1 << 20)
                .await
                .unwrap()
                .is_none()
        );

        // Damaged files give an answer or none, but never a panic.
        let good = std::fs::read(folder.join("a.mkv")).unwrap();
        let cues = good
            .windows(4)
            .rposition(|w| w == CUES.to_be_bytes())
            .unwrap();
        let path = folder.join("damaged.mkv");
        for n in 0..600_usize {
            let mut bad = good.clone();
            let at = if n % 2 == 0 {
                n * 7 % 4000
            } else {
                cues + n * 13 % 6000
            };
            let at = at.min(bad.len() - 1);
            bad[at] = bad[at].wrapping_add(1 + (n * 37 % 255) as u8);
            if n % 10 == 0 {
                bad.truncate(good.len() / 600 * n);
            }
            std::fs::write(&path, bad).unwrap();
            let file = MediaInput::Path(path.clone()).random().await.unwrap();
            let _ = extract(&file, 2).await;
        }
    }
}
