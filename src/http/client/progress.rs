//! Account progress and episode selection. Only return IDs in the current grants.
pub(super) mod listens;
mod music;
pub(super) mod plays;
mod store;
mod video;

use super::*;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap};

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum NextItem {
    Chapter(reading::NextChapter),
    Episode(NextEpisode),
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct NextEpisode {
    pub(super) id: Uuid,
    playable: bool,
    kind: String,
    title: String,
    pub(super) season: Option<i32>,
    pub(super) number: Option<i32>,
    pub(super) position: i64,
    unit: String,
    duration_ms: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Summary {
    root: Uuid,
    total: i64,
    watched: i64,
    started: i64,
    fraction: f64,
    viewed: Option<DateTime<Utc>>,
    hidden: Option<bool>,
    #[sqlx(flatten)]
    next: NextEpisode,
}

pub(super) async fn decorate(pool: &PgPool, user: Uuid, items: &mut [Item]) -> sqlx::Result<()> {
    video::decorate(pool, user, items).await?;
    let mut groups = HashMap::new();
    for row in items {
        if matches!(row.kind.as_str(), "tv" | "anime" | "season") {
            row.playable = Some(false);
            row.finished = Some(false);
            row.watch_state = Some("unwatched".into());
            row.total_count = Some(0);
            row.watched_count = Some(0);
            row.started_count = Some(0);
            groups.insert(row.id, row);
        } else if row.watch_state.is_some() {
            let done = row.finished.unwrap_or(false);
            let position = row.position.unwrap_or_default();
            row.finished = Some(done);
            let unknown =
                row.kind == "movie" && row.progress_at.is_some() && row.position.is_none();
            row.resume_position = if unknown && !done {
                None
            } else {
                let short = matches!(row.kind.as_str(), "movie" | "episode")
                    && position > 0
                    && position < resume_floor_ms(row.duration_ms);
                if done {
                    Some(0)
                } else {
                    (!short).then_some(position)
                }
            };
            row.progress_fraction = if done {
                Some(1.0)
            } else if unknown {
                None
            } else if position == 0 {
                Some(0.0)
            } else if row.unit.as_deref() == Some("ms") {
                row.duration_ms
                    .filter(|d| *d > 0)
                    .map(|d| (position as f64 / d as f64).min(1.0))
            } else {
                None
            };
        }
    }
    if groups.is_empty() {
        return Ok(());
    }
    // Many shows of a list were never begun. For those the first episode and
    // the number of episodes say it all, so only the others are read whole.
    // An account can have tens of thousands of places. The shows of the list are
    // looked up in them, not the other way round.
    // IS TRUE: read `begun` once, not again for each show.
    let sql = concat!(
        "WITH viewer AS (SELECT $1::uuid account_id),
        asked AS MATERIALIZED (SELECT i.id,i.library_id,i.kind FROM entities i
          JOIN library_access a USING(library_id)
          JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
          WHERE a.account_id=$1 AND i.id=ANY($2) AND i.available),
        begun AS MATERIALIZED (
          SELECT r.id FROM asked r WHERE EXISTS (
            SELECT FROM (SELECT r.id WHERE r.kind='season' UNION ALL SELECT id FROM entities
                WHERE parent_id=r.id AND kind='season' AND r.kind<>'season') s
            CROSS JOIN LATERAL (SELECT id FROM entities
                WHERE parent_id=s.id AND kind='episode' OFFSET 0) e
            CROSS JOIN LATERAL (SELECT FROM entity_progress p
                WHERE p.account_id=$1 AND p.entity_id=e.id AND p.position_unit='ms' AND NOT p.of_song
                  AND (p.finished OR p.position>0 OR p.reading_progression>0) OFFSET 0) p
            OFFSET 0)),
        roots AS (SELECT * FROM asked WHERE (id IN (SELECT id FROM begun)) IS TRUE),
        ",
        include_str!("episode_progress.sql"),
        ", seasons AS MATERIALIZED (
          SELECT r.id AS root,s.id,s.library_id,ts.season_number AS number,r.kind,n.total,
                 bool_or(ts.season_number<>0) OVER (PARTITION BY r.id) AS regular
          FROM asked r
          JOIN entities s ON s.library_id=r.library_id AND s.kind='season' AND s.available
            AND ((r.kind='season' AND s.id=r.id)
              OR (r.kind IN ('series','tv','anime') AND s.parent_id=r.id))
          JOIN tv_seasons ts ON ts.id=s.id
          CROSS JOIN LATERAL (SELECT count(*) AS total FROM entities e WHERE e.parent_id=s.id
            AND e.library_id=s.library_id AND e.kind='episode' AND e.available) n
          WHERE n.total>0 AND (r.id IN (SELECT id FROM begun)) IS NOT TRUE),
        fresh AS (
          SELECT s.root,sum(s.total)::bigint,0::bigint,0::bigint,0.0::float8,
                 NULL::timestamptz,NULL::timestamptz,NULL::boolean,
                 (SELECT e.id FROM seasons f
                  JOIN entities e ON e.parent_id=f.id AND e.library_id=f.library_id
                    AND e.kind='episode' AND e.available
                  JOIN tv_episodes te ON te.id=e.id
                  WHERE f.root=s.root AND f.number=min(s.number)
                  ORDER BY te.episode_number,e.id LIMIT 1)
          FROM seasons s WHERE s.kind='season' OR s.number<>0 OR NOT s.regular GROUP BY s.root)
        SELECT g.*, i.id,i.kind,i.display_title AS title,m.season,m.number, 'ms'::text AS unit,
            EXISTS(SELECT FROM entity_files link JOIN library_files f ON f.id=link.file_id
                   JOIN library_paths root ON root.id=f.library_path_id AND root.library_id=i.library_id
                   WHERE link.entity_id=i.id AND f.class='primary'
                     AND ",
        available_source!("i.kind"),
        ") AS playable,
            m.duration AS duration_ms,
            CASE WHEN NOT m.done AND m.ms>=",resume_floor!("m.duration")," THEN m.ms ELSE 0 END AS position
        FROM (SELECT * FROM episode_summary UNION ALL SELECT * FROM fresh) g
        JOIN entities i ON i.id=g.next_id
        -- Not from `members` or `episodes_seen`: that compares every show with every episode.
        CROSS JOIN LATERAL (
            SELECT ts.season_number AS season,te.episode_number AS number,i.duration_ms AS duration,
                   coalesce(p.finished,false) AS done,coalesce(p.position,0) AS ms
            FROM tv_episodes te JOIN tv_seasons ts ON ts.id=i.parent_id
            LEFT JOIN LATERAL (SELECT finished,position FROM entity_progress p
                WHERE p.account_id=$1 AND p.entity_id=te.id AND p.position_unit='ms' AND NOT p.of_song
                  AND (p.finished OR p.position>0 OR p.reading_progression>0) OFFSET 0) p ON true
            WHERE te.id=i.id OFFSET 0) m"
    );
    let rows = sqlx::query_as::<_, Summary>(sql)
        .bind(user)
        .bind(groups.keys().copied().collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
    for summary in rows {
        let Some(row) = groups.remove(&summary.root) else {
            continue;
        };
        let done = summary.total == summary.watched;
        row.finished = Some(done);
        row.watch_state = Some(
            if done {
                "watched"
            } else if summary.viewed.is_some() {
                "in_progress"
            } else {
                "unwatched"
            }
            .into(),
        );
        row.progress_at = summary.viewed;
        row.viewed_at = summary.viewed;
        row.continue_hidden = summary.hidden.unwrap_or(false);
        row.total_count = Some(summary.total);
        row.watched_count = Some(summary.watched);
        row.started_count = Some(summary.started);
        row.progress_fraction = Some(summary.fraction);
        row.playable = Some(summary.next.playable);
        row.next = Some(NextItem::Episode(summary.next));
    }
    Ok(())
}

// Keep the shelf and its counts in one snapshot, including the next unseen
// episode of an unfinished show. Only expand series with account activity.
// Every page of the shelf ranks the same way, so pages neither repeat nor skip.
pub(super) async fn continuing(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    totals: &mut BTreeMap<String, i64>,
    kinds: &[&str],
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    // The account's rows are read first: they are far fewer than the items of
    // its libraries, which the planner else reads one by one. It also expects
    // a few of them where there can be tens of thousands, so seasons and shows
    // are looked up once each and not joined. An episode has the library and
    // the age of its season (`entities_parent_id_library_id_parent_kind_fkey`,
    // `entity_age_on_write`), so rights are asked for each season; the index
    // `entities_episode_arrival` then answers for the episodes alone. A show
    // that is watched to its end is not on the shelf, and its episodes need
    // not be read to see that.
    let sql = concat!("WITH viewer AS (SELECT $1::uuid account_id),
        mine AS MATERIALIZED (
          SELECT * FROM entity_progress WHERE account_id=$1 AND NOT of_song
            AND (finished OR position>0 OR reading_progression>0)
        ), granted AS MATERIALIZED (
          SELECT l.id FROM library_access a
          JOIN libraries l ON l.id=a.library_id AND l.removed_at IS NULL
          WHERE a.account_id=$1 AND l.id=ANY($2)
        ), begun_titles AS (
          SELECT i.id,i.kind,p.updated_at FROM mine p JOIN entities i ON i.id=p.entity_id
          WHERE NOT p.finished AND NOT p.continue_hidden AND p.updated_at IS NOT NULL
            AND i.library_id IN (SELECT id FROM granted) AND i.available
            AND i.kind NOT IN ('track','episode') AND i.kind=ANY($3)", crate::rights::age_open!("i", "$1"), "
            AND (p.position>=CASE WHEN i.kind='movie' THEN ",resume_floor!("i.duration_ms")," ELSE 1 END
              OR p.reading_progression>0)
        ), places AS MATERIALIZED (
          SELECT e.parent_id,
                 count(*) FILTER (WHERE p.finished AND p.position_unit='ms') AS done
          FROM mine p JOIN entities e ON e.id=p.entity_id AND e.kind='episode' AND e.available
          WHERE 'episode'=ANY($3) GROUP BY e.parent_id
        ), begun AS MATERIALIZED (
          SELECT s.parent_id AS id,s.library_id,
                 sum(p.done) FILTER (WHERE s.season_number<>0) AS done
          FROM places p CROSS JOIN LATERAL (
            SELECT s.parent_id,s.library_id,ts.season_number
            FROM entities s JOIN tv_seasons ts ON ts.id=s.id
            WHERE s.id=p.parent_id AND s.kind='season' AND s.available
              AND s.library_id IN (SELECT id FROM granted)", crate::rights::age_open!("s", "$1"), "
            OFFSET 0) s
          GROUP BY s.parent_id,s.library_id
        ), roots AS MATERIALIZED (
          SELECT r.id,r.library_id,r.kind FROM begun b
          CROSS JOIN LATERAL (SELECT id,library_id,kind FROM entities WHERE id=b.id
              AND library_id=b.library_id AND kind='series' AND available OFFSET 0) r
          CROSS JOIN LATERAL (SELECT coalesce(sum((SELECT count(*) FROM entities e
                WHERE e.parent_id=s.id AND e.kind='episode' AND e.available)),0) AS total
              FROM entities s JOIN tv_seasons ts ON ts.id=s.id AND ts.season_number<>0
              WHERE s.parent_id=b.id AND s.library_id=b.library_id AND s.kind='season'
                AND s.available OFFSET 0) n
          WHERE n.total=0 OR n.total>coalesce(b.done,0)
        ), ",include_str!("episode_progress.sql"),", shelf AS (
          SELECT id,kind,updated_at FROM begun_titles
          UNION ALL SELECT next_id,'tv',shelf_time FROM episode_summary
            WHERE watched<total AND shelf_time IS NOT NULL AND NOT hidden
        ), results AS (SELECT id,updated_at,row_number() OVER (ORDER BY updated_at DESC,id) AS n FROM shelf)
        SELECT 'in_progress_'||kind AS key,count(*) AS total,NULL::uuid AS id,0 AS n FROM shelf GROUP BY kind
        UNION ALL SELECT NULL,0,id,n FROM results WHERE n>$4 AND n<=$4+$5 ORDER BY n");
    let rows = sqlx::query_as::<_, (Option<String>, i64, Option<Uuid>, i64)>(sql)
        .bind(user)
        .bind(libs)
        .bind(kinds)
        .bind(offset)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    let mut ids = Vec::new();
    for (key, count, id, _) in rows {
        if let Some(key) = key {
            totals.insert(key, count);
        }
        if let Some(id) = id {
            ids.push(id);
        }
    }
    Ok(ids)
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ReturnItem {
    /// Return the updated item, including the account's resume decision.
    #[serde(default)]
    return_item: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct WatchedItem {
    #[serde(flatten)]
    item: Item,
    #[serde(flatten)]
    change: crate::http::bulk::Change,
}

pub(super) async fn response(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    requested: ReturnItem,
    change: Option<crate::http::bulk::Change>,
) -> Result<Response, ApiError> {
    if !requested.return_item {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let mut row: Item = sqlx::query_as(visible!("AND i.id=$2"))
        .bind(user)
        .bind(id)
        .fetch_one(pool)
        .await?;
    display::decorate(pool, user, std::slice::from_mut(&mut row), false).await?;
    Ok(match change {
        Some(change) => Json(WatchedItem { item: row, change }).into_response(),
        None => Json(row).into_response(),
    })
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Progress {
    pub(super) position: i64,
    /// ms for audio and video, chapter for EPUB, page for PDF and CBZ.
    #[serde(default)]
    pub(super) unit: String,
    #[serde(default)]
    pub(super) finished: bool,
    /// UTC observation time for reconnects. A newer saved position takes precedence.
    pub(super) observed_at: Option<DateTime<Utc>>,
    /// The playing source. A different edition can have different marker times.
    pub(super) file_id: Option<Uuid>,
    /// The playback session that authorized this video or track observation.
    playback_id: Option<Uuid>,
    /// Cumulative audible milliseconds on this music deck, excluding pauses and seeks.
    listened_ms: Option<i64>,
    /// A chapter on an audiobook. The position is relative to this chapter.
    pub(super) chapter_id: Option<Uuid>,
    /// Canonical EPUB section path and within-section fraction.
    pub(super) locator: Option<reading::Locator>,
}

/// The position of a player that has no playback session.
pub(super) async fn save_position(
    pool: &PgPool,
    session: &Session,
    item: Uuid,
    file: Option<Uuid>,
    position: i64,
) -> Result<(), ApiError> {
    let progress = Progress {
        position,
        unit: "ms".into(),
        finished: false,
        observed_at: None,
        file_id: file,
        playback_id: None,
        listened_ms: None,
        chapter_id: None,
        locator: None,
    };
    video::legacy_save(pool, session, item, &progress).await
}

pub(super) async fn save(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<ReturnItem>,
    Json(mut p): Json<Progress>,
) -> Result<Response, ApiError> {
    let kind: String = sqlx::query_scalar(concat!(
        "SELECT i.kind FROM entities i JOIN library_access a USING(library_id)
             JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
             WHERE i.id=$1 AND a.account_id=$2 AND i.available",
        crate::rights::age_open!("i", "$2")
    ))
    .bind(id)
    .bind(session.user)
    .fetch_one(&pool)
    .await?;
    if kind == "audiobook" && p.chapter_id.is_some() && p.unit.is_empty() {
        p.unit = "ms".into();
    }
    let valid = match kind.as_str() {
        "book" => matches!(p.unit.as_str(), "page" | "chapter" | "character"),
        "movie" | "episode" | "track" | "audiobook" => p.unit == "ms",
        _ => false,
    };
    let video = matches!(kind.as_str(), "movie" | "episode");
    if !valid
        || p.position < 0
        || (kind != "audiobook" && p.chapter_id.is_some())
        || (kind != "book" && p.locator.is_some())
        || (kind != "track" && p.listened_ms.is_some())
        || (!video && kind != "track" && p.playback_id.is_some())
    {
        return Err(invalid());
    }
    if matches!(kind.as_str(), "book" | "audiobook") {
        return reading::save(&pool, &session, id, &kind, p, query).await;
    }
    if video {
        if let Some(playback) = p.playback_id {
            video::session_save(&pool, &session, id, playback, &p).await?;
        } else {
            video::legacy_save(&pool, &session, id, &p).await?;
        }
        return response(&pool, session.user, id, query, None).await;
    }
    music::save(&pool, &session, id, &p).await?;
    response(&pool, session.user, id, query, None).await
}

#[cfg(test)]
mod of_song_tests {
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn progress_knows_whether_it_belongs_to_a_song() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("of_song_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO accounts(id,username,password_hash) VALUES (md5('me')::uuid,'me','x');
             INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('artist','artist',NULL),('album','album','artist'),('song','track','album'),
                 ('film','movie',NULL)) AS s(k,kind,parent);
             INSERT INTO entity_progress(account_id,entity_id,position,position_unit)
               SELECT md5('me')::uuid,md5(k)::uuid,1,'ms' FROM (VALUES ('song'),('film')) AS s(k);",
        )
        .execute(&pool)
        .await?;
        let songs: Vec<bool> = sqlx::query_scalar(
            "SELECT of_song FROM entity_progress ORDER BY entity_id<>md5('song')::uuid",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(songs, [true, false]);
        // A join moves progress to another item.
        sqlx::raw_sql(
            "DELETE FROM entity_progress WHERE entity_id=md5('song')::uuid;
             UPDATE entity_progress SET entity_id=md5('song')::uuid;",
        )
        .execute(&pool)
        .await?;
        let song: bool = sqlx::query_scalar("SELECT of_song FROM entity_progress")
            .fetch_one(&pool)
            .await?;
        assert!(song);
        Ok(())
    }
}
