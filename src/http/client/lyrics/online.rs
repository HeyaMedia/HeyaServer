//! Lyrics from public services, for a song that a listener opens. They are kept
//! in the database, never in the folders of the library.

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use super::{
    sources::{self, Answer, Found, Song, Source, Timing},
    *,
};

/// How long one request waits. The questions go on after it.
pub(super) const PATIENCE: Duration = Duration::from_secs(5);
/// The same, when the song has lyrics that can show meanwhile.
pub(super) const SHORT_PATIENCE: Duration = Duration::from_secs(2);
/// The server setting: the services to ask, in the order of preference.
pub const SETTING: &str = "lyrics_sources";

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

/// The server setting: lyrics with a time for each word come before the song's
/// own ones that have none. On unless an administrator turns it off.
pub const WORDS_FIRST: &str = "lyrics_words_first";

pub async fn words_first(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='false')",
    )
    .bind(WORDS_FIRST)
    .fetch_one(pool)
    .await
}

/// The services that an administrator allows, the preferred one first.
pub(super) async fn services(pool: &PgPool) -> sqlx::Result<Vec<Source>> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(SETTING)
            .fetch_optional(pool)
            .await?;
    Ok(match value {
        None => Source::ALL.to_vec(),
        Some(value) => value.split(',').filter_map(Source::named).collect(),
    })
}

pub async fn service_names(pool: &PgPool) -> sqlx::Result<Vec<&'static str>> {
    Ok(names(&services(pool).await?))
}

pub(super) fn names(services: &[Source]) -> Vec<&'static str> {
    services.iter().map(|service| service.name()).collect()
}

#[derive(sqlx::FromRow)]
struct Row {
    title: String,
    album: Option<String>,
    artist: Option<String>,
    isrc: Option<String>,
    lrclib_id: Option<String>,
    duration_ms: Option<i64>,
    lookups: bool,
}

/// One text that a service gave.
#[derive(sqlx::FromRow)]
pub(super) struct Kept {
    pub(super) source: String,
    pub(super) remote_id: String,
    pub(super) timing: String,
    pub(super) format: Option<String>,
    pub(super) body: Option<String>,
    etag: Option<String>,
    pub(super) matched_title: Option<String>,
    pub(super) matched_duration_ms: Option<i64>,
    pub(super) credit_name: Option<String>,
    pub(super) credit_url: Option<String>,
    pub(super) song_url: Option<String>,
    asked_for: Option<String>,
    due: bool,
}

impl Kept {
    pub(super) fn timing(&self) -> Timing {
        Timing::named(&self.timing)
    }

    /// The name by which a person chooses it.
    pub(super) fn key(&self) -> String {
        format!("{}:{}", self.source, self.remote_id)
    }

    /// Whether it was asked for as the song is now.
    fn fits(&self, asked_for: &str) -> bool {
        self.asked_for.as_deref().is_none_or(|old| old == asked_for)
    }
}

pub(super) const PENDING: &str = "lyrics_pending";

fn pending() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, PENDING)
}

fn unavailable() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "lyrics_unavailable")
}

async fn kept(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Kept>> {
    sqlx::query_as(
        "SELECT source,remote_id,timing,format,body,etag,matched_title,matched_duration_ms,
            credit_name,credit_url,song_url,asked_for,due_at<=now() AS due
         FROM song_lyrics WHERE entity_id=$1 ORDER BY source,place,remote_id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
}

/// The song as people who send lyrics know it: by the tags of its file, but not
/// by a tag that says "Various Artists" where the performer is known.
async fn song(pool: &PgPool, account: Uuid, id: Uuid) -> Result<Row, ApiError> {
    sqlx::query_as(
        "SELECT coalesce(tag.title,t.display_title) AS title,
            coalesce(tag.album,album.display_title) AS album,
            coalesce((SELECT string_agg(p.display_title,', ' ORDER BY c.position)
                FROM item_credits c JOIN entities p ON p.id=c.artist_id
                WHERE c.credit_type='artist' AND c.entity_id=t.id AND c.role='performer' AND c.record IS NOT NULL),
                tag.artist,artist.display_title) AS artist,tag.isrc,
            (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=t.id
               AND key='lrclib' ORDER BY ordinal LIMIT 1) AS lrclib_id,
            coalesce(file.duration_ms,t.duration_ms)::bigint AS duration_ms,
            EXISTS(SELECT FROM libraries_config c WHERE c.library_id=t.library_id
                AND c.library_path_id IS NULL AND c.key='metadata_lookups'
                AND c.value='true') AS lookups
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
                max(value) FILTER (WHERE key='probe_music_tag_artist') AS artist,
                max(value) FILTER (WHERE key='probe_music_tag_isrc') AS isrc
            FROM file_details WHERE file_id=file.id AND ordinal=0
                AND key IN ('probe_music_tag_title','probe_music_tag_album',
                            'probe_music_tag_artist','probe_music_tag_isrc')
         ) tag ON true
         WHERE t.id=$1 AND t.available AND t.kind='track'",
    )
    .bind(id)
    .bind(account)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)
}

/// Whether a service has to be asked: never before, for another title or
/// length, or too long ago.
fn wanted(rows: &[Kept], source: Source, asked_for: &str) -> bool {
    let mut own = rows
        .iter()
        .filter(|row| row.source == source.name())
        .peekable();
    own.peek().is_none() || own.any(|row| row.due || !row.fits(asked_for))
}

