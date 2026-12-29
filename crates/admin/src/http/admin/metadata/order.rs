//! Whether a series shows the numbers of TheXEM or those of its files.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "SeriesOrderChoice")]
enum Choice {
    /// TheXEM's order where it has one for the series.
    Automatic,
    /// The numbers that the files have.
    Files,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SeriesEpisodeOrder")]
struct Order {
    order: Choice,
    /// The series now shows another order than its files.
    reordered: bool,
}

#[derive(Deserialize, JsonSchema)]
struct SeriesPath {
    series_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "SetSeriesEpisodeOrder")]
struct Set {
    order: Choice,
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/series/{series_id}/episode-order",
        get_with(read, |op| {
            admin(op, "adminSeriesEpisodeOrder")
                .summary("View the episode order of a series")
                .response::<200, Json<Order>>()
                .response::<404, Json<Problem>>()
        })
        .put_with(set, |op| {
            admin(op, "adminSetSeriesEpisodeOrder")
                .summary("Choose the episode order of a series")
                .description("The files and their history stay with the episodes. The order changes when the series is next processed.")
                .response::<204, ()>()
                .response::<404, Json<Problem>>()
        }),
    )
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Path(SeriesPath { series_id: id }): Path<SeriesPath>,
) -> Result<Json<Order>> {
    let (by_files, reordered): (bool, bool) = sqlx::query_as(
        "SELECT s.order_choice IS NOT NULL,s.episode_order IS NOT NULL
         FROM entity_specs s JOIN entities e ON s.kind='series' AND e.id=s.id WHERE s.id=$1 AND e.available",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(hidden)?;
    let order = if by_files {
        Choice::Files
    } else {
        Choice::Automatic
    };
    Ok(Json(Order { order, reordered }))
}

async fn set(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(SeriesPath { series_id: id }): Path<SeriesPath>,
    Json(input): Json<Set>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    let choice = (input.order == Choice::Files).then_some("files");
    let changed: Option<bool> = sqlx::query_scalar(
        "UPDATE entity_specs s SET order_choice=$2 FROM entity_specs old, entities e
         WHERE s.kind='series' AND old.kind='series' AND s.id=$1 AND old.id=s.id AND e.id=s.id AND e.available
         RETURNING old.order_choice IS DISTINCT FROM $2",
    )
    .bind(id)
    .bind(choice)
    .fetch_optional(&mut *tx)
    .await?;
    if changed.ok_or_else(hidden)? {
        queue_hierarchy(&mut tx, vec![id]).await?;
        audit(&mut tx, &actor, "metadata.episode_order", id).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
