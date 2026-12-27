//! Prefer a scanned LRC sidecar. Read embedded lyrics only when requested.
//! A song with neither can get lyrics from online. A source that is gone,
//! changed or not text gives way to the next one; storage that does not answer
//! does not.
mod dictionary;
mod online;
mod romaji;
pub(crate) use romaji::spelled as kana_spelled;
mod sheet;
mod sources;
mod timed;
pub(in crate::http) mod translation;

use super::*;
use crate::{
    keys::{Key, Scope},
    library::{
        probe::{MAX_LYRICS as MAX_BYTES, embedded_lyrics},
        volume::{self, Purpose, Volume},
    },
};
pub(in crate::http) use online::{SETTING, WORDS_FIRST, service_names, words_first};
pub(super) use sheet::{Sheet, choose, read as sheet};
pub(in crate::http) use sources::NAMES as SERVICES;

use axum::response::IntoResponse;
use tokio::io::AsyncReadExt;

const MAX_LINES: usize = 4096;

// Restrict the sidecar lookup to the audio file's root and exact stem.
// A path range bounds the candidates before checking the case-folded extension.
macro_rules! matched {
    () => {
        r" FROM entity_files link
           JOIN library_files audio ON audio.id=link.file_id AND audio.library_id=i.library_id
           CROSS JOIN LATERAL (SELECT regexp_replace(audio.path,'\.[^./]+$','') AS stem) audio_name
           LEFT JOIN library_files f ON f.library_path_id=audio.library_path_id
             AND f.status='ok' AND f.class='sidecar'
             AND f.path >= audio_name.stem||'.' AND f.path < audio_name.stem||'/'
             AND left(f.path,-4)=audio_name.stem AND lower(right(f.path,4))='.lrc'
             AND f.size_bytes BETWEEN 1 AND $2
           WHERE link.entity_id=i.id AND audio.class='primary' AND audio.status='ok'
             AND (f.id IS NOT NULL OR EXISTS (
                 SELECT FROM library_files_details detail WHERE detail.file_id=audio.id
                   AND detail.key='probe_music_has_lyrics' AND detail.ordinal=0 AND detail.value='true'
             )) "
    };
}

macro_rules! stored {
    () => {
        " FROM entities_details detail WHERE detail.entity_id=i.id AND detail.key='lyrics'
          AND octet_length(detail.value) BETWEEN 1 AND $2 AND btrim(detail.value)<>'' "
    };
}

pub(super) async fn available(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(concat!(
        "SELECT i.id FROM entities i JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
         WHERE i.id=ANY($1) AND i.available AND i.kind='track' AND (EXISTS (SELECT ",
        matched!(),
        ") OR EXISTS (SELECT ",
        stored!(),
        // A song that can still be looked up counts, so that its lyrics can be opened.
        ") OR EXISTS (SELECT FROM song_lyrics o WHERE o.entity_id=i.id AND o.timing<>'missing')
           OR (EXISTS (SELECT FROM libraries_config c WHERE c.library_id=i.library_id
                AND c.library_path_id IS NULL AND c.key='metadata_lookups' AND c.value='true')
              AND (SELECT count(*) FROM song_lyrics o WHERE o.entity_id=i.id
                AND o.timing='missing' AND o.due_at>now())<cardinality($3::text[])))",
    ))
    .bind(ids)
    .bind(MAX_BYTES as i64)
    .bind(online::names(&online::services(pool).await?))
    .fetch_all(pool)
    .await
}

#[derive(Serialize, JsonSchema, Debug, Default, PartialEq)]
pub(super) struct LyricLine {
    /// Milliseconds from the beginning of the track. Null for plain text.
    pub(super) at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) end_ms: Option<i64>,
    pub(super) text: String,
    /// Words, or parts of them, when each has a time. Together they are the
    /// text of the line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) words: Vec<LyricWord>,
    /// Which one sings this line, from 1. Absent when only one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) singer: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) background: Option<Background>,
    /// The line in Latin letters, when it was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) romanized: Option<Romanized>,
    /// The line in the language that was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) translation: Option<String>,
    /// Translations that came with the lyrics, each after its language.
    #[serde(skip)]
    pub(super) given: Vec<(String, String)>,
}

/// A line in Latin letters.
#[derive(Serialize, JsonSchema, Debug, PartialEq)]
#[schemars(rename = "LyricRomanized")]
pub(super) struct Romanized {
    pub(super) text: String,
    /// One for each word of the line, with the same time. The text can be empty
    /// when the word before it has the reading of both.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) words: Vec<LyricWord>,
}

#[derive(Serialize, JsonSchema, Debug, PartialEq)]
pub(super) struct LyricWord {
    pub(super) at_ms: i64,
    /// Absent when it lasts to the next word.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) end_ms: Option<i64>,
    /// With the space behind it, if there is one.
    pub(super) text: String,
}

