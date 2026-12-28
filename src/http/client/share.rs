//! The address at which somebody without an account can see and hear what a
//! title is. The page is at heya.media and is made from its own record, so the
//! link tells nothing about this server or about who shared it.
use super::*;

const PAGE: &str = "https://heya.media/share/";

#[derive(Serialize, JsonSchema)]
pub(super) struct ShareLink {
    /// Null when the item has no match at heya.media, so there is nothing to show.
    url: Option<String>,
    /// The item itself, then what it belongs to: a song its album and each of
    /// its artists, an album its artists, an episode its season and series.
    links: Vec<Shared>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Shared {
    kind: String,
    title: String,
    /// Null when heya.media does not know it.
    url: Option<String>,
}

fn page(record: Option<Uuid>) -> Option<String> {
    record.map(|record| format!("{PAGE}{record}"))
}

const FAMILY_SQL: &str = concat!(
    "WITH RECURSIVE up AS (
       SELECT t.id,t.parent_id,t.kind,coalesce(t.display_title,t.title) AS title,0 AS step
       FROM entities t
       JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$2
       JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
       WHERE t.id=$1 AND t.available",
    crate::rights::age_open!("t", "$2"),
    "UNION ALL
       SELECT p.id,p.parent_id,p.kind,coalesce(p.display_title,p.title),up.step+1
       FROM up JOIN entities p ON p.id=up.parent_id
       JOIN library_access g ON g.library_id=p.library_id AND g.account_id=$2
       JOIN libraries l ON l.id=p.library_id AND l.removed_at IS NULL
       WHERE up.step<3 AND p.available",
    crate::rights::age_open!("p", "$2"),
    ")
     SELECT up.kind,up.title,m.provider_entity_key FROM up
     LEFT JOIN entity_metadata m ON m.entity_id=up.id AND m.match_state='ready'
     WHERE up.kind IN ('track','album','artist','movie','series','season','episode')
     ORDER BY up.step"
);

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ShareLink>, ApiError> {
    let mut family: Vec<(String, String, Option<Uuid>)> = sqlx::query_as(FAMILY_SQL)
        .bind(id)
        .bind(session.user)
        .fetch_all(&pool)
        .await?;
    let Some((kind, _, record)) = family.first().cloned() else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    };
    if matches!(kind.as_str(), "track" | "album") {
        // The folder has one artist. The record names each.
        let artists: Vec<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT name,artist_record FROM artist_credits WHERE record=$1 ORDER BY position",
        )
        .bind(record)
        .fetch_all(&pool)
        .await?;
        if !artists.is_empty() {
            family.retain(|(kind, ..)| kind != "artist");
            for (name, artist) in artists {
                if artist.is_none() || family.iter().all(|(_, _, known)| *known != artist) {
                    family.push(("artist".into(), name, artist));
                }
            }
        }
    }
    let links = family.into_iter().map(|(kind, title, record)| Shared {
        kind,
        title,
        url: page(record),
    });
    Ok(Json(ShareLink {
        url: page(record),
        links: links.collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_query_enforces_availability_and_age_limits() {
        assert!(FAMILY_SQL.contains("t.available"));
        assert!(FAMILY_SQL.contains("p.available"));
        assert!(FAMILY_SQL.contains("t.min_age"));
        assert!(FAMILY_SQL.contains("p.min_age"));
        assert!(FAMILY_SQL.contains("age_ceiling($2)"));
    }
}
