//! Source facts for the item detail response. Never send the whole tag
//! dictionary to a provider. The catalog parser selects its own identity hints.
use std::{
    collections::BTreeMap,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use lofty::{
    config::{ParseOptions, ParsingMode},
    file::{FileType, TaggedFileExt},
    probe::Probe,
    tag::{ItemKey, ItemValue, TagType},
};
use serde::Serialize;
use serde_json::Value;

use crate::library::volume::{self, Blocking};

// Seek over media payloads. Bound cumulative reads across all tag blocks.
pub(crate) struct LimitedFile {
    file: BufReader<Blocking>,
    left: usize,
}

impl LimitedFile {
    pub(crate) fn new(file: Blocking, left: usize) -> Self {
        Self {
            file: BufReader::new(file),
            left,
        }
    }
}

impl Read for LimitedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = buf.len().min(self.left);
        let n = self.file.read(&mut buf[..size])?;
        self.left -= n;
        Ok(n)
    }
}

impl Seek for LimitedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

// Some download services use custom text fields that Lofty cannot map.
// Ask FFprobe for these explicitly. Arbitrary comments, paths, account IDs,
// purchase history, URLs, fingerprints and binary frames stay out of responses.
pub(super) const EXTRA: &str = concat!(
    "artists,albumartists,composer,conductor,performer,lyricist,genre,work,movement,movementname,",
    "label,catalognumber,barcode,isrc,originaldate,releasedate,releasestatus,releasecountry,releasetype,",
    "tracktotal,totaltracks,disctotal,totaldiscs,compilation,artistsort,albumsort,albumartistsort,",
    "musicbrainz_releasetrackid,musicbrainz_workid,acoustid_id,",
    "replaygain_track_gain,replaygain_track_peak,replaygain_album_gain,replaygain_album_peak,",
    "r128_track_gain,r128_album_gain,tidal_track_id,deezer_track_id,deezer_artist_id,",
    "itunes_album_id,itunes_track_id,itunes_artist_id,spotify_track_id,",
    "artist_credit,artists_credit,albumartists_credit,artists_sort,albumartists_sort,",
    "bpm,initialkey,mood,media,script,TSRC,TMED,TDOR,TSO2,",
    "MusicBrainz Album Id,MusicBrainz Album Artist Id,MusicBrainz Artist Id,MusicBrainz Track Id,",
    "MusicBrainz Release Track Id,MusicBrainz Release Group Id,MusicBrainz Work Id,",
    "MusicBrainz Album Release Country,MusicBrainz Album Type,MusicBrainz Album Status,",
    "musicbrainz_albumtype,musicbrainz_albumstatus,Original Date,Original Year,originalyear,",
    "Artist Credit,Album Artist Credit,albumartist_credit,album_artists,discsubtitle,Disc Subtitle,",
    "sort_name,sort_album,sort_artist,sort_album_artist,sort_composer,composersort,artist-sort,",
    "grouping,publisher,asin,genius_track_id,arranger,remixer,mixer,producer,engineer,orchestra,",
    "ensemble,soloist,featured_artist,performers,writer,librettist,movementnumber,movementtotal,",
    "movement number,movement total,movement name,work title,worktitle,MusicBrainz Original Album Id,"
);

const MAX_VALUES: usize = 512;
const MAX_TEXT: usize = 64 * 1024;
const MAX_VALUE: usize = 4096;

#[derive(Default, Serialize)]
struct Music {
    formats: Vec<&'static str>,
    tags: BTreeMap<String, Vec<String>>,
    truncated: bool,
    has_lyrics: bool,
    #[serde(skip)]
    lyrics: Option<String>,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    count: usize,
}

impl Music {
    fn push(&mut self, name: &str, value: &str) {
        if value.trim().is_empty() {
            return;
        }
        if self.count >= MAX_VALUES
            || value.len() > MAX_VALUE
            || self.bytes + value.len() + name.len() > MAX_TEXT
            || value.contains('\0')
        {
            self.truncated = true;
            return;
        }
        self.count += 1;
        self.bytes += name.len() + value.len();
        self.tags
            .entry(name.to_owned())
            .or_default()
            .push(value.to_owned());
    }

    fn read(file: Blocking, path: &Path) -> Self {
        // The parser still reads through some ID3 picture frames when art
        // decoding is disabled. Several real tags exceed 17 MiB.
        let mut reader = LimitedFile::new(file, 32 << 20);
        let mut result = Self::parse(&mut reader, path).unwrap_or_default();
        result.truncated |= reader.left == 0;
        result
    }

