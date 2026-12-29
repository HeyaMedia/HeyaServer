//! Account-owned progress changes and the existing Continue Watching decision.
use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::catalog::DELTA_LIMIT;

#[derive(Serialize, sqlx::FromRow)]
pub(super) struct Change {
    id: Uuid,
    library_id: Uuid,
    kind: String,
    position: Option<i64>,
    finished: bool,
    continue_hidden: bool,
    #[serde(skip)]
    version: Option<String>,
}

#[derive(Serialize)]
pub(super) struct UpNext {
    series_id: Uuid,
    episode_id: Option<Uuid>,
}

#[derive(Default)]
pub(super) struct Changes {
    pub rows: Vec<Change>,
    pub up_next: Vec<UpNext>,
    pub overflow: bool,
}

pub(super) async fn changes(
    conn: &mut PgConnection,
    account: Uuid,
    libraries: &[Uuid],
    since: DateTime<Utc>,
    hints: BTreeSet<Uuid>,
    seen: &mut HashMap<Uuid, String>,
) -> sqlx::Result<Changes> {
    let hints: Vec<_> = hints.into_iter().collect();
    let rows: Vec<Change> = sqlx::query_as(
        "WITH changed AS MATERIALIZED (
             (SELECT p.entity_id FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.updated_at >= $3
               ORDER BY p.updated_at DESC,p.entity_id DESC LIMIT $5)
             UNION
             (SELECT p.entity_id FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.shelf_changed_at >= $3
               ORDER BY p.shelf_changed_at DESC,p.entity_id DESC LIMIT $5)
         ), visible AS (
             SELECT i.id,i.library_id,i.kind,CASE WHEN NOT p.position_unknown THEN p.position END AS position,
                    coalesce(p.finished,false) AS finished,
                    coalesce(p.continue_hidden,false) AS continue_hidden,p.xmin::text AS version
             FROM entities i JOIN (SELECT entity_id FROM changed UNION SELECT unnest($4::uuid[])) ids
                  ON ids.entity_id=i.id
             LEFT JOIN account_items p ON p.position_unit IS NOT NULL AND p.entity_id=i.id AND p.account_id=$1
             WHERE i.available AND i.library_id=ANY($2)
               AND coalesce(i.min_age,(SELECT age_unrated($1)))<=(SELECT age_ceiling($1))
         ) SELECT * FROM visible ORDER BY id",
    )
    .bind(account).bind(libraries).bind(since).bind(&hints).bind(DELTA_LIMIT as i64 + 1)
    .fetch_all(&mut *conn).await?;
    let mut next_seen = HashMap::with_capacity(rows.len());
    let mut changed = Vec::new();
    for row in rows {
        let same_version = row
            .version
            .as_ref()
            .is_some_and(|version| seen.get(&row.id) == Some(version));
        if let Some(version) = &row.version {
            next_seen.insert(row.id, version.clone());
        }
        if !same_version || hints.binary_search(&row.id).is_ok() {
            changed.push(row);
        }
    }
    *seen = next_seen;
    // Any clipped candidate page can hide additional progress, even in a different grant.
    let clipped: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.updated_at >= $2
                        ORDER BY p.updated_at DESC,p.entity_id DESC OFFSET $3 LIMIT 1)
             OR EXISTS (SELECT FROM account_items p WHERE p.position_unit IS NOT NULL AND p.account_id=$1 AND p.shelf_changed_at >= $2
                        ORDER BY p.shelf_changed_at DESC,p.entity_id DESC OFFSET $3 LIMIT 1)",
    ).bind(account).bind(since).bind(DELTA_LIMIT as i64).fetch_one(&mut *conn).await?;
    let mut overflow = changed.len() > DELTA_LIMIT || clipped;
    if overflow {
        // A bulk edit can exceed the detail limit. Still report the outcome for its known root.
        changed.retain(|row| hints.binary_search(&row.id).is_ok());
    }
    let ids: Vec<_> = changed
        .iter()
        .filter(|row| matches!(row.kind.as_str(), "series" | "season" | "episode"))
        .map(|row| row.id)
        .collect();
    let mut up_next = Vec::new();
    if !ids.is_empty() {
        let outcomes: Vec<(Option<Uuid>, Option<Uuid>, bool)> = sqlx::query_as(concat!(
            "WITH viewer AS (SELECT $1::uuid AS account_id),
             affected AS MATERIALIZED (
                 SELECT DISTINCT r.id,r.library_id,r.kind FROM entities item
                 LEFT JOIN entities season ON item.kind='episode' AND season.id=item.parent_id
                     AND season.kind='season' AND season.library_id=item.library_id AND season.available
                 JOIN entities r ON r.id=CASE item.kind WHEN 'series' THEN item.id
                     WHEN 'season' THEN item.parent_id WHEN 'episode' THEN season.parent_id END
                     AND r.kind='series' AND r.library_id=item.library_id AND r.available
                 WHERE item.id=ANY($2) AND item.available AND r.library_id=ANY($3)
             ), size_check AS MATERIALIZED (
                 SELECT EXISTS (
                     SELECT FROM affected r
                     CROSS JOIN LATERAL (SELECT id FROM entities s WHERE s.parent_id=r.id
                         AND s.library_id=r.library_id AND s.kind='season' AND s.available OFFSET 0) s
                     CROSS JOIN LATERAL (SELECT id FROM entities e WHERE e.parent_id=s.id
                         AND e.library_id=r.library_id AND e.kind='episode' AND e.available OFFSET 0) e
                     OFFSET 4096 LIMIT 1
                 ) AS overflow
             ), roots AS (SELECT a.* FROM affected a WHERE NOT (SELECT overflow FROM size_check)), ",
            include_str!("../client/episode_progress.sql"),
            " SELECT r.id AS series_id,CASE WHEN g.watched<g.total AND g.shelf_time IS NOT NULL
                  AND NOT g.hidden THEN g.next_id END AS episode_id,false AS overflow
              FROM roots r LEFT JOIN episode_summary g ON g.root=r.id
              UNION ALL SELECT NULL,NULL,true FROM size_check WHERE overflow ORDER BY series_id"
        )).bind(account).bind(ids).bind(libraries).fetch_all(&mut *conn).await?;
        for (series_id, episode_id, too_large) in outcomes {
            overflow |= too_large;
            if let Some(series_id) = series_id {
                up_next.push(UpNext {
                    series_id,
                    episode_id,
                });
            }
        }
    }
    changed.retain(|row| !matches!(row.kind.as_str(), "series" | "season"));
    Ok(Changes {
        rows: changed,
        up_next,
        overflow,
    })
}
