//! Takes back accepted matches. [`remember`] stores the rows that a choice can
//! change, in the choice's own transaction. An undo restores them, unless
//! something else changed the item since.

use super::*;
use sqlx::{PgConnection, Postgres, Transaction};

/// Items that one call takes back.
const MAX: i64 = 1000;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/libraries/{id}/review/undo",
        post_with(undo, |op| {
            admin(op, "adminUndoReview")
                .summary("Take back accepted matches")
                .response::<200, Json<Undone>>()
        }),
    )
}

/// The batch of one call: the one that was asked for, or a new one.
pub(super) async fn batch(pool: &PgPool, actor: &Admin, asked: Option<Uuid>) -> Result<Uuid> {
    let Some(batch) = asked else {
        return Ok(Uuid::now_v7());
    };
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM metadata_undo
             WHERE batch_id=$1 AND account_id IS DISTINCT FROM $2)",
    )
    .bind(batch)
    .bind(actor.0.user)
    .fetch_one(pool)
    .await?;
    if taken {
        return Err(conflict("undo_taken"));
    }
    Ok(batch)
}

/// Keep what a choice can change, before the choice is written: the item, what
/// hangs below it, the artist of an album and the albums of an artist. Rows
/// that are matched already stay as they are, so only the item itself and
/// unmatched ones are kept.
pub(crate) async fn remember(
    conn: &mut PgConnection,
    batch: Uuid,
    account: Option<Uuid>,
    item: Uuid,
    choice: Uuid,
) -> Result<()> {
    keep(conn, batch, account, item, format!("select:{choice}")).await
}

/// The same before a matching rule writes its choice. A rule's choice is kept
/// apart from a person's: `rule:<id>`.
pub(crate) async fn remember_rule(
    conn: &mut PgConnection,
    batch: Uuid,
    item: Uuid,
    choice: Uuid,
) -> Result<()> {
    keep(conn, batch, None, item, format!("rule:{choice}")).await
}

/// Accept that no edition of an album's record has songs of these lengths, and
/// keep the way back. False when that is no question any more.
pub(super) async fn keep_edition(
    conn: &mut PgConnection,
    batch: Uuid,
    account: Option<Uuid>,
    album: Uuid,
) -> Result<bool> {
    let kept = sqlx::query(
        "UPDATE album_editions SET state='kept' WHERE album_id=$1 AND state='none_fits'",
    )
    .bind(album)
    .execute(&mut *conn)
    .await?;
    if kept.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO metadata_undo(batch_id,root_id,entity_id,account_id,choice_key,had_row)
         VALUES ($1,$2,$2,$3,'keep',true)",
    )
    .bind(batch)
    .bind(album)
    .bind(account)
    .execute(conn)
    .await?;
    Ok(true)
}

