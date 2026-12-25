//! Album shelves with a subject: last month's favorites, and one artist, genre
//! and record label a day, drawn from what the account plays.
use super::*;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The most albums one of these shelves holds.
const MOST: i64 = 100;
/// How long the Music page waits for the label shelf of the day.
const PATIENCE: Duration = Duration::from_millis(150);

/// How much the plays of the songs in `p` say about the taste of today. They
/// count half for each half year since the song was last played. Without that,
/// years of imported history outweigh what the account plays now.
macro_rules! taste {
    () => {
        "sum(p.play_count*power(0.5::float8,extract(epoch FROM greatest(
            now()-coalesce(p.last_played_at,p.updated_at),interval '0'))::float8/15552000))"
    };
}

#[derive(Clone)]
pub(in super::super) struct Pick {
    pub title: Cow<'static, str>,
    pub ids: Vec<Uuid>,
}

fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs() / 86_400)
}

/// The albums of last month that the account played most. A new account without
/// enough of them gets the current month.
pub(super) async fn most_played(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
) -> sqlx::Result<Option<Pick>> {
    for back in [1i32, 0] {
        let (month, ids): (String, Vec<Uuid>) = sqlx::query_as(
            "WITH span AS (
                SELECT date_trunc('month',now() AT TIME ZONE 'UTC')-make_interval(months=>$3) AS start
             ), albums AS (
                SELECT album.id,count(*) AS n FROM span
                JOIN play_events e ON e.account_id=$1
                    AND e.started_at>=span.start AT TIME ZONE 'UTC'
                    AND e.started_at<(span.start+interval '1 month') AT TIME ZONE 'UTC'
                JOIN entities track ON track.id=e.entity_id AND track.available AND track.kind='track'
                JOIN entities album ON album.id=track.parent_id AND album.available
                JOIN entities artist ON artist.id=album.parent_id AND artist.available
                WHERE track.library_id=ANY($2)
                GROUP BY album.id
             ) SELECT to_char(span.start,'FMMonth'),
                 ARRAY(SELECT id FROM albums ORDER BY n DESC,id LIMIT $4) FROM span",
        )
        .bind(user)
        .bind(libs)
        .bind(back)
        .bind(MOST)
        .fetch_one(pool)
        .await?;
        if ids.len() as i64 >= HISTORY_MIN {
            return Ok(Some(Pick {
                title: format!("Most played in {month}").into(),
                ids,
            }));
        }
    }
    Ok(None)
}

/// One of the ten most played artists with enough albums, a different one each day.
pub(super) async fn more_by(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
) -> sqlx::Result<Option<Pick>> {
    let row: Option<(String, Vec<Uuid>)> = sqlx::query_as(
        concat!("WITH played AS (
            SELECT album.parent_id AS id,", taste!(), " AS n FROM entity_progress p
            JOIN entities track ON track.id=p.entity_id AND track.available AND track.kind='track'
            JOIN entities album ON album.id=track.parent_id AND album.available
            WHERE p.account_id=$1 AND p.play_count>0 AND track.library_id=ANY($2)
            GROUP BY album.parent_id
         ), top AS (
            SELECT artist.id,artist.display_title AS name FROM played
            JOIN entities artist ON artist.id=played.id AND artist.available AND artist.kind='artist'
            WHERE (SELECT count(*) FROM (
                SELECT 1 FROM entities a WHERE a.parent_id=artist.id AND a.kind='album'
                    AND a.available AND a.library_id=ANY($2) LIMIT $4) enough)>=$4
            ORDER BY played.n DESC,artist.id LIMIT 10
         ), chosen AS (
            SELECT id,name FROM top ORDER BY hashtextextended(id::text,$3) LIMIT 1
         ) SELECT name,ARRAY(SELECT a.id FROM entities a
              WHERE a.parent_id=chosen.id AND a.kind='album' AND a.available
                AND a.library_id=ANY($2)
              ORDER BY a.release_date DESC NULLS LAST,a.year DESC NULLS LAST,a.id LIMIT $5)
           FROM chosen")
    )
    .bind(user)
    .bind(libs)
    .bind(today() as i64)
    .bind(HISTORY_MIN)
    .bind(MOST)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(name, ids)| Pick {
        title: format!("More by {name}").into(),
        ids,
    }))
}

