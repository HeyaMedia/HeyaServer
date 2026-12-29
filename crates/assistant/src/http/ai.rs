use ::server::http::ai::*;
use heya_browse::http::tools::Library;
mod titles;
mod tonight;
use sqlx::PgPool;

pub fn routes() -> aide::axum::ApiRouter<PgPool> {
    account::routes()
        .merge(assistant::routes::<Library>())
        .merge(host::routes::<Library>())
        .merge(pictures::routes())
        .merge(recap::routes())
        .merge(titles::routes())
        .merge(tonight::routes())
}