async fn keep(
    conn: &mut PgConnection,
    batch: Uuid,
    account: Option<Uuid>,
    item: Uuid,
    choice: String,
) -> Result<()> {
    sqlx::query(
        "WITH ids(id) AS (
             SELECT $3::uuid
             UNION SELECT id FROM entities WHERE parent_id=$3
             UNION SELECT g.id FROM entities c JOIN entities g ON g.parent_id=c.id
                 WHERE c.parent_id=$3
             UNION SELECT id FROM music_albums WHERE primary_artist_id=$3
             UNION SELECT primary_artist_id FROM music_albums
                 WHERE id=$3 AND primary_artist_id IS NOT NULL
         )
         INSERT INTO metadata_undo AS u (batch_id,root_id,entity_id,account_id,choice_key,had_row,
             match_state,provider_entity_key,language,refreshed_at,attempts,next_retry_at,
             last_error,review_choice_key,dismissed_fingerprint,document_key,lookup_request_key,
             refresh_request_key,evidence_fingerprint,review_group,review_group_key,no_year,year)
         SELECT $1,$3,ids.id,$2,$4,m.entity_id IS NOT NULL,
             m.match_state,m.provider_entity_key,m.language,m.refreshed_at,m.attempts,m.next_retry_at,
             m.last_error,m.review_choice_key,m.dismissed_fingerprint,m.document_key,
             m.lookup_request_key,m.refresh_request_key,m.evidence_fingerprint,m.review_group,
             m.review_group_key,e.year IS NULL,e.year
         FROM ids JOIN entities e ON e.id=ids.id
         LEFT JOIN entity_metadata m ON m.entity_id=ids.id
         WHERE ids.id=$3 OR m.match_state IS DISTINCT FROM 'ready'
         ON CONFLICT (batch_id,root_id,entity_id) DO UPDATE SET
             accepted_at=now(),undone_at=NULL,choice_key=excluded.choice_key,
             had_row=excluded.had_row,match_state=excluded.match_state,
             provider_entity_key=excluded.provider_entity_key,language=excluded.language,
             refreshed_at=excluded.refreshed_at,attempts=excluded.attempts,
             next_retry_at=excluded.next_retry_at,last_error=excluded.last_error,
             review_choice_key=excluded.review_choice_key,
             dismissed_fingerprint=excluded.dismissed_fingerprint,
             document_key=excluded.document_key,lookup_request_key=excluded.lookup_request_key,
             refresh_request_key=excluded.refresh_request_key,
             evidence_fingerprint=excluded.evidence_fingerprint,
             review_group=excluded.review_group,review_group_key=excluded.review_group_key,
             no_year=excluded.no_year,year=excluded.year
         WHERE u.undone_at IS NOT NULL",
    )
    .bind(batch)
    .bind(account)
    .bind(item)
    .bind(choice)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ReviewUndo")]
struct Undo {
    /// The `undo` that the accepting calls answered with.
    undo: Uuid,
    /// Take back only these items.
    items: Option<Vec<Uuid>>,
}

#[derive(Serialize, JsonSchema)]
struct Undone {
    /// Items that wait for a choice again, as they did before.
    restored: Vec<Uuid>,
    /// Items that stay as they are.
    kept: Vec<Kept>,
    /// Items that a further call takes back.
    remaining: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "NotUndone")]
struct Kept {
    id: Uuid,
    /// changed_since, edited_since, unavailable or already_undone.
    reason: String,
}

async fn undo(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id: library }): Path<Identity>,
    Json(input): Json<Undo>,
) -> Result<Json<Undone>> {
    if input.items.as_ref().is_some_and(|ids| ids.len() > 1000) {
        return Err(invalid());
    }
    let owner: Option<bool> = sqlx::query_scalar(
        "SELECT bool_and(u.account_id IS NULL OR u.account_id=$2)
         FROM metadata_undo u JOIN entities e ON e.id=u.root_id AND e.library_id=$3
         WHERE u.batch_id=$1",
    )
    .bind(input.undo)
    .bind(actor.0.user)
    .bind(library)
    .fetch_one(&pool)
    .await?;
    match owner {
        None => return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found")),
        Some(false) => return Err(conflict("undo_taken")),
        Some(true) => {}
    }
    // The chosen items, those of this call first.
    let roots: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT u.root_id,u.undone_at IS NOT NULL
         FROM metadata_undo u JOIN entities e ON e.id=u.root_id AND e.library_id=$2
         WHERE u.batch_id=$1 AND u.entity_id=u.root_id
           AND ($3::uuid[] IS NULL OR u.root_id=ANY($3))
         ORDER BY u.undone_at IS NOT NULL,u.root_id",
    )
    .bind(input.undo)
    .bind(library)
    .bind(&input.items)
    .fetch_all(&pool)
    .await?;
    let mut report = Undone {
        restored: Vec::new(),
        kept: Vec::new(),
        remaining: 0,
    };
    let open = roots.iter().filter(|(_, undone)| !undone).count() as i64;
    report.remaining = (open - MAX).max(0);
    // Without a list, only what is still open is reported.
    let asked = input.items.is_some();
    for (root, undone) in roots {
        if undone {
            if asked {
                report.kept.push(Kept {
                    id: root,
                    reason: "already_undone".into(),
                });
            }
            continue;
        }
        if report.restored.len() + report.kept.len() >= MAX as usize {
            continue;
        }
        let mut tx = pool.begin().await?;
        match take_back(&mut tx, input.undo, root).await? {
            None => {
                audit(&mut tx, &actor, "metadata.undone", root).await?;
                tx.commit().await?;
                report.restored.push(root);
            }
            Some(reason) => {
                // What changed stays changed, so this one is done with.
                if reason != "unavailable" {
                    finish(&mut tx, input.undo, root).await?;
                    tx.commit().await?;
                }
                report.kept.push(Kept {
                    id: root,
                    reason: reason.into(),
                });
            }
        }
    }
    Ok(Json(report))
}