    fn parse(reader: &mut LimitedFile, path: &Path) -> Option<Self> {
        let probe = match FileType::from_path(path) {
            Some(FileType::Mpeg) => Probe::with_file_type(reader, FileType::Mpeg),
            _ => Probe::new(reader).guess_file_type().ok()?,
        };
        let tagged = probe
            .options(
                ParseOptions::new()
                    .read_properties(false)
                    .read_cover_art(false)
                    .parsing_mode(ParsingMode::Relaxed),
            )
            .read()
            .ok()?;
        let mut result = Self::default();
        for tag in tagged.tags() {
            let format = match tag.tag_type() {
                TagType::VorbisComments => "vorbis",
                TagType::Id3v2 => "id3v2",
                TagType::Id3v1 => "id3v1",
                TagType::Ape => "ape",
                TagType::Mp4Ilst => "mp4",
                TagType::RiffInfo => "riff",
                TagType::AiffText => "aiff",
                _ => continue,
            };
            result.formats.push(format);
            // Prefer richer tags if a file also carries the fixed-width ID3v1 trailer.
            if tag.tag_type() == TagType::Id3v1 && tagged.tags().len() > 1 {
                continue;
            }
            for item in tag.items() {
                let ItemValue::Text(value) = item.value() else {
                    continue;
                };
                if matches!(item.key(), ItemKey::Lyrics | ItemKey::UnsyncLyrics) {
                    if !value.trim().is_empty()
                        && value.len() <= MAX_LYRICS
                        && !value.contains('\0')
                        && result.lyrics.is_none()
                    {
                        result.has_lyrics = true;
                        result.lyrics = Some(value.clone());
                    }
                } else if let Some(key) = public_key(item.key()) {
                    result.push(&key, value);
                }
            }
        }
        Some(result)
    }

    // FFprobe can flatten repeated fields. Use it only to fill missing keys.
    fn supplement(&mut self, source: &mut Value) {
        let Some(tags) = source.get_mut("tags").and_then(Value::as_object_mut) else {
            return;
        };
        tags.retain(|name, value| {
            let name = name.to_ascii_lowercase();
            let original =
                name == "language" || super::BASE_TAGS.split(',').any(|allowed| name == allowed);
            let Some(text) = value.as_str() else {
                return false;
            };
            if text.len() > MAX_VALUE || text.contains('\0') {
                self.truncated = true;
                return false;
            }
            if original
                || EXTRA
                    .split_terminator(',')
                    .any(|allowed| name.eq_ignore_ascii_case(allowed))
            {
                let key = supplement_key(&name);
                if !self.tags.contains_key(&key) {
                    self.push(&key, text);
                }
            }
            original
                || matches!(
                    name.as_str(),
                    "replaygain_track_gain"
                        | "replaygain_track_peak"
                        | "replaygain_album_gain"
                        | "replaygain_album_peak"
                        | "r128_track_gain"
                        | "r128_album_gain"
                )
        });
    }
}

// FFprobe exposes freeform MP4 fields with spaces and Picard tags with
// underscores. Fold only allowlisted field names, never the tag values.
fn supplement_key(name: &str) -> String {
    let compact = name.replace([' ', '_', '-'], "");
    let canonical = match compact.as_str() {
        "albumartist" | "albumartists" | "originaldate" | "originalyear" | "discsubtitle"
        | "movementnumber" | "movementtotal" | "movementname" => return compact,
        "worktitle" => "work",
        "artistcredit" => "artist_credit",
        "albumartistcredit" => "albumartist_credit",
        "sortname" => "titlesort",
        "sortalbum" => "albumsort",
        "sortartist" | "artistsort" => "artistsort",
        "sortalbumartist" => "albumartistsort",
        "sortcomposer" => "composersort",
        "musicbrainzalbumtype" => "releasetype",
        "musicbrainzalbumstatus" => "releasestatus",
        "musicbrainzalbumreleasecountry" => "releasecountry",
        "musicbrainztrackid" => "musicbrainz_trackid",
        "musicbrainzoriginalalbumid" => "musicbrainz_originalalbumid",
        "disc" | "discnumber" => "discnumber",
        "track" | "tracknumber" => "tracknumber",
        "totaldiscs" => "disctotal",
        "totaltracks" => "tracktotal",
        _ => {
            return ItemKey::from_key(TagType::VorbisComments, name)
                .or_else(|| ItemKey::from_key(TagType::Id3v2, name))
                .and_then(public_key)
                .unwrap_or_else(|| name.to_owned());
        }
    };
    canonical.to_owned()
}

