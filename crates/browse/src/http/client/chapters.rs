use super::*;
use ::server::http::client::reading::{Chapter, chapters_for};

#[derive(Deserialize, JsonSchema)]
pub struct ChapterQuery {
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
pub struct ChapterPage {
    items: Vec<Chapter>,
    total: usize,
    next_offset: Option<usize>,
}

pub async fn chapters(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<ChapterQuery>,
) -> Result<Json<ChapterPage>, ApiError> {
    let mut chapters = chapters_for(&pool, session.user, id).await?;
    let total = chapters.len();
    let offset = query.offset.unwrap_or_default().min(total);
    let end = (offset + query.limit.unwrap_or(50).clamp(1, 200)).min(total);
    Ok(Json(ChapterPage {
        items: chapters.drain(offset..end).collect(),
        total,
        next_offset: (end < total).then_some(end),
    }))
}
