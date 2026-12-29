//! Join two of our people when Heya Metadata says that both are one person.
//!
//! Credits are moved, never dropped, and saved rules that name the person are
//! moved with them. The kept person keeps every old key: a title document that
//! was saved earlier still names the old record, and an open page still asks
//! for the old local ID.

use heya_metadata_client::api::Change;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

/// Redirects that one transaction follows. It locks the people, their credits
/// and the lists that name them, which a title that is being saved waits for.
const TOGETHER: usize = 25;

/// Apply the redirects of a change page, in its order, so that a chain ends at
/// its last record. A redirect of something else than a person does nothing,
/// and so does one that was applied before.
pub(super) async fn redirected(pool: &PgPool, changes: &[Change]) -> sqlx::Result<()> {
    let started = std::time::Instant::now();
    let redirects: Vec<_> = changes
        .iter()
        .filter(|event| event.action == "redirect")
        .filter_map(|event| Some((event.entity_id, event.target?)))
        .collect();
    let mut longest = 0;
    for together in redirects.chunks(TOGETHER) {
        let began = std::time::Instant::now();
        let mut tx = pool.begin().await?;
        for &(old, new) in together {
            join(&mut tx, old, new).await?;
        }
        tx.commit().await?;
        longest = longest.max(began.elapsed().as_millis() as u64);
    }
    if !redirects.is_empty() {
        let ms = started.elapsed().as_millis() as u64;
        tracing::info!(target: "heya::metadata::person_join",
            redirects = redirects.len(),
            ms,
            longest,
            "followed redirects of people"
        );
    }
    Ok(())
}

async fn join(tx: &mut Tx<'_>, old: Uuid, new: Uuid) -> sqlx::Result<()> {
    let old = format!("provider:person:{old}");
    let new = format!("provider:person:{new}");
    // Locked in the order of their IDs, so that two joins cannot wait for
    // each other. The lock also holds back a new credit of either person.
    let found: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT id,$2=ANY(external_keys) FROM people
         WHERE external_keys && ARRAY[$1,$2] ORDER BY id FOR UPDATE",
    )
    .bind(&old)
    .bind(&new)
    .fetch_all(&mut **tx)
    .await?;
    let Some(&(first, _)) = found.first() else {
        return Ok(());
    };
    let keep = match found.iter().find(|(_, is_new)| *is_new) {
        Some(&(id, _)) => id,
        // Nobody has the new record yet: the person only changes its key, and
        // the local ID stays. The first key is the one that is asked for.
        None => {
            sqlx::query(
                "UPDATE people SET external_keys=array_prepend($2,external_keys) WHERE id=$1",
            )
            .bind(first)
            .bind(&new)
            .execute(&mut **tx)
            .await?;
            first
        }
    };
    for (gone, is_new) in found {
        if gone != keep && !is_new {
            merge(tx, keep, gone).await?;
        }
    }
    Ok(())
}

/// Give everything of `gone` to `keep`, then delete `gone`. The order matters:
/// deleting a person deletes the credits that still point there.
async fn merge(tx: &mut Tx<'_>, keep: Uuid, gone: Uuid) -> sqlx::Result<()> {
    // Where both have one credit, the earlier place in the cast order stays.
    for sql in [
        "DELETE FROM item_credits k USING item_credits g WHERE k.credit_type='person' AND g.credit_type='person' AND k.person_id=$1 AND g.person_id=$2
         AND k.entity_id=g.entity_id AND k.role=g.role AND k.character IS NOT DISTINCT FROM g.character
         AND k.job IS NOT DISTINCT FROM g.job AND g.ordinal<k.ordinal",
        "UPDATE item_credits g SET person_id=$1 WHERE g.credit_type='person' AND g.person_id=$2 AND NOT EXISTS (
             SELECT FROM item_credits k WHERE k.credit_type='person' AND k.person_id=$1 AND k.entity_id=g.entity_id AND k.role=g.role
             AND k.character IS NOT DISTINCT FROM g.character AND k.job IS NOT DISTINCT FROM g.job)",
        "INSERT INTO face_intervals(interval_type,file_id,person_id,from_ms,to_ms,x)
         SELECT 'display',file_id,$1,from_ms,to_ms,x FROM face_intervals WHERE interval_type='display' AND person_id=$2
         ON CONFLICT DO NOTHING",
        "UPDATE face_examples SET person_id=$1 WHERE example_type='automatic' AND person_id=$2",
        "UPDATE people k SET photo=coalesce(k.photo,g.photo),details=g.details||k.details,
             external_keys=k.external_keys||ARRAY(
                 SELECT key FROM unnest(g.external_keys||('local:'||g.id)) key
                 WHERE key<>ALL(k.external_keys))
         FROM people g WHERE k.id=$1 AND g.id=$2",
        // Smart lists and saved filters name people by their local ID.
        "UPDATE lists SET rules=replace(rules::text,$2::uuid::text,$1::uuid::text)::jsonb
         WHERE origin='saved' AND rules IS NOT NULL AND strpos(rules::text,$2::uuid::text)>0",
        "UPDATE config SET value=replace(value,$2::uuid::text,$1::uuid::text)
         WHERE account_id IS NOT NULL AND strpos(value,$2::uuid::text)>0",
    ] {
        sqlx::query(sql)
            .bind(keep)
            .bind(gone)
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("DELETE FROM people WHERE id=$1")
        .bind(gone)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
