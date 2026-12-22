//! Lyrics for a song that has none of its own. The metadata service asks its
//! provider when a listener opens them. The text is saved on the track, never
//! in the library folders.
use super::*;
use heya_metadata_client::{
    Client,
    api::{LyricsReply, LyricsRequest},
};
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// How long one request waits. The lookup goes on after it.
const PATIENCE: Duration = Duration::from_secs(4);
/// How long a song without a record is left alone.
pub(super) const MISS_SECONDS: i64 = 7 * 24 * 3600;
// The saved result carries the version of the matching rules. A miss or a text
// from older rules is asked again.
const FOUND: &str = "found2";
const MISSING: &str = "missing2:";

static ASKING: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Default::default);

struct Asking(Uuid);
impl Drop for Asking {
    fn drop(&mut self) {
        ASKING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

#[derive(sqlx::FromRow)]
struct Song {
    title: String,
    album: Option<String>,
    artist: Option<String>,
    duration_ms: Option<i64>,
    lookups: bool,
    saved: Option<String>,
    result: Option<String>,
}

fn pending() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "lyrics_pending")
}

fn unavailable() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "lyrics_unavailable")
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs() as i64)
}

fn instrumental() -> Vec<LyricLine> {
    vec![LyricLine {
        at_ms: None,
        text: "Instrumental".into(),
    }]
}

/// The lines of a granted track without local lyrics. No lines means that no
/// record matches the song.
pub(super) async fn read(pool: &PgPool, user: Uuid, id: Uuid) -> Result<Vec<LyricLine>, ApiError> {
    // The file's own tags are what people who submit lyrics have.
    let song: Song = sqlx::query_as(
        "SELECT coalesce(tag.title,t.display_title) AS title,
            coalesce(tag.album,album.display_title) AS album,
            coalesce(tag.artist,artist.display_title) AS artist,
            coalesce(file.duration_ms,t.duration_ms)::bigint AS duration_ms,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=t.library_id
                AND c.library_path_id IS NULL AND c.key='metadata_lookups'
                AND c.value='true') AS lookups,
            saved.value AS saved,result.value AS result
         FROM entities t
         JOIN libraries lib ON lib.id=t.library_id AND lib.removed_at IS NULL
         JOIN library_access a ON a.library_id=t.library_id AND a.account_id=$2
         LEFT JOIN entities album ON album.id=t.parent_id
         LEFT JOIN entities artist ON artist.id=album.parent_id
         LEFT JOIN LATERAL (
            SELECT f.id,f.duration_ms FROM entity_files s
            JOIN library_files f ON f.id=s.file_id
            WHERE s.entity_id=t.id AND f.status='ok'
            ORDER BY s.part_number,f.id LIMIT 1
         ) file ON true
         LEFT JOIN LATERAL (
            SELECT
                max(value) FILTER (WHERE key='probe_music_tag_title') AS title,
                max(value) FILTER (WHERE key='probe_music_tag_album') AS album,
                max(value) FILTER (WHERE key='probe_music_tag_artist') AS artist
            FROM library_files_details WHERE file_id=file.id AND ordinal=0
                AND key IN ('probe_music_tag_title','probe_music_tag_album',
                            'probe_music_tag_artist')
         ) tag ON true
         LEFT JOIN entities_details saved
            ON saved.entity_id=t.id AND saved.key='lyrics_lrclib' AND saved.ordinal=0
         LEFT JOIN entities_details result
            ON result.entity_id=t.id AND result.key='lyrics_lrclib_result' AND result.ordinal=0
         WHERE t.id=$1 AND t.available AND t.kind='track'",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    if song.result.as_deref() == Some(FOUND)
        && let Some(lines) = song.saved.as_deref().and_then(parse)
    {
        return Ok(lines);
    }
    match song.result.as_deref() {
        Some("instrumental2") => return Ok(instrumental()),
        Some(result)
            if result
                .strip_prefix(MISSING)
                .and_then(|at| at.parse::<i64>().ok())
                .is_some_and(|at| now() - at < MISS_SECONDS) =>
        {
            return Ok(Vec::new());
        }
        _ => {}
    }
    if !song.lookups {
        return Err(hidden());
    }
    let (Some(artist), Some(duration)) = (song.artist, song.duration_ms.filter(|ms| *ms > 0))
    else {
        return Err(hidden());
    };
    let request = LyricsRequest {
        artist,
        title: song.title,
        album: song.album,
        duration_ms: duration as u64,
    };
    if !ASKING.lock().unwrap_or_else(|e| e.into_inner()).insert(id) {
        return Err(pending());
    }
    let pool = pool.clone();
    let asking = Asking(id);
    let task = tokio::spawn(async move {
        let _asking = asking;
        fetch(&pool, id, &request).await
    });
    match tokio::time::timeout(PATIENCE, task).await {
        Ok(found) => found.map_err(ApiError::unavailable)?,
        Err(_) => Err(pending()),
    }
}

async fn fetch(
    pool: &PgPool,
    id: Uuid,
    request: &LyricsRequest,
) -> Result<Vec<LyricLine>, ApiError> {
    let token = std::env::var("HEYA_METADATA_TOKEN").map_err(|_| unavailable())?;
    let base =
        std::env::var("HEYA_METADATA_URL").unwrap_or_else(|_| "http://127.0.0.1:3071".into());
    let client = Client::new(&base, &token).map_err(|_| unavailable())?;
    let reply = client.lyrics(request).await.map_err(|error| {
        tracing::warn!(%error, "lyrics lookup failed");
        unavailable()
    })?;
    let (lines, text, result) = match reply {
        LyricsReply::Found {
            synced,
            plain,
            instrumental: wordless,
            ..
        } => {
            let usable = [synced, plain]
                .into_iter()
                .flatten()
                .filter(|text| text.len() <= MAX_BYTES && !text.contains('\0'))
                .find_map(|text| parse(&text).map(|lines| (lines, text)));
            match usable {
                Some((lines, text)) => (lines, Some(text), FOUND.to_owned()),
                None if wordless => (instrumental(), None, "instrumental2".to_owned()),
                None => (Vec::new(), None, format!("{MISSING}{}", now())),
            }
        }
        LyricsReply::Missing => (Vec::new(), None, format!("{MISSING}{}", now())),
        LyricsReply::Busy { .. } => return Err(pending()),
        LyricsReply::Disabled | LyricsReply::Unavailable => return Err(unavailable()),
    };
    sqlx::query(
        "INSERT INTO entities_details(entity_id,key,ordinal,value)
         SELECT e.id,v.key,0,v.value FROM entities e
         CROSS JOIN (VALUES ('lyrics_lrclib',$2),('lyrics_lrclib_result',$3)) v(key,value)
         WHERE e.id=$1 AND v.value IS NOT NULL
         ON CONFLICT (entity_id,key,ordinal) DO UPDATE SET value=excluded.value",
    )
    .bind(id)
    .bind(text)
    .bind(result)
    .execute(pool)
    .await?;
    Ok(lines)
}