// Use Vorbis names across containers. The two MusicBrainz track fields
// identify a recording and a release track respectively. Keep both.
fn public_key(key: ItemKey) -> Option<String> {
    use ItemKey::*;
    match key {
        Comment | Description | Lyrics | UnsyncLyrics | AcoustIdFingerprint | Popularimeter
        | EncodedBy | EncoderSettings | FileOwner | OriginalFileName => None,
        IntegerBpm => Some("bpm".into()),
        ComposerSortOrder => Some("composersort".into()),
        _ => key
            .map_key(TagType::VorbisComments)
            .map(str::to_ascii_lowercase),
    }
}

pub(crate) const MAX_LYRICS: usize = 256 * 1024;

/// Re-read lyrics only on demand from an authorized, stamp-checked handle.
pub(crate) fn embedded_lyrics(file: Blocking, path: &Path) -> Option<String> {
    Music::read(file, path).lyrics
}

#[derive(Clone, Copy, Serialize)]
struct SourceGapless {
    delay_samples: u32,
    padding_samples: Option<u32>,
}

fn itunes_gapless(source: &Value) -> Option<SourceGapless> {
    let tags = source["tags"].as_object()?;
    let (_, value) = tags
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("iTunSMPB"))?;
    let text = value
        .as_str()
        .filter(|text| text.len() <= MAX_VALUE && !text.contains('\0'))?;
    let mut fields = text.split_ascii_whitespace();
    let [reserved, delay, padding, samples] = [
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    ];
    if reserved != "00000000"
        || [delay.len(), padding.len(), samples.len()] != [8, 8, 16]
        || [delay, padding, samples]
            .iter()
            .any(|field| !field.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || u64::from_str_radix(samples, 16).ok()? == 0
    {
        return None;
    }
    Some(SourceGapless {
        delay_samples: u32::from_str_radix(delay, 16).ok()?,
        padding_samples: Some(u32::from_str_radix(padding, 16).ok()?),
    })
}

// Inspect just the first MPEG frame after any leading ID3v2 tag.
fn mp3_gapless(mut reader: impl Read + Seek) -> Option<SourceGapless> {
    let mut id3 = [0; 10];
    reader.read_exact(&mut id3).ok()?;
    let frame_start = if id3.starts_with(b"ID3") {
        if !(2..=4).contains(&id3[3]) || id3[6..].iter().any(|byte| byte & 0x80 != 0) {
            return None;
        }
        let size = id3[6..]
            .iter()
            .fold(0_u64, |size, byte| (size << 7) | u64::from(*byte));
        let footer = if id3[3] == 4 && id3[5] & 0x10 != 0 {
            10
        } else {
            0
        };
        10 + size + footer
    } else {
        0
    };
    reader.seek(SeekFrom::Start(frame_start)).ok()?;
    let mut header = [0; 4];
    reader.read_exact(&mut header).ok()?;
    if header[0] != 0xff || header[1] & 0xe6 != 0xe2 {
        return None;
    }
    let version = (header[1] >> 3) & 3;
    let rate_divisor = match version {
        3 => 1,
        2 => 2,
        0 => 4,
        _ => return None,
    };
    let bitrate_index = usize::from(header[2] >> 4);
    let (bitrates, frame_scale) = if version == 3 {
        (
            [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
            ],
            144_000,
        )
    } else {
        (
            [
                0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
            ],
            72_000,
        )
    };
    let rate = [44_100, 48_000, 32_000].get(usize::from((header[2] >> 2) & 3))? / rate_divisor;
    let frame_len =
        frame_scale * bitrates[bitrate_index] / rate + usize::from((header[2] >> 1) & 1);
    // The largest supported Layer III frame has 1441 bytes including its header.
    let mut frame = [0; 1441 - 4];
    let frame = frame.get_mut(..frame_len.checked_sub(4)?)?;
    reader.read_exact(frame).ok()?;
    lame_gapless(frame, version == 3, header[3] >> 6 == 3)
}