/// Voices behind a line.
#[derive(Serialize, JsonSchema, Debug, PartialEq)]
#[schemars(rename = "LyricBackground")]
pub(super) struct Background {
    pub(super) text: String,
    pub(super) words: Vec<LyricWord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) romanized: Option<Romanized>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) translation: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Source {
    #[sqlx(flatten)]
    file: files::LocalFile,
    embedded: bool,
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<axum::response::Response, ApiError> {
    // The header tells where the lines came from.
    let (source, lines) = lines(&pool, session.user, id).await?;
    Ok(([("lyrics-source", source)], Json(lines)).into_response())
}

/// The lines of a song that this account may open, and where they came from.
/// Thanks that a service asks for are the last line, because who reads this has
/// no other place for them.
pub(super) async fn lines(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
) -> Result<(&'static str, Vec<LyricLine>), ApiError> {
    let mut sheet = sheet::find(pool, account, id, false).await?;
    sheet::forget_romanized(&mut sheet.lines);
    Ok(match sheet.timing {
        sources::Timing::Instrumental => (
            sheet.origin,
            vec![LyricLine {
                text: "Instrumental".into(),
                ..LyricLine::default()
            }],
        ),
        _ => (sheet.origin, sheet::with_thanks(sheet.lines, &sheet.credit)),
    })
}

/// The lyrics that belong to the song itself, and where they are.
async fn own(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
) -> Result<Option<(&'static str, Vec<LyricLine>)>, ApiError> {
    let sources = sqlx::query_as::<_, Source>(concat!(
        "SELECT source.* FROM entities i
         JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
         JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$3
         JOIN LATERAL (
             (SELECT audio.library_path_id,f.path,f.content_stamp AS stamp,
                     NULL::text AS container,false AS embedded,
                     link.part_number AS part,audio.id AS audio_id",
        matched!(),
        " AND f.id IS NOT NULL ORDER BY part,f.path,audio_id LIMIT 8)
             UNION ALL
             (SELECT audio.library_path_id,audio.path,audio.content_stamp,
                     NULL::text,true,link.part_number,audio.id
              FROM entity_files link
              JOIN library_files audio ON audio.id=link.file_id AND audio.library_id=i.library_id
              WHERE link.entity_id=i.id AND audio.class='primary' AND audio.status='ok'
                AND EXISTS (SELECT FROM library_files_details detail WHERE detail.file_id=audio.id
                    AND detail.key='probe_music_has_lyrics' AND detail.ordinal=0 AND detail.value='true')
              ORDER BY link.part_number,audio.path,audio.id LIMIT 8)
             ORDER BY embedded,part,path,audio_id
         ) source ON true WHERE i.id=$1 AND i.available AND i.kind='track'",
    ))
    .bind(id)
    .bind(MAX_BYTES as i64)
    .bind(account)
    .fetch_all(pool)
    .await?;
    for source in sources {
        if let Some(found) = from_file(pool, &source).await? {
            return Ok(Some(found));
        }
    }
    let invalid = || ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_lyrics");
    let raw: Option<String> = sqlx::query_scalar(concat!(
        "SELECT lyric.value FROM entities i
         JOIN libraries lib ON lib.id=i.library_id AND lib.removed_at IS NULL
         JOIN library_access a ON a.library_id=i.library_id AND a.account_id=$3
         JOIN LATERAL (SELECT detail.value",
        stored!(),
        " ORDER BY detail.ordinal LIMIT 1) lyric ON true
         WHERE i.id=$1 AND i.available AND i.kind='track'",
    ))
    .bind(id)
    .bind(MAX_BYTES as i64)
    .bind(account)
    .fetch_optional(pool)
    .await?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = Key::lookup(Scope::Entity, "lyrics")
        .and_then(|key| key.parse(&raw))
        .map_err(|_| invalid())?;
    return value
        .public_text()
        .and_then(parse)
        .map(|lines| Some(("catalog", lines)))
        .ok_or_else(invalid);
}

/// Whether the song has lyrics of its own, by what the last scan saw.
async fn has_own(pool: &PgPool, id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT",
        matched!(),
        ") OR EXISTS (SELECT",
        stored!(),
        ") FROM entities i WHERE i.id=$1",
    ))
    .bind(id)
    .bind(MAX_BYTES as i64)
    .fetch_one(pool)
    .await
}

/// The lines of one file, or `None` when it has none to give: it is gone,
/// changed or not text. An error when the storage does not answer.
async fn from_file(
    pool: &PgPool,
    source: &Source,
) -> Result<Option<(&'static str, Vec<LyricLine>)>, ApiError> {
    let reader = match files::open(pool, &source.file).await {
        Ok(reader) => reader,
        Err(error) if error.status() == StatusCode::CONFLICT => return Ok(None),
        Err(error) => return Err(error),
    };
    let (path, len) = (reader.target().to_owned(), reader.size());
    if source.embedded {
        let file = reader.into_blocking().await;
        let text = tokio::task::spawn_blocking(move || embedded_lyrics(file, &path))
            .await
            .map_err(ApiError::unavailable)?;
        // Nothing found can also mean that the storage stopped answering.
        // An open handle can be kept, so ask the storage itself.
        if text.is_none() {
            Volume::for_path(pool, source.file.library_path_id, Purpose::Playback)
                .await
                .map_err(ApiError::unavailable)?
                .checked(std::path::Path::new(&source.file.path), &source.file.stamp)
                .await
                .map_err(|error| match error {
                    volume::Error::NotFound(_) | volume::Error::Changed => {
                        ApiError::new(StatusCode::CONFLICT, "rescan_required")
                    }
                    error => ApiError::unavailable(error),
                })
                .map(drop)
                .or_else(|error| match error.status() {
                    StatusCode::CONFLICT => Ok(()),
                    _ => Err(error),
                })?;
        }
        return Ok(text
            .as_deref()
            .and_then(parse)
            .map(|lines| ("embedded", lines)));
    }
    let mut data = String::new();
    match reader
        .take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut data)
        .await
    {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
        Err(error) => return Err(ApiError::unavailable(error)),
    }
    if data.len() as u64 != len || data.len() > MAX_BYTES || data.contains('\0') {
        return Ok(None);
    }
    Ok(parse(&data).map(|lines| ("sidecar", lines)))
}

