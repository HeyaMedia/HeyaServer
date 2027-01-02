use super::*;

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scope {
    Series,
    Season,
    /// One viewing order of a collection, across movies and series.
    Collection,
}

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "PlaybackContext")]
#[serde(deny_unknown_fields)]
pub(super) struct Context {
    pub kind: Scope,
    pub id: Uuid,
    /// The seed of a shuffled order. Absent in the normal order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shuffle: Option<u32>,
}

pub(super) struct Selection {
    pub item: Uuid,
    pub context: Option<Context>,
    pub following: Option<Uuid>,
    pub preceding: Option<Uuid>,
}

/// What comes before and after a movie or an episode in a viewing order. Only
/// what the account can play counts, and a file with several episodes once.
async fn ordered(pool: &PgPool, user: Uuid, item: Uuid, order: Context) -> Result<Selection> {
    let (following, preceding) = sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(concat!(
        "WITH held AS (
            SELECT i.position,i.first_episode,i.last_episode,e.id,e.kind
            FROM collection_slots i
            JOIN entity_metadata m ON m.provider_entity_key=i.record AND m.match_state='ready'
            JOIN entities e ON e.id=m.entity_id AND e.available
              AND e.kind=CASE i.kind WHEN 'show' THEN 'series' ELSE i.kind END
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
            WHERE i.category='viewing' AND i.view_order_id=$2",
        crate::rights::age_open!("e", "$1"),
        "
         ), members AS (
            SELECT position,0 AS season,0 AS episode,id FROM held WHERE kind='movie'
            UNION ALL
            SELECT h.position,n.season_number,t.episode_number,v.id FROM held h
            JOIN entities c ON c.id=h.id AND h.kind='season' OR c.parent_id=h.id AND h.kind='series'
            JOIN entity_specs n ON n.kind='season' AND n.id=c.id AND (h.kind='season' OR n.season_number<>0)
            JOIN entities v ON v.parent_id=c.id AND v.kind='episode' AND v.available
            JOIN entity_specs t ON t.kind='episode' AND t.id=v.id
              AND t.episode_number>=coalesce(h.first_episode,t.episode_number)
              AND t.episode_number<=coalesce(h.last_episode,t.episode_number)
         ), playable AS (
            SELECT DISTINCT ON (position,season,episode) m.* FROM members m
            WHERE m.id=$3 OR EXISTS(SELECT FROM entity_files k
                JOIN library_files f ON f.id=k.file_id AND f.status='ok' AND f.class='primary'
                WHERE k.entity_id=m.id)
            ORDER BY position,season,episode,m.id<>$3,m.id
         ), here AS (
            SELECT position,season,episode FROM playable WHERE id=$3
            ORDER BY position,season,episode LIMIT 1
         ), others AS (
            SELECT p.* FROM playable p WHERE p.id<>$3 AND NOT EXISTS(
                SELECT FROM entity_files a JOIN entity_files b ON b.file_id=a.file_id
                WHERE a.entity_id=$3 AND b.entity_id=p.id)
         )
         SELECT (SELECT o.id FROM others o
                 WHERE (o.position,o.season,o.episode)>(h.position,h.season,h.episode)
                 ORDER BY o.position,o.season,o.episode LIMIT 1),
                (SELECT o.id FROM others o
                 WHERE (o.position,o.season,o.episode)<(h.position,h.season,h.episode)
                 ORDER BY o.position DESC,o.season DESC,o.episode DESC LIMIT 1)
         FROM here h"
    ))
    .bind(user)
    .bind(order.id)
    .bind(item)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    Ok(Selection {
        item,
        context: Some(order),
        following,
        preceding,
    })
}

