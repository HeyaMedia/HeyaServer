use super::*;

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scope {
    Series,
    Season,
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

pub(super) async fn select(
    pool: &PgPool,
    user: Uuid,
    item: Uuid,
    intent: Intent,
    context: Option<Context>,
) -> Result<Selection> {
    let (kind, season, series, number) = sqlx::query_as::<_, (String,Option<Uuid>,Option<Uuid>,Option<i32>)>(
        "SELECT i.kind,s.id,r.id,ts.season_number FROM entities i JOIN library_access a ON a.library_id=i.library_id
         JOIN libraries l ON l.id=i.library_id AND l.removed_at IS NULL
         LEFT JOIN entities s ON s.id=i.parent_id AND s.kind='season' AND s.available AND s.library_id=i.library_id
         LEFT JOIN tv_seasons ts ON ts.id=s.id
         LEFT JOIN entities r ON r.id=s.parent_id AND r.kind='series' AND r.available AND r.library_id=i.library_id
         WHERE i.available AND i.id=$1 AND a.account_id=$2")
        .bind(item).bind(user).fetch_one(pool).await?;
    if kind == "movie" {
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
    // `grouped` names the first episode of each shared file. A shuffled order
    // holds only that episode, so that the file plays once.
    let (chosen, following, preceding) =
        sqlx::query_as::<_, (Uuid, Option<Uuid>, Option<Uuid>)>(concat!(
            "WITH viewer AS (SELECT $1::uuid account_id),
         roots AS (SELECT e.id,e.library_id,e.kind FROM entities e
           JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
           JOIN library_access a ON a.library_id=e.library_id
           WHERE a.account_id=$1 AND e.id=$2 AND e.available), ",
            include_str!("../../client/episode_progress.sql"),
            ", grouped AS (
             SELECT m.root,m.id,(array_agg(o.id ORDER BY o.season,o.number,o.id))[1] AS first
             FROM ordered_members m
             JOIN entity_files a ON a.entity_id=m.id
             JOIN entity_files b ON b.file_id=a.file_id AND b.library_id=a.library_id
             JOIN ordered_members o ON o.id=b.entity_id AND o.root=m.root
             GROUP BY m.root,m.id
         ), playable AS (
             SELECT DISTINCT m.id FROM ordered_members m
             JOIN roots r ON r.id=m.root
             JOIN entity_files link ON link.entity_id=m.id
             JOIN library_files f ON f.id=link.file_id AND f.status='ok' AND f.class='primary'
             JOIN library_paths path ON path.id=f.library_path_id AND path.library_id=r.library_id
         ), sequence AS (
             SELECT m.root,m.id,coalesce(g.first,m.id) AS first,p.id IS NOT NULL AS playable,
                 CASE WHEN $5::bigint IS NULL THEN 0
                     ELSE hashtextextended(coalesce(g.first,m.id)::text,$5) END AS mix,
                 CASE WHEN $5::bigint IS NULL THEN m.season ELSE 0 END AS season,
                 CASE WHEN $5::bigint IS NULL THEN m.number ELSE 0 END AS number,
                 CASE WHEN $5::bigint IS NULL THEN m.id ELSE coalesce(g.first,m.id) END AS tie
             FROM ordered_members m
             LEFT JOIN grouped g ON g.root=m.root AND g.id=m.id
             LEFT JOIN playable p ON p.id=m.id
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
          FROM sequence m JOIN episode_summary s USING(root)
          WHERE ($3<>'episode' OR m.id=$4) AND ($3<>'resume' OR m.id=s.next_id)
            AND ($3<>'shuffled' OR m.id=m.first AND m.playable)
          ORDER BY m.mix,m.season,m.number,m.tie LIMIT 1"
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
