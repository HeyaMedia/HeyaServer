//! Accept the chosen candidates of many items at once.

use super::{review::library_takes_choices, *};
use crate::metadata::review_candidates;

const MAX: usize = 200;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ItemChoice {
    id: Uuid,
    /// A candidate's `choice` from the review list.
    choice: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Choices {
    /// At most 200.
    choices: Vec<ItemChoice>,
    /// Names these choices for an undo. Calls of one action share it. The
    /// server makes one when it is left out.
    batch: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    /// Queued for matching.
    Selected,
    /// The item no longer waits for this choice. Read the list again.
    ReviewChanged,
    /// The library has no such item.
    NotFound,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ChoiceResult {
    id: Uuid,
    result: Outcome,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ChoiceResults {
    results: Vec<ChoiceResult>,
    /// Send this to the library's undo to take the choices back.
    undo: Uuid,
}

pub(super) async fn choose(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Choices>,
) -> Result<Json<ChoiceResults>> {
    if input.choices.len() > MAX {
        return Err(invalid());
    }
    library_takes_choices(&pool, id).await?;
    let batch = undo::batch(&pool, &actor, input.batch).await?;
    // Reading the candidates is the slow part, so several items share it.
    let checked: Vec<_> = stream::iter(input.choices)
        .map(|item| check(&pool, id, item))
        .buffered(8)
        .collect()
        .await;
    let mut results = Vec::with_capacity(checked.len());
    for (item, found) in checked {
        let result = match found {
            Ok(Some(receipt)) => apply(&pool, &actor, &item, receipt, batch).await,
            Ok(None) => Ok(Outcome::NotFound),
            Err(error) => Err(error),
        };
        results.push(ChoiceResult {
            id: item.id,
            // One item that fails must not stop the others.
            result: result.unwrap_or(Outcome::ReviewChanged),
        });
    }
    Ok(Json(ChoiceResults {
        results,
        undo: batch,
    }))
}

/// The lookup whose candidates hold the choice, or `None` for an item that the
/// library does not have.
async fn check(
    pool: &PgPool,
    library: Uuid,
    item: ItemChoice,
) -> (ItemChoice, Result<Option<Uuid>>) {
    let receipt = receipt(pool, library, &item).await;
    (item, receipt)
}

async fn receipt(pool: &PgPool, library: Uuid, item: &ItemChoice) -> Result<Option<Uuid>> {
    let found: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT CASE WHEN m.match_state='needs_review' THEN m.lookup_request_key END
         FROM entities e LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.id=$1 AND e.library_id=$2 AND e.available",
    )
    .bind(item.id)
    .bind(library)
    .fetch_optional(pool)
    .await?;
    let Some(receipt) = found else {
        return Ok(None);
    };
    let receipt = receipt.ok_or_else(|| conflict("review_changed"))?;
    let hits = review_candidates(pool, item.id)
        .await
        .map_err(ApiError::unavailable)?;
    if !hits
        .iter()
        .any(|hit| hit.candidate.or(hit.id) == Some(item.choice))
    {
        return Err(conflict("review_changed"));
    }
    Ok(Some(receipt))
}

async fn apply(
    pool: &PgPool,
    actor: &Admin,
    item: &ItemChoice,
    receipt: Uuid,
    batch: Uuid,
) -> Result<Outcome> {
    let mut tx = pool.begin().await?;
    let current: Option<Uuid> = sqlx::query_scalar(
        "SELECT lookup_request_key FROM entity_metadata
         WHERE entity_id=$1 AND match_state='needs_review' FOR UPDATE",
    )
    .bind(item.id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if current != Some(receipt) {
        return Ok(Outcome::ReviewChanged);
    }
    undo::remember(&mut tx, batch, Some(actor.0.user), item.id, item.choice).await?;
    if !select_in(&mut tx, &item.id.to_string(), item.choice).await? {
        return Ok(Outcome::ReviewChanged);
    }
    audit(&mut tx, actor, "metadata.selected", item.id).await?;
    tx.commit().await?;
    Ok(Outcome::Selected)
}