pub(super) async fn select(
    pool: &PgPool,
    user: Uuid,
    item: Uuid,
    intent: Intent,
    context: Option<Context>,
) -> Result<Selection> {
    let (kind, season, series, number) = sqlx::query_as::<_, (String,Option<Uuid>,Option<Uuid>,Option<i32>)>(concat!(
        "SELECT i.kind,s.id,r.id,ts.season_number FROM entities i JOIN library_access a ON a.library_id=i.library_id
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         LEFT JOIN entities s ON s.id=i.parent_id AND s.kind='season' AND s.available AND s.library_id=i.library_id
         LEFT JOIN entity_specs ts ON ts.kind='season' AND ts.id=s.id
         LEFT JOIN entities r ON r.id=s.parent_id AND r.kind='series' AND r.available AND r.library_id=i.library_id
         WHERE i.available AND i.id=$1 AND a.account_id=$2",
        crate::rights::age_open!("i", "$2")
    ))
        .bind(item).bind(user).fetch_one(pool).await?;
    if let Some(order) = context.filter(|c| c.kind == Scope::Collection) {
        if !matches!(kind.as_str(), "movie" | "episode")
            || intent == Intent::Random
            || order.shuffle.is_some()
        {
            return Err(bad("invalid_context"));
        }
        return ordered(pool, user, item, order).await;
    }
    if matches!(kind.as_str(), "movie" | "music_video") {
        if context.is_some() || matches!(intent, Intent::Episode | Intent::Random) {
            return Err(bad("invalid_context"));
        }
        return Ok(Selection {
            item,
            context: None,
            following: None,
            preceding: None,
        });
    }
    let mut root = match kind.as_str() {
        "series" => Context {
            kind: Scope::Series,
            id: item,
            shuffle: None,
        },
        "season" => Context {
            kind: Scope::Season,
            id: item,
            shuffle: None,
        },
        "episode" => {
            let season = season.ok_or_else(hidden)?;
            let series = series.ok_or_else(hidden)?;
            if let Some(ctx) = context {
                if ctx.id
                    != match ctx.kind {
                        Scope::Series => series,
                        Scope::Season => season,
                        // Handled above.
                        Scope::Collection => return Err(hidden()),
                    }
                {
                    return Err(hidden());
                }
                // A specifically selected special belongs to its own sequence.
                if number == Some(0) {
                    Context {
                        kind: Scope::Season,
                        id: season,
                        shuffle: None,
                    }
                } else {
                    ctx
                }
            } else if number == Some(0) {
                Context {
                    kind: Scope::Season,
                    id: season,
                    shuffle: None,
                }
            } else {
                Context {
                    kind: Scope::Series,
                    id: series,
                    shuffle: None,
                }
            }
        }
        _ => return Err(bad("not_playable")),
    };
    if context.is_some_and(|c| kind != "episode" && (c.id != root.id || c.kind != root.kind)) {
        return Err(hidden());
    }
    if intent == Intent::Episode && kind != "episode"
        || intent == Intent::Random && kind == "episode"
    {
        return Err(bad("invalid_context"));
    }
    // A shuffled order is a function of its seed, so that the session keeps only
    // the seed. A new random start draws one.
    root.shuffle = context
        .and_then(|c| c.shuffle)
        .or_else(|| (intent == Intent::Random).then(|| Uuid::new_v4().as_u128() as u32));
    // Use the exact membership and ranking of Continue, including its
    // treatment of season zero. The successor follows the physical order, or the
    // shuffled one.
    let mode = if kind == "episode" {
        "episode"
    } else {
        match intent {
            Intent::Start | Intent::Random if root.shuffle.is_some() => "shuffled",
            Intent::Start => "start",
            _ => "resume",
        }
    };
    // `first` is the first episode of a shared file. A shuffled order holds only
    // that episode, so that the file plays once. PostgreSQL expects one episode
    // here where a show has hundreds, so nothing is joined to the episodes: each
    // step goes over them once.
    let (chosen, following, preceding) =
        sqlx::query_as::<_, (Uuid, Option<Uuid>, Option<Uuid>)>(concat!(
            "WITH viewer AS (SELECT $1::uuid account_id),
         roots AS (SELECT e.id,e.library_id,e.kind FROM entities e
           JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
           JOIN library_access a ON a.library_id=e.library_id
           WHERE a.account_id=$1 AND e.id=$2 AND e.available",
            crate::rights::age_open!("e", "$1"),
            "), ",
            include_str!("../../client/episode_progress.sql"),
            ", ",
            include_str!("../../client/episode_order.sql"),
            ", linked AS MATERIALIZED (
             SELECT m.root,m.id,m.season,m.number,f.file_id,f.library_id,f.playable
             FROM ordered_members m
             LEFT JOIN LATERAL (
                 SELECT link.file_id,link.library_id,EXISTS(
                     SELECT FROM library_files file
                     JOIN library_paths path ON path.id=file.library_path_id
                     WHERE file.id=link.file_id AND file.status='ok' AND file.class='primary'
                       AND path.library_id=(SELECT r.library_id FROM roots r WHERE r.id=m.root)
                 ) AS playable
                 FROM entity_files link WHERE link.entity_id=m.id OFFSET 0
             ) f ON true
         ), shared AS (
             SELECT l.root,l.id,l.season,l.number,l.playable,
                 CASE WHEN l.file_id IS NULL THEN l.id ELSE first_value(l.id) OVER file END AS first,
                 first_value(l.season) OVER file AS first_season,
                 first_value(l.number) OVER file AS first_number
             FROM linked l
             WINDOW file AS (PARTITION BY l.root,l.file_id,l.library_id ORDER BY l.season,l.number,l.id)
         ), whole AS (
             SELECT s.root,s.id,s.season,s.number,coalesce(bool_or(s.playable),false) AS playable,
                 (array_agg(s.first ORDER BY s.first_season,s.first_number,s.first))[1] AS first
             FROM shared s GROUP BY s.root,s.id,s.season,s.number
         ), sequence AS MATERIALIZED (
             SELECT m.root,m.id,m.first,m.playable,
                 CASE WHEN $5::bigint IS NULL THEN 0
                     ELSE hashtextextended(m.first::text,$5) END AS mix,
                 CASE WHEN $5::bigint IS NULL THEN m.season ELSE 0 END AS season,
                 CASE WHEN $5::bigint IS NULL THEN m.number ELSE 0 END AS number,
                 CASE WHEN $5::bigint IS NULL THEN m.id ELSE m.first END AS tie
             FROM whole m
         ), chosen AS MATERIALIZED (
             SELECT m.* FROM sequence m JOIN episode_summary s USING(root)
             WHERE ($3<>'episode' OR m.id=$4) AND ($3<>'resume' OR m.id=s.next_id)
               AND ($3<>'shuffled' OR m.id=m.first AND m.playable)
             ORDER BY m.mix,m.season,m.number,m.tie LIMIT 1
         )
         SELECT m.id,
             (SELECT n.id FROM sequence n
              WHERE n.root=m.root AND n.first<>m.first
                AND (n.mix,n.season,n.number,n.tie)>(m.mix,m.season,m.number,m.tie)
                AND ($5::bigint IS NULL OR n.id=n.first AND n.playable)
              ORDER BY n.mix,n.season,n.number,n.tie LIMIT 1),
             (SELECT n.first FROM sequence n
              WHERE n.root=m.root AND n.first<>m.first
                AND (n.mix,n.season,n.number,n.tie)<(m.mix,m.season,m.number,m.tie)
                AND n.playable AND ($5::bigint IS NULL OR n.id=n.first)
              ORDER BY n.mix DESC,n.season DESC,n.number DESC,n.tie DESC LIMIT 1)
          FROM chosen m"
        ))
        .bind(user)
        .bind(root.id)
        .bind(mode)
        .bind(item)
        .bind(root.shuffle.map(i64::from))
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| bad("missing_source"))?;
    Ok(Selection {
        item: chosen,
        context: Some(root),
        following,
        preceding,
    })
}