fn lame_gapless(frame: &[u8], mpeg1: bool, mono: bool) -> Option<SourceGapless> {
    let side_info_len = match (mpeg1, mono) {
        (true, false) => 32,
        (true, true) | (false, false) => 17,
        (false, true) => 9,
    };
    // The Xing/Info offset is the same even on CRC-protected frames.
    let tag = frame.get(side_info_len..)?;
    if !matches!(tag.get(..4)?, b"Xing" | b"Info") {
        return None;
    }
    let flags = u32::from_be_bytes(tag.get(4..8)?.try_into().ok()?);
    if flags & !0xf != 0 {
        return None;
    }
    let mut encoder_offset = 8;
    for (flag, size) in [(1, 4), (2, 4), (4, 100), (8, 4)] {
        if flags & flag != 0 {
            encoder_offset += size;
        }
    }
    let encoder = tag.get(encoder_offset..encoder_offset + 36)?;
    if !matches!(&encoder[..4], b"LAME" | b"Lavf" | b"Lavc") {
        return None;
    }
    let delay = u32::from(encoder[21]) << 4 | u32::from(encoder[22] >> 4);
    let padding = (u32::from(encoder[22] & 0x0f) << 8) | u32::from(encoder[23]);
    if flags & 1 != 0 {
        let frames = u32::from_be_bytes(tag[8..12].try_into().ok()?);
        let samples_per_frame = if mpeg1 { 1152 } else { 576 };
        if frames.saturating_mul(samples_per_frame) <= delay + padding {
            return None;
        }
    }
    Some(SourceGapless {
        delay_samples: delay,
        padding_samples: Some(padding),
    })
}

