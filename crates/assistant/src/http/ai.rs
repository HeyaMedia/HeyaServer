use ::server::http::ai::*;
mod titles;
mod tonight;
use sqlx::PgPool;

pub fn routes() -> aide::axum::ApiRouter<PgPool> {
    account::routes()
        .merge(assistant::routes())
        .merge(host::routes())
        .merge(pictures::routes())
        .merge(recap::routes())
        .merge(titles::routes())
        .merge(tonight::routes())
}