async fn finish(tx: &mut Transaction<'_, Postgres>, batch: Uuid, root: Uuid) -> Result<()> {
    sqlx::query("UPDATE metadata_undo SET undone_at=now() WHERE batch_id=$1 AND root_id=$2")
        .bind(batch)
        .bind(root)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Put one chosen item and what its choice changed back, all or nothing. A
/// reason when the item stays as it is.
pub(super) async fn take_back(
    tx: &mut Transaction<'_, Postgres>,
    batch: Uuid,
    root: Uuid,
) -> Result<Option<&'static str>> {
    // The order in which a lookup job locks: library, entity, match row.
    let library = sqlx::query(
        "SELECT l.id FROM libraries l JOIN entities e ON e.library_id=l.id
         WHERE e.id=$1 AND l.removed_at IS NULL FOR SHARE OF l",
    )
    .bind(root)
    .fetch_optional(&mut **tx)
    .await?;
    if library.is_none() {
        return Ok(Some("unavailable"));
    }
    sqlx::query("SELECT id FROM entities WHERE id=$1 FOR UPDATE")
        .bind(root)
        .fetch_optional(&mut **tx)
        .await?;
    let kept: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM metadata_undo WHERE batch_id=$1 AND root_id=$2
             AND entity_id=$2 AND choice_key='keep' AND undone_at IS NULL)",
    )
    .bind(batch)
    .bind(root)
    .fetch_one(&mut **tx)
    .await?;
    if kept {
        // The match itself never changed.
        let asked = sqlx::query(
            "UPDATE album_editions SET state='none_fits' WHERE album_id=$1 AND state='kept'",
        )
        .bind(root)
        .execute(&mut **tx)
        .await?;
        if asked.rows_affected() == 0 {
            return Ok(Some("changed_since"));
        }
        finish(tx, batch, root).await?;
        return Ok(None);
    }
    // A choice keeps its key until another choice, a rejection or a failed
    // lookup takes it. The rules that choose from an album's list leave none,
    // so there the record says whether the choice still stands.
    let unchanged: Option<(bool, bool)> = sqlx::query_as(
        "SELECT (m.review_choice_key IS NOT DISTINCT FROM u.choice_key
                    OR m.review_choice_key IS NULL
                    AND m.provider_entity_key::text=split_part(u.choice_key,':',2))
                    AND coalesce(m.dismissed_fingerprint,'undone')='undone',
                m.match_state='ready' OR m.document_key IS NOT NULL
         FROM metadata_undo u JOIN entity_metadata m ON m.entity_id=u.entity_id
         WHERE u.batch_id=$1 AND u.root_id=$2 AND u.entity_id=$2 AND u.undone_at IS NULL
         FOR UPDATE OF m",
    )
    .bind(batch)
    .bind(root)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((true, published)) = unchanged else {
        return Ok(Some("changed_since"));
    };
    if edited(tx, batch, root, root).await? {
        return Ok(Some("edited_since"));
    }
    if published {
        crate::metadata::clear_match(tx, root)
            .await
            .map_err(ApiError::unavailable)?;
        sqlx::query("DELETE FROM album_editions WHERE album_id=$1")
            .bind(root)
            .execute(&mut **tx)
            .await?;
    }
    restore(tx, batch, root, root).await?;
    // It waits again, and only a person accepts it from now on. The mark stays
    // for good: the automatic matching leaves a dismissed item alone, and a
    // value that is no fingerprint does not show it as rejected.
    sqlx::query("UPDATE entity_metadata SET dismissed_fingerprint='undone' WHERE entity_id=$1")
        .bind(root)
        .execute(&mut **tx)
        .await?;
    // What the publication bound along with the item: a row that was not
    // matched before, is matched now, and had no choice of its own and, unless
    // it is below the item, no lookup either. A song of an album is often asked
    // for by itself while the album is published.
    // An artist keeps its match while another album of theirs has one.
    let bound: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT u.entity_id,u.had_row
         FROM metadata_undo u JOIN entity_metadata m ON m.entity_id=u.entity_id
         JOIN entities e ON e.id=u.entity_id
         WHERE u.batch_id=$1 AND u.root_id=$2 AND u.entity_id<>$2 AND u.undone_at IS NULL
           AND u.match_state IS DISTINCT FROM 'ready' AND m.match_state='ready'
           AND m.review_choice_key IS NULL
           AND (e.parent_id=$2 OR m.lookup_request_key IS NOT DISTINCT FROM u.lookup_request_key)
           AND NOT (e.kind='artist' AND EXISTS (SELECT FROM music_albums a
               JOIN entity_metadata am ON am.entity_id=a.id AND am.match_state='ready'
               WHERE a.primary_artist_id=e.id AND a.id<>$2))
         ORDER BY e.kind='artist',u.entity_id
         FOR UPDATE OF m",
    )
    .bind(batch)
    .bind(root)
    .fetch_all(&mut **tx)
    .await?;
    for (id, had_row) in bound {
        if edited(tx, batch, root, id).await? {
            continue;
        }
        crate::metadata::clear_match(tx, id)
            .await
            .map_err(ApiError::unavailable)?;
        if !had_row {
            sqlx::query("DELETE FROM entity_metadata WHERE entity_id=$1")
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
        restore(tx, batch, root, id).await?;
    }
    finish(tx, batch, root).await?;
    Ok(None)
}

