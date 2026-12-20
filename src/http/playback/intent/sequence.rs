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
}

pub(super) struct Selection {
    pub item: Uuid,
    pub context: Option<Context>,
    pub following: Option<Uuid>,
}

pub(super) async fn select(
    pool: &PgPool,
    user: Uuid,
    item: Uuid,
    intent: Intent,
    context: Option<Context>,
) -> Result<Selection> {
    let (kind, season, series, number) = sqlx::query_as::<_, (String,Option<Uuid>,Option<Uuid>,Option<i32>)>(
        "SELECT i.kind,s.id,r.id,s.number FROM media_item i JOIN library_access a USING(library_id)
         LEFT JOIN media_item s ON s.id=i.parent_id AND s.kind='season' AND s.available AND s.library_id=i.library_id
         LEFT JOIN media_item r ON r.id=s.parent_id AND r.kind IN ('tv','anime') AND r.available AND r.library_id=i.library_id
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
        });
    }
    let root = match kind.as_str() {
        "tv" | "anime" => Context {
            kind: Scope::Series,
            id: item,
        },
        "season" => Context {
            kind: Scope::Season,
            id: item,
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
                    }
                } else {
                    ctx
                }
            } else if number == Some(0) {
                Context {
                    kind: Scope::Season,
                    id: season,
                }
            } else {
                Context {
                    kind: Scope::Series,
                    id: series,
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
    // Use the exact membership and ranking of Continue, including its
    // treatment of season zero. The successor follows the physical order.
    let mode = if kind == "episode" {
        "episode"
    } else {
        match intent {
            Intent::Start => "start",
            Intent::Random => "random",
            _ => "resume",
        }
    };
    let (chosen, following) = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(concat!(
        "WITH viewer AS (SELECT $1::uuid account_id),
         roots AS (SELECT b.id,b.library_id,b.kind FROM browse_item b
           JOIN library_access a USING(library_id) WHERE a.account_id=$1 AND b.id=$2), ",
        include_str!("../../client/episode_progress.sql"),
        " SELECT m.id,m.following FROM ordered_members m JOIN episode_summary s USING(root)
          WHERE ($3<>'episode' OR m.id=$4) AND ($3<>'resume' OR m.id=s.next_id)
            AND ($3<>'random' OR EXISTS (
                SELECT FROM media_source src JOIN library_file f ON f.id=src.file_id
                WHERE src.item_id=m.id AND f.missing_since IS NULL AND NOT f.retired
                 AND NOT (f.probe ? 'error') AND f.probe->>'encrypted' IS DISTINCT FROM 'true'))
          ORDER BY CASE WHEN $3='random' THEN random() END,m.season,m.number,m.id LIMIT 1"
    ))
    .bind(user)
    .bind(root.id)
    .bind(mode)
    .bind(item)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| bad("missing_source"))?;
    Ok(Selection {
        item: chosen,
        context: Some(root),
        following,
    })
}
