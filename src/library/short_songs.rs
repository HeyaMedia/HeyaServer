//! Songs whose file is much shorter than the matched record.
//!
//! Nothing here changes a media file. The length of the record is kept with the
//! song as `record_length_ms`. For the songs on the list, the end of the file is
//! read once per content stamp: `ending` on the file holds what was found, and
//! `short_hidden` the stamp of a file that an administrator hid.

use std::collections::HashSet;

use sqlx::PgPool;
use uuid::Uuid;

use crate::metadata::PROVIDER_ORDINAL;

pub const HIDDEN: &str = "short_hidden";
pub const ENDING: &str = "ending";
/// When the end of a reachable file could not be read, and of which version.
pub const FAILED: &str = "ending_failed";
/// Songs whose file was out of reach, in the background checks.
pub const UNREACHED: &str = "short_ending";

// A file is listed when it is at least this much shorter than its record.
const SHORTER_PERCENT: i64 = 15;
const SHORTER_MS: i64 = 20_000;

/// One file of a song that is on the list.
#[derive(sqlx::FromRow)]
pub struct Candidate {
    pub id: Uuid,
    pub title: String,
    local_title: String,
    record_title: Option<String>,
    original_title: Option<String>,
    record_version: Option<String>,
    pub artist: String,
    pub album: String,
    pub album_id: Uuid,
    pub file_id: Uuid,
    pub library_path_id: Uuid,
    pub path: String,
    pub duration_ms: i64,
    pub record_length_ms: i64,
    pub stamp: String,
    ending: Option<String>,
    pub hidden: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// The sound is still loud when the file stops.
    EndsEarly,
    /// The sound fades or is silent at the end.
    Shorter,
}

impl Candidate {
    /// None while the end of this file version has not been read.
    pub fn group(&self) -> Option<Group> {
        match self.ending()? {
            "abrupt" => Some(Group::EndsEarly),
            "quiet" => Some(Group::Shorter),
            _ => None,
        }
    }

    pub fn ending(&self) -> Option<&str> {
        let (ending, stamp) = self.ending.as_deref()?.split_once(':')?;
        (stamp == self.stamp).then_some(ending)
    }

    /// Another title or version explains another length.
    fn same_version(&self) -> bool {
        let local = comparable(&self.local_title);
        let named = [&self.record_title, &self.original_title]
            .into_iter()
            .flatten()
            .any(|name| comparable(name) == local);
        let words = |text: &str| {
            text.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .map(str::to_owned)
                .collect::<HashSet<_>>()
        };
        let version = words(self.record_version.as_deref().unwrap_or_default());
        let own = words(&format!("{} {}", self.local_title, self.album));
        named
            && [
                "acoustic",
                "demo",
                "extended",
                "instrumental",
                "karaoke",
                "live",
                "remix",
            ]
            .into_iter()
            .all(|word| !version.contains(word) || own.contains(word))
    }
}

/// A title without its guest names, the words for the original version, and
/// differences of case and punctuation.
fn comparable(title: &str) -> String {
    let mut text = title.to_lowercase().replace('&', " and ");
    let mut from = 0;
    while let Some(at) = text[from..].find(['(', '[']).map(|at| at + from) {
        let close = if text[at..].starts_with('(') {
            ')'
        } else {
            ']'
        };
        let Some(end) = text[at..].find(close).map(|end| end + at) else {
            break;
        };
        let inner = text[at + 1..end].trim();
        if ["feat", "ft."].iter().any(|word| inner.starts_with(word))
            || matches!(inner, "original" | "original mix" | "original version")
        {
            text.replace_range(at..=end, "");
            from = at;
        } else {
            from = at + 1;
        }
    }
    let text = text.trim();
    let text = text.strip_prefix("the ").unwrap_or(text);
    let key: String = text.chars().filter(|c| c.is_alphanumeric()).collect();
    // A title of symbols only is compared as it is.
    if key.is_empty() { text.to_owned() } else { key }
}

/// Every listed file of one library, or of all libraries.
pub async fn candidates(
    pool: &PgPool,
    library: Option<Uuid>,
    songs: Option<&[Uuid]>,
) -> sqlx::Result<Vec<Candidate>> {
    let narrow = songs.map_or("", |_| " AND r.entity_id=ANY($7)");
    let mut query = sqlx::query_as::<_, Candidate>(sqlx::AssertSqlSafe(format!(
        "SELECT e.id,coalesce(e.display_title,e.title) AS title,e.title AS local_title,
                e.display_title AS record_title,o.value AS original_title,v.value AS record_version,
                coalesce(g.display_title,g.title) AS artist,
                coalesce(a.display_title,a.title) AS album,a.id AS album_id,
                f.id AS file_id,f.library_path_id,f.path,f.duration_ms,r.value::bigint AS record_length_ms,
                f.content_stamp AS stamp,c.value AS ending,
                h.value IS NOT DISTINCT FROM f.content_stamp AS hidden
         FROM entity_fields r
         JOIN entities e ON e.id=r.entity_id AND e.kind='track' AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             AND m.provider_entity_key IS NOT NULL
         JOIN entities a ON a.id=e.parent_id
         JOIN entities g ON g.id=a.parent_id
         JOIN entity_files x ON x.entity_id=e.id
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
             AND NOT f.rescan_needed
         LEFT JOIN entity_fields v ON v.field_type='detail' AND v.entity_id=e.id AND v.key='record_version' AND v.ordinal=$2
         LEFT JOIN entity_fields o ON o.field_type='detail' AND o.entity_id=e.id AND o.key='original_title' AND o.ordinal=$2
         LEFT JOIN file_details c ON c.file_id=f.id AND c.key=$5 AND c.ordinal=0
         LEFT JOIN file_details h ON h.file_id=f.id AND h.key=$6 AND h.ordinal=0
         WHERE r.field_type='detail' AND r.key='record_length_ms' AND r.ordinal=$2 AND ($1::uuid IS NULL OR e.library_id=$1)
           AND r.value::bigint-f.duration_ms>=$3
           AND (r.value::bigint-f.duration_ms)*100>=r.value::bigint*$4{narrow}
         ORDER BY artist,album,a.id,e.id,f.id"
    )))
    .bind(library)
    .bind(PROVIDER_ORDINAL)
    .bind(SHORTER_MS)
    .bind(SHORTER_PERCENT)
    .bind(ENDING)
    .bind(HIDDEN);
    if let Some(songs) = songs {
        query = query.bind(songs);
    }
    let rows: Vec<Candidate> = query.fetch_all(pool).await?;
    Ok(rows.into_iter().filter(Candidate::same_version).collect())
}