fn timestamp(tag: &str) -> Option<i64> {
    let (minutes, rest) = tag.split_once(':')?;
    let (seconds, fraction) = rest.split_once(['.', ':']).unwrap_or((rest, ""));
    if minutes.len() > 4
        || seconds.len() != 2
        || fraction.len() > 3
        || ![minutes, seconds, fraction]
            .iter()
            .all(|s| s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let seconds = seconds.parse::<i64>().ok()?;
    if seconds >= 60 {
        return None;
    }
    let ms = fraction
        .bytes()
        .zip([100, 10, 1])
        .map(|(b, m)| i64::from(b - b'0') * m)
        .sum::<i64>();
    Some(minutes.parse::<i64>().ok()? * 60_000 + seconds * 1000 + ms)
}

fn parse(data: &str) -> Option<Vec<LyricLine>> {
    let mut lines = Vec::new();
    let mut offset = 0i64;
    let mut remaining = MAX_BYTES;
    let mut timed = false;
    for raw in data.trim_start_matches('\u{feff}').lines() {
        let mut line = raw.trim();
        let mut stamps = Vec::new();
        while let Some((tag, rest)) = line.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if let Some(at) = timestamp(tag) {
                stamps.push(Some(at));
            } else if let Some((key, value)) = tag.split_once(':') {
                if key.eq_ignore_ascii_case("offset") {
                    offset = i64::from(value.trim().parse::<i32>().ok()?);
                }
            } else {
                break;
            }
            line = rest.trim_start();
        }
        if line.is_empty() {
            continue;
        }
        if stamps.is_empty() {
            stamps.push(None);
        } else {
            timed = true;
        }
        for (number, at_ms) in stamps.into_iter().enumerate() {
            if lines.len() == MAX_LINES {
                return None;
            }
            remaining = remaining.checked_sub(line.len())?;
            // The times of words fit the first time of a line only.
            let (text, mut words) =
                timed::marked(line, at_ms).unwrap_or_else(|| (line.to_owned(), Vec::new()));
            if number > 0 {
                words.clear();
            }
            lines.push(LyricLine {
                at_ms,
                text,
                words,
                ..LyricLine::default()
            });
        }
    }
    if timed {
        lines.retain(|line| line.at_ms.is_some());
        for line in &mut lines {
            line.at_ms = line.at_ms.map(|t| (t - offset).max(0));
            for word in &mut line.words {
                word.at_ms = (word.at_ms - offset).max(0);
                word.end_ms = word.end_ms.map(|t| (t - offset).max(0));
            }
        }
        lines.sort_by_key(|line| line.at_ms);
    }
    (!lines.is_empty()).then_some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lrc_handles_repeats_offsets_and_plain_text() {
        let parsed = parse(
            "\u{feff}[ar:Artist]\r\n[00:02.30][00:00.010] Repeat\n[00:01.1]Middle\n[offset:+20]",
        )
        .unwrap();
        assert_eq!(
            parsed
                .iter()
                .map(|l| (l.at_ms, l.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (Some(0), "Repeat"),
                (Some(1080), "Middle"),
                (Some(2280), "Repeat")
            ]
        );
        assert_eq!(
            parse("[ti:Name]\nLine one\nLine two").unwrap()[1].at_ms,
            None
        );
        assert_eq!(
            parse("[offset:-20]\n[01:03]歌").unwrap()[0].at_ms,
            Some(63020)
        );
        assert!(parse("[ti:Name]").is_none());
        assert!(parse(&format!("{}{}", "[00:01]".repeat(900), "a".repeat(1000))).is_none());
        assert!(parse(&"Line\n".repeat(MAX_LINES + 1)).is_none());
        assert_eq!(timestamp("01:89.0"), None);
        let timed =
            parse("[offset:+200]\n[00:01.00][00:09.00]<00:01.00>Two <00:01.50>words").unwrap();
        assert_eq!(
            (timed[0].text.as_str(), timed[0].words.len()),
            ("Two words", 2)
        );
        assert_eq!((timed[0].at_ms, timed[0].words[1].at_ms), (Some(800), 1300));
        assert!(timed[1].text == "Two words" && timed[1].words.is_empty());
    }
}
