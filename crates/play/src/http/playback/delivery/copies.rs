use super::*;
use ::server::http::client::unauthorized;
use axum::http::HeaderMap;

/// The same ticket, grant and file checks as the original file's route.
pub async fn serve(
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(key): Query<Key>,
    headers: HeaderMap,
) -> Result<Response> {
    if key.ticket.len() != 64 || !key.ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unauthorized());
    }
    let quiet: Option<bool> = sqlx::query_scalar(files::active_ticket!(
        "SELECT (a.max_streams IS NOT NULL OR p.outside) AND coalesce(p.last_read_at,p.created_at)<=clock_timestamp()-interval '60 seconds'",
        "AND p.id=$1 AND p.ticket_hash=$2 AND p.mode='direct'"
    ))
    .bind(id)
    .bind(account::digest(&key.ticket))
    .fetch_optional(&pool)
    .await?;
    let quiet = quiet.ok_or_else(hidden)?;
    super::recall(&pool, id).await?;
    super::check_direct_state(id, None)?;
    if quiet && !crate::rights::resume_stream(&pool, id).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "stream_limit"));
    }
    encoded::attached(&pool, id, &headers).await
}

#[derive(Deserialize)]
pub struct Copy {
    stream: u32,
    kbps: u32,
}

/// A copy for a client that keeps songs on its disk. The account token opens
/// it, as it opens the original.
pub async fn download(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(copy): Query<Copy>,
    headers: HeaderMap,
) -> Result<Response> {
    let source = super::source(&pool, &session, id).await?;
    if !crate::rights::download_allowed(&pool, &session.rights, id).await? {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "download_not_allowed"));
    }
    let most = session.rights.limits.max_music_kbps;
    if most.is_some_and(|most| copy.kbps > u32::try_from(most).unwrap_or_default()) {
        return Err(super::refused("quality_not_allowed"));
    }
    encoded::completed(id, &source.file.stamp, copy.stream, copy.kbps, &headers).await
}
