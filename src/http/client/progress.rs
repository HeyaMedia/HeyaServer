//! Account progress and episode selection. Only return IDs in the current grants.
pub mod listens;
mod music;
pub(super) mod plays;
mod store;
mod video;

use super::*;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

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
pub(super) struct Summary {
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
    for row in items {
        if matches!(row.kind.as_str(), "tv" | "anime" | "season") {
            row.playable = Some(false);
            row.finished = Some(false);
            row.watch_state = Some("unwatched".into());
            row.total_count = Some(0);
            row.watched_count = Some(0);
            row.started_count = Some(0);
        } else if row.watch_state.is_some() {
            let done = row.finished.unwrap_or(false);
            let position = row.position.unwrap_or_default();
            row.finished = Some(done);
            let unknown =
                row.kind == "movie" && row.progress_at.is_some() && row.position.is_none();
            row.resume_position = if unknown && !done {
                None
            } else {
                let short = matches!(row.kind.as_str(), "movie" | "episode" | "music_video")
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
    Ok(())
}

/// How far the account is in these shows and seasons, and the next episode of
/// each. It needs only the IDs, so a page reads it beside its other parts.
pub(super) async fn shows(pool: &PgPool, user: Uuid, ids: &[Uuid]) -> sqlx::Result<Vec<Summary>> {
    if ids.is_empty() {
        return Ok(Vec::new());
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
            CROSS JOIN LATERAL (SELECT FROM account_items p
                WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=e.id AND p.position_unit='ms' AND NOT p.of_song
                  AND (p.finished OR p.position>0 OR p.reading_progression>0) OFFSET 0) p
            OFFSET 0)),
        roots AS (SELECT * FROM asked WHERE (id IN (SELECT id FROM begun)) IS TRUE),
        ",
        include_str!("episode_progress.sql"),
        ", seasons AS MATERIALIZED (
          SELECT r.id AS root,s.id,s.library_id,ts.season_number AS number,r.kind,
                 n.episodes::bigint AS total,
                 bool_or(ts.season_number<>0) OVER (PARTITION BY r.id) AS regular
          FROM asked r
          JOIN entities s ON s.library_id=r.library_id AND s.kind='season' AND s.available
            AND ((r.kind='season' AND s.id=r.id)
              OR (r.kind IN ('series','tv','anime') AND s.parent_id=r.id))
          JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
          JOIN season_counts n ON n.season_id=s.id
          WHERE n.episodes>0 AND (r.id IN (SELECT id FROM begun)) IS NOT TRUE),
        fresh AS (
          SELECT s.root,sum(s.total)::bigint,0::bigint,0::bigint,0.0::float8,
                 NULL::timestamptz,NULL::timestamptz,NULL::boolean,
                 (SELECT e.id FROM seasons f
                  JOIN entities e ON e.parent_id=f.id AND e.library_id=f.library_id
                    AND e.kind='episode' AND e.available
                  JOIN entity_specs te ON te.kind='episode' AND te.id=e.id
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
        -- Not from `show_places`: that compares every show with every episode.
        CROSS JOIN LATERAL (
            SELECT ts.season_number AS season,te.episode_number AS number,i.duration_ms AS duration,
                   coalesce(p.finished,false) AS done,coalesce(p.position,0) AS ms
            FROM entity_specs te JOIN entity_specs ts ON ts.kind='season' AND ts.id=i.parent_id
            LEFT JOIN LATERAL (SELECT finished,position FROM account_items p
                WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.entity_id=te.id AND p.position_unit='ms' AND NOT p.of_song
                  AND (p.finished OR p.position>0 OR p.reading_progression>0) OFFSET 0) p ON true
            WHERE te.kind='episode' AND te.id=i.id OFFSET 0) m"
    );
    sqlx::query_as::<_, Summary>(sql)
        .bind(user)
        .bind(ids)
        .fetch_all(pool)
        .await
}

impl Summary {
    pub(super) fn place(&self) -> super::compat::Place {
        super::compat::Place {
            show: self.root,
            begun: self.watched > 0 || self.started > 0,
            finished: self.watched >= self.total,
        }
    }

    pub(super) fn show(&self) -> Uuid {
        self.root
    }

    /// Fill in the show or season after `decorate`.
    pub(super) fn fill(self, row: &mut Item) {
        let summary = self;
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
}

// Keep the shelf and its counts in one snapshot, including the next unseen
// episode of an unfinished show. Only expand series with account activity.
// Every page of the shelf ranks the same way, so pages neither repeat nor skip.
pub async fn continuing(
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
    // `entity_age_on_write`), so rights are asked for each season.
    // The places of a season say whether its show is on the shelf and where.
    // Only the shows of this page then read their episodes for the next one.
    let sql = concat!("WITH viewer AS (SELECT $1::uuid account_id),
        mine AS MATERIALIZED (
          SELECT * FROM account_items WHERE position_unit IS NOT NULL AND account_id=$1 AND NOT of_song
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
          SELECT m.season_id,count(*) FILTER (WHERE m.finished) AS done,
                 max(m.updated_at) FILTER (WHERE m.kept) AS at,
                 (array_agg(m.entity_id ORDER BY m.updated_at DESC,m.entity_id)
                    FILTER (WHERE m.kept))[1] AS last,
                 (array_agg(m.continue_hidden ORDER BY m.updated_at DESC,m.entity_id)
                    FILTER (WHERE m.kept))[1] AS hidden
          FROM (SELECT p.*,p.finished OR p.position>=(SELECT ",resume_floor!("e.duration_ms"),"
                    FROM entities e WHERE e.id=p.entity_id) AS kept
                FROM mine p
                WHERE 'episode'=ANY($3) AND p.season_id IS NOT NULL AND p.position_unit='ms'
                  AND p.entity_id NOT IN (SELECT id FROM entities WHERE kind='episode' AND NOT available)) m
          GROUP BY m.season_id
        ), begun AS MATERIALIZED (
          SELECT s.parent_id AS id,s.library_id,s.season_number<>0 AS regular,
                 sum(p.done) AS done,max(p.at) AS at,
                 (array_agg(p.hidden ORDER BY p.at DESC,p.last)
                    FILTER (WHERE p.at IS NOT NULL))[1] AS hidden
          FROM places p CROSS JOIN LATERAL (
            SELECT s.parent_id,s.library_id,ts.season_number
            FROM entities s JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
            WHERE s.id=p.season_id AND s.kind='season' AND s.available
              AND s.library_id IN (SELECT id FROM granted)", crate::rights::age_open!("s", "$1"), "
            OFFSET 0) s
          GROUP BY s.parent_id,s.library_id,s.season_number<>0
        ), shows AS MATERIALIZED (
          -- Specials count only for a show that has nothing else.
          SELECT b.id,b.library_id,b.at FROM begun b
          CROSS JOIN LATERAL (SELECT FROM entities WHERE id=b.id
              AND library_id=b.library_id AND kind='series' AND available OFFSET 0) r
          CROSS JOIN LATERAL (
              SELECT coalesce(sum(c.episodes) FILTER (WHERE ts.season_number<>0),0) AS regular,
                     coalesce(sum(c.episodes) FILTER (WHERE ts.season_number=0),0) AS special
              FROM entities s JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
              JOIN season_counts c ON c.season_id=s.id
              WHERE s.parent_id=b.id AND s.library_id=b.library_id AND s.kind='season'
                AND s.available OFFSET 0) n
          WHERE b.at IS NOT NULL AND NOT b.hidden AND b.regular=(n.regular>0)
            AND b.done<CASE WHEN b.regular THEN n.regular ELSE n.special END
        ), roots AS MATERIALIZED (
          SELECT id,library_id,'series'::text AS kind FROM shows WHERE at>=coalesce((
            SELECT at FROM (SELECT at FROM shows UNION ALL SELECT updated_at FROM begun_titles) x
            ORDER BY at DESC OFFSET $4+$5-1 LIMIT 1),'-infinity')
        ), ",include_str!("episode_progress.sql"),", results AS (
          SELECT id,updated_at,row_number() OVER (ORDER BY updated_at DESC,id) AS n FROM (
            SELECT id,updated_at FROM begun_titles
            UNION ALL SELECT next_id,shelf_time FROM episode_summary) shelf)
        SELECT 'in_progress_'||kind AS key,count(*) AS total,NULL::uuid AS id,0 AS n FROM (
            SELECT kind FROM begun_titles UNION ALL SELECT 'tv' FROM shows) shelf GROUP BY kind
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
pub struct ReturnItem {
    /// Return the updated item, including the account's resume decision.
    #[serde(default)]
    return_item: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct WatchedItem {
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
pub struct Progress {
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

pub async fn save(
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
        "movie" | "episode" | "music_video" | "track" | "audiobook" => p.unit == "ms",
        _ => false,
    };
    let video = matches!(kind.as_str(), "movie" | "episode" | "music_video");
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
             INSERT INTO account_items(account_id,entity_id,position,position_unit)
               SELECT md5('me')::uuid,md5(k)::uuid,1,'ms' FROM (VALUES ('song'),('film')) AS s(k);",
        )
        .execute(&pool)
        .await?;
        let songs: Vec<bool> = sqlx::query_scalar(
            "SELECT of_song FROM account_items WHERE position_unit IS NOT NULL ORDER BY entity_id<>md5('song')::uuid",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(songs, [true, false]);
        // A join moves progress to another item.
        sqlx::raw_sql(
            "DELETE FROM account_items WHERE position_unit IS NOT NULL AND entity_id=md5('song')::uuid;
             UPDATE account_items SET entity_id=md5('song')::uuid WHERE position_unit IS NOT NULL;",
        )
        .execute(&pool)
        .await?;
        let song: bool =
            sqlx::query_scalar("SELECT of_song FROM account_items WHERE position_unit IS NOT NULL")
                .fetch_one(&pool)
                .await?;
        assert!(song);
        // The season comes from the episode and follows it.
        sqlx::raw_sql(
            "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('show','series',NULL),('one','season','show'),('two','season','show'),
                 ('episode','episode','one')) AS s(k,kind,parent);
             UPDATE account_items SET entity_id=md5('episode')::uuid WHERE position_unit IS NOT NULL;",
        )
        .execute(&pool)
        .await?;
        let season = "SELECT of_song,season_id=md5($1)::uuid FROM account_items WHERE position_unit IS NOT NULL";
        let of = async |name: &str| {
            sqlx::query_as::<_, (bool, Option<bool>)>(season)
                .bind(name)
                .fetch_one(&pool)
                .await
        };
        assert_eq!(of("one").await?, (false, Some(true)));
        sqlx::raw_sql(
            "UPDATE entities SET parent_id=md5('two')::uuid WHERE id=md5('episode')::uuid",
        )
        .execute(&pool)
        .await?;
        assert_eq!(of("two").await?, (false, Some(true)));
        sqlx::raw_sql(
            "UPDATE account_items SET entity_id=md5('film')::uuid WHERE position_unit IS NOT NULL",
        )
        .execute(&pool)
        .await?;
        assert_eq!(of("two").await?, (false, None));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_season_knows_its_episodes_and_the_newest() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("season_counts_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','tv');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('show','series',NULL),('one','season','show'),('two','season','show')) AS s(k,kind,parent);",
        )
        .execute(&pool)
        .await?;
        let counts = async || {
            sqlx::query_as::<_, (i32, i32)>(
                "SELECT max(episodes) FILTER (WHERE season_id=md5('one')::uuid),
                        max(episodes) FILTER (WHERE season_id=md5('two')::uuid) FROM season_counts",
            )
            .fetch_one(&pool)
            .await
        };
        // The kept rows are what counting says, after every kind of change.
        let wrong = "SELECT count(*) FROM entities s LEFT JOIN season_counts c ON c.season_id=s.id
             CROSS JOIN LATERAL (SELECT count(*) AS episodes,max(added_at) AS newest_at FROM entities e
                 WHERE e.parent_id=s.id AND e.kind='episode' AND e.available) n
             WHERE s.kind='season'
               AND (c.episodes,c.newest_at) IS DISTINCT FROM (n.episodes::int,n.newest_at)";
        assert_eq!(counts().await?, (0, 0));
        for (change, expected) in [
            (
                "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id,added_at)
                   SELECT md5('e'||n)::uuid,md5('l')::uuid,'e'||n,'e','e','e','episode',
                          md5(CASE WHEN n>6 THEN 'two' ELSE 'one' END)::uuid,'2026-01-01'::date+n
                   FROM generate_series(1,8) n",
                (6, 2),
            ),
            (
                "UPDATE entities SET added_at='2026-03-01' WHERE id=md5('e2')::uuid",
                (6, 2),
            ),
            (
                "UPDATE entities SET available=false WHERE id IN (md5('e2')::uuid,md5('e8')::uuid)",
                (5, 1),
            ),
            (
                "UPDATE entities SET parent_id=md5('two')::uuid WHERE id=md5('e1')::uuid",
                (4, 2),
            ),
            (
                "DELETE FROM entities WHERE id IN (md5('e6')::uuid,md5('e7')::uuid)",
                (3, 1),
            ),
            ("UPDATE entities SET available=true", (4, 2)),
        ] {
            sqlx::raw_sql(change).execute(&pool).await?;
            assert_eq!(counts().await?, expected, "{change}");
            let wrong: i64 = sqlx::query_scalar(wrong).fetch_one(&pool).await?;
            assert_eq!(wrong, 0, "{change}");
        }
        // Two scans that add to one season at the same time count both.
        let (mut a, mut b) = (pool.begin().await?, pool.begin().await?);
        let add = |key: &'static str| {
            sqlx::query(
                "INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind,parent_id)
                 VALUES (md5('l')::uuid,$1,'e','e','e','episode',md5('one')::uuid)",
            )
            .bind(key)
        };
        add("a").execute(&mut *a).await?;
        let second = tokio::spawn(async move {
            add("b").execute(&mut *b).await?;
            b.commit().await
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        a.commit().await?;
        second.await??;
        assert_eq!(counts().await?, (6, 2));
        sqlx::raw_sql("DELETE FROM entities WHERE kind='series'")
            .execute(&pool)
            .await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM season_counts")
                .fetch_one(&pool)
                .await?,
            0
        );
        Ok(())
    }
}
