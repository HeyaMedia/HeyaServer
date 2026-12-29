//! Recover exact music store links that are present only on the audio files.
use heya_metadata_client::api::Claims;
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

// Seed only missing rows. The scanner passes the IDs from a single batch.
// A backfill may instead specify a library and the remaining work budget.
pub async fn queue(
    conn: &mut PgConnection,
    tracks: Option<&[Uuid]>,
    library: Option<&str>,
    limit: i64,
) -> sqlx::Result<u64> {
    if limit <= 0 || tracks.is_some_and(<[Uuid]>::is_empty) {
        return Ok(0);
    }
    let rows = sqlx::query(
        "WITH missing AS MATERIALIZED (
            SELECT DISTINCT candidate.id FROM entities a
            JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL AND l.kind='music'
            JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
                AND c.key='metadata_lookups' AND c.value='true'
            JOIN entities t ON t.parent_id=a.id AND t.library_id=l.id AND t.available AND t.kind='track'
            JOIN entity_files ef ON ef.entity_id=t.id
            JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
                AND NOT f.rescan_needed AND NOT f.inspection_pending AND f.last_error IS NULL
            JOIN library_files_details d ON d.file_id=f.id
                AND d.key IN ('probe_music_tag_itunes_album_id','probe_music_tag_itunes_track_id',
                              'probe_music_tag_deezer_track_id') AND d.value ~ '^[1-9][0-9]{0,17}$'
            CROSS JOIN LATERAL (SELECT CASE WHEN d.key='probe_music_tag_itunes_album_id'
                THEN a.id ELSE t.id END AS id) candidate
            WHERE a.available AND a.kind='album' AND ($1::uuid[] IS NULL OR t.id=ANY($1))
              AND ($2::text IS NULL OR l.name=$2)
              AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=candidate.id)
            ORDER BY candidate.id LIMIT $3
         ) INSERT INTO entity_metadata(entity_id,language,next_retry_at)
           SELECT id,'en-US',now() FROM missing ORDER BY id ON CONFLICT DO NOTHING",
    )
    .bind(tracks)
    .bind(library)
    .bind(limit)
    .execute(conn)
    .await?;
    Ok(rows.rows_affected())
}

/// Resolve the same evidence on submission and on receipt. Conflicting tags
/// from different encodes, or a compilation's guest credit, cannot win by order.
pub async fn claims(conn: &mut PgConnection, id: Uuid, kind: &str) -> sqlx::Result<Claims> {
    // A number that a tool wrote into the MusicBrainz fields is no claim. It
    // goes with the lookup as a clue, and the record must prove itself.
    let (keys, owner) = match kind {
        "track" => (
            vec![
                "probe_music_tag_deezer_track_id",
                "probe_music_tag_itunes_track_id",
            ],
            0,
        ),
        "album" => (vec!["probe_music_tag_itunes_album_id"], 1),
        "artist" => (
            vec![
                "probe_music_tag_deezer_artist_id",
                "probe_music_tag_itunes_artist_id",
            ],
            2,
        ),
        _ => return Ok(Claims::new()),
    };
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT d.key,min(d.value),max(d.value) FROM entities t
         JOIN entities a ON a.id=t.parent_id AND a.kind='album' AND a.available
         JOIN entities artist ON artist.id=a.parent_id AND artist.available
         JOIN entity_files ef ON ef.entity_id=t.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             AND NOT f.rescan_needed AND NOT f.inspection_pending AND f.last_error IS NULL
         JOIN library_files_details d ON d.file_id=f.id AND d.key=ANY($3)
         WHERE t.kind='track' AND t.available AND t.library_id=a.library_id AND artist.library_id=a.library_id
           AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=$1 AND m.provider_entity_key IS NOT NULL)
           AND (($2=0 AND t.id=$1) OR ($2=1 AND a.id=$1) OR ($2=2 AND artist.id=$1))
           AND ($2<>2 OR EXISTS (SELECT FROM library_files_details credit
                WHERE credit.file_id=f.id AND credit.key='probe_music_tag_artist'
                  AND lower(btrim(credit.value))=lower(btrim(artist.title))))
         GROUP BY d.key ORDER BY d.key",
    )
    .bind(id)
    .bind(owner)
    .bind(keys)
    .fetch_all(conn)
    .await?;
    Ok(agreed(rows))
}

/// The same for many songs, with one statement.
pub async fn song_claims(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Claims>> {
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT t.id,d.key,min(d.value),max(d.value) FROM entities t
         JOIN entities a ON a.id=t.parent_id AND a.kind='album' AND a.available
         JOIN entities artist ON artist.id=a.parent_id AND artist.available
         JOIN entity_files ef ON ef.entity_id=t.id
         JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status='ok'
             AND NOT f.rescan_needed AND NOT f.inspection_pending AND f.last_error IS NULL
         JOIN library_files_details d ON d.file_id=f.id AND d.key IN
             ('probe_music_tag_deezer_track_id','probe_music_tag_itunes_track_id')
         WHERE t.id=ANY($1) AND t.kind='track' AND t.available
           AND t.library_id=a.library_id AND artist.library_id=a.library_id
           AND NOT EXISTS (SELECT FROM entity_metadata m
               WHERE m.entity_id=t.id AND m.provider_entity_key IS NOT NULL)
         GROUP BY t.id,d.key ORDER BY t.id,d.key",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut songs: HashMap<Uuid, Vec<(String, String, String)>> = HashMap::new();
    for (id, key, lo, hi) in rows {
        songs.entry(id).or_default().push((key, lo, hi));
    }
    Ok(songs
        .into_iter()
        .map(|(id, rows)| (id, agreed(rows)))
        .collect())
}

/// The one store ID that the files agree on.
fn agreed(rows: Vec<(String, String, String)>) -> Claims {
    if rows.iter().any(|(_, lo, hi)| lo != hi) {
        return Claims::new();
    }
    // Ask one source for its own ID. File tags do not establish a crosswalk.
    let mut ids = Claims::new();
    for (key, value, _) in rows {
        if value.len() <= 18
            && value
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == value)
        {
            let scheme = if key.contains("deezer") {
                "deezer"
            } else {
                "apple"
            };
            ids.insert(scheme.to_owned(), value);
            break;
        }
    }
    ids
}

/// A title without the notes in brackets.
pub fn base(name: &str) -> String {
    let bare = plain(name.split(['(', '[']).next().unwrap_or_default());
    if bare.is_empty() { plain(name) } else { bare }
}

/// A title to compare without "(feat. …)" and "(Original Mix)".
pub fn unguested(title: &str) -> String {
    let bare = super::evidence::bare_song(title);
    plain(bare.as_ref().map_or(title, |(title, _)| title))
}

// "Original mix" names the song itself. Other mixes are other recordings.
pub fn plain(value: &str) -> String {
    let mut text = fold(value);
    for same in ["(original mix)", "[original mix]", " - original mix"] {
        text = text.replace(same, "");
    }
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

// Guest names come and go between a file tag and a store title, and so do
// accents.
pub fn fold(value: &str) -> String {
    let mut text: String = value
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect();
    text = text.replace(['‐', '‑'], "-");
    for open in ["(feat", "[feat", "(ft.", "[ft."] {
        while let Some(at) = text.find(open) {
            let close = if open.starts_with('(') { ')' } else { ']' };
            let Some(end) = text[at..].find(close) else {
                break;
            };
            text.replace_range(at..=at + end, "");
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