pub(super) async fn inspect(file: &volume::File, probe: &mut Value) {
    let mp3 = probe["format"]["format_name"] == "mp3";
    let reader = file.blocking().await.ok();
    let path = file.target().to_path_buf();
    let (music, mp3_gapless) = tokio::task::spawn_blocking(move || {
        let mut file = reader?;
        let gapless = if mp3 {
            let gapless = mp3_gapless(&mut file);
            file.rewind().ok()?;
            gapless
        } else {
            None
        };
        Some((Music::read(file, &path), gapless))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    complete(music, mp3_gapless, probe);
}

fn complete(mut music: Music, mp3_gapless: Option<SourceGapless>, probe: &mut Value) {
    let mp4 = probe["format"]["format_name"]
        .as_str()
        .unwrap_or_default()
        .split(',')
        .any(|name| matches!(name, "mov" | "mp4" | "m4a"));
    let audio_count = probe["streams"].as_array().map_or(0, |streams| {
        streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .count()
    });
    let format_gapless = if mp4 && audio_count == 1 {
        itunes_gapless(&probe["format"])
    } else {
        None
    };
    if let Some(fmt) = probe.get_mut("format") {
        music.supplement(fmt);
    }
    if let Some(streams) = probe["streams"].as_array_mut() {
        for stream in streams {
            if stream["codec_type"] == "audio" {
                let gapless = match stream["codec_name"].as_str() {
                    Some("mp3") if audio_count == 1 => mp3_gapless,
                    Some("aac") if mp4 => itunes_gapless(stream).or(format_gapless).or_else(|| {
                        // FFprobe emits zero when it has no initial padding information.
                        let samples = stream["initial_padding"].as_u64()?;
                        let delay_samples = u32::try_from(samples).ok().filter(|n| *n > 0)?;
                        Some(SourceGapless {
                            delay_samples,
                            padding_samples: None,
                        })
                    }),
                    _ => None,
                };
                if let Some(gapless) = gapless {
                    stream["gapless"] = serde_json::json!(gapless);
                }
                if let Some(fields) = stream.as_object_mut() {
                    fields.remove("initial_padding");
                }
                music.supplement(stream);
            } else if let Some(tags) = stream.get_mut("tags").and_then(Value::as_object_mut) {
                tags.retain(|name, _| matches!(name.as_str(), "title" | "language"));
            }
        }
    }
    probe["music"] = serde_json::json!(music);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_credits_and_distinct_release_track_survive_fallback() {
        let mut music = Music::default();
        for artist in ["Singer", "Accompanist", "Singer"] {
            music.push("artist", artist);
        }
        let mut fmt = json!({"tags":{
            "ARTIST":"Singer;Accompanist;Singer",
            "MusicBrainz Track Id":"recording",
            "MusicBrainz Release Track Id":"release track",
            "ACCOUNT_ID":"private", "COMMENT":"private", "Acoustid_fingerprint":"private"
        }});
        music.supplement(&mut fmt);
        assert_eq!(music.tags["artist"], ["Singer", "Accompanist", "Singer"]);
        assert_eq!(music.tags["musicbrainz_trackid"], ["recording"]);
        assert_eq!(music.tags["musicbrainz_releasetrackid"], ["release track"]);
        assert_eq!(music.tags.len(), 3);
        assert_eq!(fmt["tags"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn freeform_music_fields_share_keys_without_exposing_private_tags() {
        let mut music = Music::default();
        music.push("originaldate", "2019-04-17");
        let mut fmt = json!({"tags": {
            "Original Date":"2019", "Original Year":"2019", "Artist Credit":"A feat. B",
            "MusicBrainz Album Status":"official", "Album Artist Credit":"A",
            "sort_composer":"Composer, C", "Movement Number":"2", "grouping":"Act 1",
            "account_id":"private", "purchase_date":"private", "comment":"private"
        }});
        music.supplement(&mut fmt);
        assert_eq!(music.tags["originaldate"], ["2019-04-17"]);
        assert_eq!(music.tags["originalyear"], ["2019"]);
        assert_eq!(music.tags["artist_credit"], ["A feat. B"]);
        assert_eq!(music.tags["albumartist_credit"], ["A"]);
        assert_eq!(music.tags["releasestatus"], ["official"]);
        assert_eq!(music.tags["composersort"], ["Composer, C"]);
        assert_eq!(music.tags["movementnumber"], ["2"]);
        assert_eq!(music.tags.len(), 8);
        assert!(fmt["tags"].as_object().unwrap().is_empty());
    }

    #[test]
    fn bounded_values_never_split_text_or_publish_partial_identifiers() {
        let mut tags = Music::default();
        tags.push("artist", &"音".repeat(MAX_VALUE));
        tags.push("isrc", "foo\0bar");
        tags.push("album", "東京");
        assert!(tags.truncated);
        assert_eq!(tags.tags.len(), 1);
        assert_eq!(tags.tags["album"], ["東京"]);
        for _ in 0..MAX_VALUES {
            tags.push("genre", "jazz");
        }
        assert_eq!(tags.tags["genre"].len(), MAX_VALUES - 1);
    }

    #[test]
    fn reads_mp3_encoder_delay_and_padding_from_a_bounded_first_frame() {
        // MPEG-1 Layer III mono, 44.1 kHz, 128 kb/s, with an ID3v2 footer.
        let mut bytes = b"ID3\x04\x00\x10\x00\x00\x00\x0a".to_vec();
        bytes.extend([0; 20]);
        let mut frame = [0; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0xc0]);
        frame[21..25].copy_from_slice(b"Info");
        frame[25..29].copy_from_slice(&1_u32.to_be_bytes());
        frame[29..33].copy_from_slice(&40_u32.to_be_bytes());
        frame[33..37].copy_from_slice(b"LAME");
        frame[54..57].copy_from_slice(&[0x24, 0x05, 0x7c]);
        bytes.extend(frame);
        let gapless = mp3_gapless(io::Cursor::new(&bytes)).unwrap();
        assert_eq!(
            serde_json::to_value(gapless).unwrap(),
            json!({
                "delay_samples":576, "padding_samples":1404
            })
        );

        assert!(mp3_gapless(io::Cursor::new(&bytes[..bytes.len() - 1])).is_none());
        bytes[30 + 33..30 + 37].copy_from_slice(b"junk");
        assert!(mp3_gapless(io::Cursor::new(&bytes)).is_none());
    }

    #[tokio::test]
    async fn aac_gapless_uses_valid_tags_and_positive_demuxer_priming() {
        let mut probe = json!({
            "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2", "tags":{
                "ITUNSMPB":" 00000000 00000840 000001fc 000000000000ad7c 00000000"
            }},
            "streams":[{"codec_type":"audio", "codec_name":"aac", "initial_padding":2112, "tags":{
                "R128_TRACK_GAIN":"-1536"
            }}]
        });
        complete(Music::default(), None, &mut probe);
        assert_eq!(
            probe["streams"][0]["gapless"],
            json!({
                "delay_samples":2112, "padding_samples":508
            })
        );
        assert_eq!(probe["streams"][0]["tags"]["R128_TRACK_GAIN"], "-1536");
        assert_eq!(probe["music"]["tags"]["r128_track_gain"], json!(["-1536"]));
        assert!(probe["format"]["tags"].get("ITUNSMPB").is_none());
        assert!(probe["music"]["tags"].get("itunsmpb").is_none());

        let mut probe = json!({
            "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2"},
            "streams":[
                {"codec_type":"audio", "codec_name":"aac", "initial_padding":1024,
                    "tags":{"iTunSMPB":"00000000 +0000840 000001fc 000000000000ad7c"}},
                {"codec_type":"audio", "codec_name":"aac", "initial_padding":0}
            ]
        });
        complete(Music::default(), None, &mut probe);
        assert_eq!(
            probe["streams"][0]["gapless"],
            json!({
                "delay_samples":1024, "padding_samples":null
            })
        );
        assert!(probe["streams"][1].get("gapless").is_none());
    }
}