/// What the services have for a song that this account may open. With `wait`
/// they are asked when that is due, and only if the library allows it. Nothing
/// at all is an error when nobody can say whether there is something.
pub(super) async fn read(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    wait: Option<Duration>,
) -> Result<Vec<Kept>, ApiError> {
    let row = song(pool, account, id).await?;
    let mut rows = kept(pool, id).await?;
    let known = Song {
        artist: row.artist.unwrap_or_default(),
        title: row.title,
        album: row.album,
        duration_ms: row.duration_ms.unwrap_or_default(),
        isrc: row.isrc.as_deref().and_then(sources::isrc),
        lrclib_id: row.lrclib_id.and_then(|id| id.parse().ok()),
    };
    let asked_for = known.asked_for();
    let services = services(pool).await?;
    let show = |rows: &mut Vec<Kept>| {
        rows.retain(|row| {
            row.timing() != Timing::Missing
                && row.fits(&asked_for)
                && services.iter().any(|service| service.name() == row.source)
        });
    };
    let open: Vec<(Source, Option<String>)> = services
        .iter()
        .filter(|service| wanted(&rows, **service, &asked_for))
        .map(|service| {
            let last = rows
                .iter()
                .find(|row| row.source == service.name() && row.fits(&asked_for));
            (*service, last.and_then(|row| row.etag.clone()))
        })
        .collect();
    let asked = rows.iter().any(|row| row.fits(&asked_for));
    show(&mut rows);
    let Some(wait) = wait.filter(|_| !open.is_empty()) else {
        return Ok(rows);
    };
    if !row.lookups || !known.usable() {
        return if asked { Ok(rows) } else { Err(hidden()) };
    }
    let first = ASKING.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
    if !first {
        return if rows.is_empty() {
            Err(pending())
        } else {
            Ok(rows)
        };
    }
    let (task_pool, asking) = (pool.clone(), Asking(id));
    let task = tokio::spawn(async move {
        let _asking = asking;
        fetch(&task_pool, id, &known, &open).await
    });
    // What is there shows at once, and the answer waits for the next time.
    if !rows.is_empty() {
        return Ok(rows);
    }
    let answered = tokio::time::timeout(wait, task)
        .await
        .map_err(|_| pending())?
        .map_err(ApiError::unavailable)??;
    rows = kept(pool, id).await?;
    show(&mut rows);
    if rows.is_empty() && !answered {
        return Err(unavailable());
    }
    Ok(rows)
}

/// Ask these services at the same time and keep what they say. False when one
/// of them did not answer.
async fn fetch(
    pool: &PgPool,
    id: Uuid,
    song: &Song,
    open: &[(Source, Option<String>)],
) -> Result<bool, ApiError> {
    let answers = futures_util::future::join_all(
        open.iter()
            .map(|(source, etag)| source.ask(song, etag.as_deref())),
    )
    .await;
    let mut all = true;
    for ((source, _), answer) in open.iter().zip(answers) {
        match answer {
            Answer::Later => all = false,
            Answer::Same => {
                sqlx::query(
                    "UPDATE song_lyrics SET asked_at=now(),due_at=now()+interval '30 days'
                     WHERE entity_id=$1 AND source=$2",
                )
                .bind(id)
                .bind(source.name())
                .execute(pool)
                .await?;
            }
            Answer::Found(found) => save(pool, id, *source, &song.asked_for(), &found).await?,
        }
    }
    Ok(all)
}

/// Put what a service has now in the place of what it had. What it took back
/// goes here too.
async fn save(
    pool: &PgPool,
    id: Uuid,
    source: Source,
    asked_for: &str,
    found: &[Found],
) -> Result<(), ApiError> {
    let missing = [Found {
        remote_id: String::new(),
        timing: Timing::Missing,
        format: None,
        body: None,
        etag: None,
        title: None,
        duration_ms: None,
        credit_name: None,
        credit_url: None,
        song_url: None,
    }];
    let found = if found.is_empty() { &missing } else { found };
    let mut tx = pool.begin().await?;
    // The song can be gone by now.
    let there: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM entities WHERE id=$1 FOR KEY SHARE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if there.is_none() {
        return Ok(());
    }
    sqlx::query("DELETE FROM song_lyrics WHERE entity_id=$1 AND source=$2")
        .bind(id)
        .bind(source.name())
        .execute(&mut *tx)
        .await?;
    for (place, found) in found.iter().enumerate() {
        sqlx::query(
            "INSERT INTO song_lyrics(entity_id,source,remote_id,place,timing,format,body,etag,
                matched_title,matched_duration_ms,credit_name,credit_url,song_url,asked_for,
                asked_at,due_at)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,now(),
                now()+make_interval(days=>$15))",
        )
        .bind(id)
        .bind(source.name())
        .bind(&found.remote_id)
        .bind(place as i16)
        .bind(found.timing.name())
        .bind(found.format)
        .bind(&found.body)
        .bind(&found.etag)
        .bind(&found.title)
        .bind(found.duration_ms)
        .bind(&found.credit_name)
        .bind(&found.credit_url)
        .bind(&found.song_url)
        .bind(asked_for)
        // New lyrics come soon for new songs. Better ones for old songs are rare.
        .bind(if found.timing == Timing::Missing {
            14
        } else {
            30
        })
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}
