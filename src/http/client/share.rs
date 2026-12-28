//! The address at which somebody without an account can see and hear what a
//! song is. The page is at heya.media and is made from its own record, so the
//! link tells nothing about this server or about who shared it.
use super::*;

const PAGE: &str = "https://heya.media/share/";

#[derive(Serialize, JsonSchema)]
pub(super) struct ShareLink {
    /// Null when the item has no match at heya.media, so there is nothing to show.
    url: Option<String>,
}

pub(super) async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<ShareLink>, ApiError> {
    let record: Option<Uuid> = sqlx::query_scalar(
        "SELECT m.provider_entity_key
         FROM entities t
         JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$2
         JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
         LEFT JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
         WHERE t.id=$1 AND t.kind IN ('track','album','artist')",
    )
    .bind(id)
    .bind(session.user)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))?;
    Ok(Json(ShareLink {
        url: record.map(|record| format!("{PAGE}{record}")),
    }))
}