/// Up to this many albums and artists under a genre, its albums are found from
/// those entries. Each costs some ten blocks, while asking the albums in turn
/// costs a few thousand for a common genre and all of them for a rare one.
const RARE_GENRE: i64 = 400;

/// One of the account's five favorite genres. An album has the genres on itself
/// and on its artist.
pub(super) async fn more_in_genre(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
) -> sqlx::Result<Option<Pick>> {
    let mut genres: Vec<String> = sqlx::query_scalar(concat!(
        "WITH played AS (
            SELECT album.id,album.parent_id AS artist,",
        taste!(),
        " AS n FROM entity_progress p
            JOIN entities track ON track.id=p.entity_id AND track.available AND track.kind='track'
            JOIN entities album ON album.id=track.parent_id AND album.available
            WHERE p.account_id=$1 AND p.play_count>0 AND track.library_id=ANY($2)
            GROUP BY album.id
         ), top AS (
            SELECT g.value FROM played
            JOIN entities_details g ON g.entity_id IN (played.id,played.artist) AND g.key='genre'
            -- Listeners also file years and decades as genres.
            WHERE g.value !~ '^[0-9]+s?$'
              AND g.value NOT IN ('unknown','misc','miscellaneous','other','seen live')
            GROUP BY g.value ORDER BY sum(played.n) DESC,g.value LIMIT 5
         ) SELECT value FROM top ORDER BY hashtextextended(value,$3)"
    ))
    .bind(user)
    .bind(libs)
    .bind(today() as i64)
    .fetch_all(pool)
    .await?;
    for genre in genres.drain(..) {
        let tagged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT FROM entities_details
             WHERE key='genre' AND octet_length(value)<=2500 AND value=$1 LIMIT $2) x",
        )
        .bind(&genre)
        .bind(RARE_GENRE + 1)
        .fetch_one(pool)
        .await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(if tagged <= RARE_GENRE {
            // From the genre's own entries to their albums.
            "WITH g AS MATERIALIZED (
                SELECT entity_id FROM entities_details
                WHERE key='genre' AND octet_length(value)<=2500 AND value=$1
             )
             SELECT a.id FROM entities a
             WHERE a.id IN (
                    SELECT entity_id FROM g
                    UNION ALL
                    SELECT b.id FROM g JOIN entities b
                        ON b.parent_id=g.entity_id AND b.kind='album')
                AND a.kind='album' AND a.available AND a.library_id=ANY($2)
             ORDER BY hashtextextended(a.id::text,$3) LIMIT $4"
        } else {
            // The albums in the day's order, asked one by one until the shelf
            // is full. A genre that much is filed under is soon found.
            "SELECT x.id FROM (
                SELECT a.id,a.parent_id FROM entities a
                WHERE a.kind='album' AND a.available AND a.library_id=ANY($2)
                ORDER BY hashtextextended(a.id::text,$3) OFFSET 0
             ) x CROSS JOIN LATERAL (
                SELECT FROM entities_details d
                WHERE d.entity_id IN (x.id,x.parent_id) AND d.key='genre'
                    AND octet_length(d.value)<=2500 AND d.value=$1
                LIMIT 1
             ) tagged LIMIT $4"
        })
        .bind(&genre)
        .bind(libs)
        .bind(today() as i64)
        .bind(MOST)
        .fetch_all(pool)
        .await?;
        if ids.len() as i64 >= HISTORY_MIN {
            return Ok(Some(Pick {
                title: format!("More in {genre}").into(),
                ids,
            }));
        }
    }
    Ok(None)
}

type Key = (Uuid, u64);
/// The label shelf of each account and set of libraries, with its day.
static LABELS: LazyLock<Mutex<HashMap<Key, (u64, Option<Pick>)>>> = LazyLock::new(Default::default);
static READING: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(Default::default);

/// Labels live in file tags, which no index finds by value. The day's shelf is
/// therefore read once and kept. Without `wait` a slow first read finishes in
/// the background and the shelf appears on a later visit.
pub(super) async fn more_from_label(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    wait: bool,
) -> sqlx::Result<Option<Pick>> {
    let mut hasher = DefaultHasher::new();
    let mut sorted = libs.to_vec();
    sorted.sort_unstable();
    sorted.hash(&mut hasher);
    let key = (user, hasher.finish());
    let day = today();
    if let Some((read, pick)) = LABELS.lock().unwrap_or_else(|e| e.into_inner()).get(&key)
        && *read == day
    {
        return Ok(pick.clone());
    }
    if !wait
        && !READING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key)
    {
        return Ok(None);
    }
    let pool = pool.clone();
    let libs = sorted;
    let task = tokio::spawn(async move {
        let pick = label(&pool, user, &libs, day).await;
        if let Ok(pick) = &pick {
            LABELS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, (day, pick.clone()));
        }
        READING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        pick
    });
    if wait {
        return task.await.unwrap_or(Ok(None));
    }
    match tokio::time::timeout(PATIENCE, task).await {
        Ok(pick) => pick.unwrap_or(Ok(None)),
        Err(_) => Ok(None),
    }
}

