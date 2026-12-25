use super::*;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ContinueVisibility {
    pub(super) hidden: bool,
}

pub(super) async fn set_continue(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(value): Json<ContinueVisibility>,
) -> Result<StatusCode, ApiError> {
    // A visibility change does not add a play or move a title in history.
    let mut tx = pool.begin().await?;
    sqlx::query(concat!(
        "WITH target AS (
            SELECT b.id,CASE WHEN b.kind='series' THEN b.id ELSE s.parent_id END AS series
            FROM entities b JOIN library_access a USING(library_id)
            JOIN libraries l ON l.id=b.library_id AND l.removed_at IS NULL
            LEFT JOIN entities s ON b.kind='episode' AND s.kind='season' AND s.id=b.parent_id
            WHERE b.available AND b.id=$1 AND a.account_id=$2
              AND b.kind IN ('movie','episode','book','audiobook','series')",
        age_open!("b", "$2"),
        "FOR SHARE OF l
        ), affected AS (
            SELECT id FROM target
            UNION ALL SELECT e.id FROM target t JOIN entities s ON s.parent_id=t.series AND s.kind='season'
              JOIN entities e ON e.parent_id=s.id AND e.kind='episode' AND e.available
        )
        UPDATE entity_progress p SET continue_hidden=$3,
          shelf_changed_at=CASE WHEN p.continue_hidden IS DISTINCT FROM $3
                                THEN clock_timestamp() ELSE p.shelf_changed_at END
        WHERE p.account_id=$2 AND p.entity_id IN (SELECT id FROM affected) RETURNING p.entity_id"
    ))
    .bind(id)
    .bind(session.user)
    .bind(value.hidden)
    .fetch_one(&mut *tx)
    .await?;
    crate::http::events::notify_watch(&mut tx, session.user, id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CatalogWatched {
    pub(super) finished: bool,
    /// Limit an audiobook edit to this chapter.
    pub(super) chapter_id: Option<Uuid>,
}

pub(super) async fn watched(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(query): Query<progress::ReturnItem>,
    Json(value): Json<CatalogWatched>,
) -> Result<axum::response::Response, ApiError> {
    let audiobook = bulk::is_audiobook(&pool, session.user, id).await?;
    let change = if audiobook {
        reading::watched(&pool, session.user, id, value.finished, value.chapter_id).await?
    } else {
        if value.chapter_id.is_some() {
            return Err(invalid());
        }
        bulk::apply(
            &pool,
            session.user,
            id,
            bulk::Scope::Catalog,
            value.finished,
        )
        .await?
    };
    progress::response(&pool, session.user, id, query, Some(change)).await
}

#[derive(Deserialize, Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct PersonHit {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) photo: Option<String>,
    pub(super) titles: i64,
    /// The film or show of the libraries that the person is best known for, of
    /// those that the account may see.
    pub(super) known: Option<String>,
}

impl Page {
    pub(super) async fn person(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let id = f
            .person
            .as_deref()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(invalid)?;
        let mut keys: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT b.id FROM entities b WHERE b.available AND b.library_id=ANY($1){}
             AND EXISTS (SELECT FROM credits c WHERE c.entity_id=b.id AND c.person_id=$2)
             ORDER BY {} DESC NULLS LAST,b.id LIMIT 61 OFFSET $3",
            f.copies.age_condition("b"),
            "b.year",
        )))
        .bind(libs)
        .bind(Uuid::parse_str(id).map_err(|_| invalid())?)
        .bind(i64::from(f.offset))
        .fetch_all(pool)
        .await?;
        if keys.is_empty() {
            return Err(hidden());
        }
        if keys.len() > 60 {
            keys.pop();
            self.next_offset = Some(f.offset + 60);
        }
        self.put("results", keys);
        Ok(())
    }
}

// Shared links refer to catalog entities. Only map a link to a local title
// if this account can read it. Prefer one deterministic local copy.
pub(super) async fn resolve_related(
    pool: &PgPool,
    libs: &[Uuid],
    copies: &copies::Copies,
    details: &mut Value,
) -> Result<Vec<Uuid>, ApiError> {
    let mut ids = Vec::new();
    for field in ["related", "similar"] {
        let Some(links) = details.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        let candidates: Vec<_> = links
            .iter()
            .filter_map(|l| Uuid::parse_str(l["id"].as_str()?).ok())
            .take(60)
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let local: std::collections::HashMap<Uuid, Uuid> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT ON (m.provider_entity_key) m.provider_entity_key,b.id FROM entity_metadata m
             JOIN entities b ON b.id=m.entity_id
             WHERE m.provider_entity_key=ANY($1) AND b.available AND b.library_id=ANY($2) AND b.kind=ANY($3){}
             ORDER BY m.provider_entity_key,b.id",
            copies.age_condition("b")
        )))
        .bind(candidates)
        .bind(libs)
        .bind(if field == "similar" {
            vec!["artist"]
        } else {
            vec!["movie", "series"]
        })
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        for link in links.iter_mut() {
            if let Some(key) = link["id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .and_then(|id| local.get(&id))
            {
                link["owned"] = Value::String(key.to_string());
                if !ids.contains(key) {
                    ids.push(*key);
                }
            }
        }
        // A link also carries the name of its title, so one that the age
        // limit closes is left out whole.
        if field == "related" {
            let titles: Vec<_> = links.iter().map(named).collect();
            let mut back = copies.age().keeps_back(pool, &titles).await?.into_iter();
            links.retain_mut(|link| {
                let back = back.next() == Some(true);
                // The other IDs are for this check alone.
                if let Some(link) = link.as_object_mut() {
                    link.remove("refs");
                }
                link.get("owned").is_some() || !back
            });
        }
    }
    Ok(ids)
}
