//! Recover exact music store links that are present only on the audio files.
use heya_metadata_client::api::{Claims, Detail, Discovery, Record};
use sqlx::PgConnection;
use uuid::Uuid;

// Seed only missing rows. The scanner passes the IDs from a single batch.
// A backfill may instead specify a library and the remaining work budget.
pub(crate) async fn queue(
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
pub(super) async fn claims(conn: &mut PgConnection, id: Uuid, kind: &str) -> sqlx::Result<Claims> {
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
    if rows.iter().any(|(_, lo, hi)| lo != hi) {
        return Ok(Claims::new());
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
    Ok(ids)
}

pub(super) async fn agrees(
    pool: &sqlx::PgPool,
    id: Uuid,
    wanted: &Discovery,
    record: &Record,
) -> sqlx::Result<bool> {
    if !matches!(wanted.kind.as_str(), "artist" | "recording" | "release")
        || wanted.ids.len() != 1
        || !wanted.ids.contains_key("apple") && !wanted.ids.contains_key("deezer")
    {
        return Ok(true);
    }
    if !wanted.ids.iter().all(|(k, v)| record.ids.get(k) == Some(v)) {
        return Ok(false);
    }
    let fold = |s: &str| s.trim().to_lowercase().replace(['‐', '‑'], "-");
    let title_matches = wanted.query.as_deref().is_some_and(|title| {
        let local = fold(title);
        !local.is_empty()
            && std::iter::once(&record.title)
                .chain(record.original_title.iter())
                .chain(&record.aliases)
                .any(|candidate| {
                    let other = fold(candidate);
                    local == other
                        || (wanted.kind == "release"
                            && wanted.ids.contains_key("apple")
                            && [" - single", " - ep"]
                                .iter()
                                .any(|suffix| other.strip_suffix(suffix) == Some(local.as_str())))
                })
    });
    let Detail::Recording(track) = &record.detail else {
        return Ok(title_matches);
    };
    if !wanted
        .hints
        .as_ref()
        .and_then(|h| h.duration_ms)
        .zip(track.duration_ms)
        .is_some_and(|(local, remote)| remote > 0 && local.abs_diff(remote) <= 2500)
    {
        return Ok(false);
    }
    // A translated recording title is safe with a verified store ID, the
    // same duration and a shared recording code. Reject conflicting codes.
    if !track.isrcs.is_empty() {
        let codes: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT upper(translate(d.value,'- ','')) FROM entity_files ef
             JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND f.class='primary'
             JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_music_tag_isrc'
             WHERE ef.entity_id=$1 AND NOT f.rescan_needed AND NOT f.inspection_pending",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        if !codes.is_empty() {
            return Ok(matches!(codes.as_slice(), [code] if code.len() == 12
                && track.isrcs.iter().any(|s| s.replace(['-', ' '], "").eq_ignore_ascii_case(code))));
        }
    }
    Ok(title_matches)
}