/// One label of the account's most played albums that has enough albums. An
/// album belongs to a label that one of its files names.
async fn label(pool: &PgPool, user: Uuid, libs: &[Uuid], day: u64) -> sqlx::Result<Option<Pick>> {
    let row: Option<(String, Vec<Uuid>)> = sqlx::query_as(
        // Only the labels the account played, not the label of every album. The
        // tags are read from the index `library_files_labels`, whose three
        // conditions the query repeats.
        concat!(
            "WITH played AS MATERIALIZED (
            SELECT track.parent_id AS id,",
            taste!(),
            " AS n FROM entity_progress p
            JOIN entities track ON track.id=p.entity_id AND track.kind='track'
            WHERE p.account_id=$1 AND p.play_count>0
            GROUP BY track.parent_id
         ), wanted AS MATERIALIZED (
            SELECT tag.label,sum(played.n) AS n FROM played
            JOIN entities album ON album.id=played.id AND album.library_id=ANY($2)
            CROSS JOIN LATERAL (
                SELECT lower(btrim(d.value)) AS label FROM entities t
                JOIN entity_files s ON s.entity_id=t.id
                JOIN library_files_details d ON d.file_id=s.file_id AND d.ordinal=0
                    AND d.key IN ('probe_music_tag_label','probe_music_tag_publisher')
                    AND octet_length(d.value)<=1000
                WHERE t.parent_id=album.id AND t.kind='track' AND t.available
                ORDER BY d.key,t.id LIMIT 1
            ) tag
            WHERE tag.label NOT IN ('','[no label]')
            GROUP BY tag.label ORDER BY n DESC,tag.label LIMIT 40
         ), sized AS MATERIALIZED (
            -- Whether a label has enough albums shows in its first files. The
            -- albums themselves are read for the one that is picked. The labels
            -- come in order, so the test ends with the tenth that passes.
            SELECT wanted.n,wanted.label FROM wanted
            WHERE (SELECT count(DISTINCT head.album) FROM (
                SELECT t.parent_id AS album FROM library_files_details d
                JOIN entity_files s ON s.file_id=d.file_id
                JOIN entities t ON t.id=s.entity_id AND t.kind='track' AND t.available
                    AND t.library_id=ANY($2)
                WHERE d.key IN ('probe_music_tag_label','probe_music_tag_publisher')
                    AND d.ordinal=0 AND octet_length(d.value)<=1000
                    AND lower(btrim(d.value))=wanted.label LIMIT 1000) head)>=$4
            LIMIT 10
         ), picked AS MATERIALIZED (
            SELECT label FROM sized
            ORDER BY hashtextextended(label,$3) LIMIT 1
         ) SELECT min(own.name),(array_agg(own.id ORDER BY own.year DESC NULLS LAST,own.id))[1:$5]
         FROM (
            SELECT album.id,album.year,min(btrim(d.value)) AS name FROM picked
            JOIN library_files_details d ON lower(btrim(d.value))=picked.label
                AND d.key IN ('probe_music_tag_label','probe_music_tag_publisher')
                AND d.ordinal=0 AND octet_length(d.value)<=1000
            JOIN entity_files s ON s.file_id=d.file_id
            JOIN entities t ON t.id=s.entity_id AND t.kind='track' AND t.available
            JOIN entities album ON album.id=t.parent_id AND album.kind='album'
                AND album.available AND album.library_id=ANY($2)
            JOIN entities artist ON artist.id=album.parent_id AND artist.available
            GROUP BY album.id,album.year
         ) own HAVING count(*)>=$4"
        ),
    )
    .bind(user)
    .bind(libs)
    .bind(day as i64)
    .bind(HISTORY_MIN)
    .bind(MOST)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(name, ids)| Pick {
        title: format!("More from {name}").into(),
        ids,
    }))
}