/// Whether a person edited the item after the choice.
async fn edited(
    tx: &mut Transaction<'_, Postgres>,
    batch: Uuid,
    root: Uuid,
    id: Uuid,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM audit_log a, metadata_undo u
             WHERE u.batch_id=$1 AND u.root_id=$2 AND u.entity_id=$3
               AND a.object_type='metadata' AND a.object_key=$3::text
               AND a.created_at>u.accepted_at
               AND a.action NOT IN ('metadata.selected','metadata.undone','metadata.refreshed'))",
    )
    .bind(batch)
    .bind(root)
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

/// Write the stored row back, and take out a year that the item did not have.
/// The new retry key and the new row version keep a
/// lookup that is under way from publishing.
async fn restore(
    tx: &mut Transaction<'_, Postgres>,
    batch: Uuid,
    root: Uuid,
    id: Uuid,
) -> Result<()> {
    sqlx::query(
        "UPDATE entity_metadata m SET match_state=u.match_state,
             provider_entity_key=u.provider_entity_key,language=u.language,
             refreshed_at=u.refreshed_at,attempts=u.attempts,next_retry_at=u.next_retry_at,
             last_error=u.last_error,review_choice_key=u.review_choice_key,
             dismissed_fingerprint=u.dismissed_fingerprint,document_key=u.document_key,
             lookup_request_key=u.lookup_request_key,refresh_request_key=u.refresh_request_key,
             evidence_fingerprint=u.evidence_fingerprint,review_group=u.review_group,
             review_group_key=u.review_group_key,lookup_retry_key=$4
         FROM metadata_undo u
         WHERE u.batch_id=$1 AND u.root_id=$2 AND u.entity_id=$3 AND u.had_row
           AND m.entity_id=$3",
    )
    .bind(batch)
    .bind(root)
    .bind(id)
    .bind(Uuid::now_v7())
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE entities e SET year=u.year,changed_at=now() FROM metadata_undo u
         WHERE u.batch_id=$1 AND u.root_id=$2 AND u.entity_id=$3 AND e.id=$3
           -- Rows of an older version know only that there was no year.
           AND (u.no_year OR u.year IS NOT NULL) AND e.year IS DISTINCT FROM u.year
           AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=$3 AND o.key='year')",
    )
    .bind(batch)
    .bind(root)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
