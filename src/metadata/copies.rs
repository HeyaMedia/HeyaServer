//! Keep `entity_copies` true: the items that are the same title in several
//! libraries. Triggers note an item when its record, parent or number changes,
//! and this task works out only the groups of those. It also adds up
//! `library_counts`, where every item that comes or goes leaves a row.
use anyhow::Result;
use sqlx::PgPool;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PAUSE: Duration = Duration::from_secs(2);
const BATCH: i64 = 500;

pub async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    loop {
        if let Err(error) = fold_sizes(&pool).await {
            tracing::warn!(%error, "could not fold the library sizes");
        }
        if let Err(error) = fold_counts(&pool).await {
            tracing::warn!(%error, "could not add up the library counts");
        }
        if let Err(error) = fold_genres(&pool).await {
            tracing::warn!(%error, "could not add up the genre counts");
        }
        if let Err(error) = name_genres(&pool).await {
            tracing::warn!(%error, "could not name new genres");
        }
        let more = match pass(&pool).await {
            Ok(items) => items as i64 == BATCH,
            Err(error) => {
                tracing::warn!(%error, "could not group copies of the same title");
                false
            }
        };
        if !more {
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = tokio::time::sleep(PAUSE) => {}
            }
        } else if stop.is_cancelled() {
            return Ok(());
        }
    }
}

/// Turn the changes in `library_sizes` into one row for each library.
async fn fold_sizes(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH old AS (DELETE FROM library_sizes
             WHERE (SELECT count(*) FROM (SELECT FROM library_sizes LIMIT 500) x)=500
             RETURNING library_id,files,bytes)
         INSERT INTO library_sizes(library_id,files,bytes)
         SELECT library_id,sum(files),sum(bytes) FROM old GROUP BY library_id",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Turn the changes in `library_counts` into one row for each library and kind.
async fn fold_counts(pool: &PgPool) -> sqlx::Result<()> {
    const MANY: i64 = 500;
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM (SELECT FROM library_counts LIMIT $1) x")
            .bind(MANY)
            .fetch_one(pool)
            .await?;
    if rows < MANY {
        return Ok(());
    }
    sqlx::query(
        "WITH old AS (DELETE FROM library_counts RETURNING library_id,kind,items,roots)
         INSERT INTO library_counts(library_id,kind,items,roots)
         SELECT library_id,kind,sum(items),sum(roots) FROM old GROUP BY library_id,kind
         HAVING sum(items)<>0 OR sum(roots)<>0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Turn the changes in `genre_counts` into one row for each library, kind and
/// genre. There are some thousand of those, so it takes more rows to be worth it.
async fn fold_genres(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH old AS (DELETE FROM genre_counts
             WHERE (SELECT count(*) FROM genre_counts)>
                   2*(SELECT count(*) FROM (SELECT DISTINCT library_id,kind,genre FROM genre_counts) g)+500
             RETURNING library_id,kind,genre,items)
         INSERT INTO genre_counts(library_id,kind,genre,items)
         SELECT library_id,kind,genre,sum(items) FROM old GROUP BY library_id,kind,genre
         HAVING sum(items)<>0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Name the genres that are new, by their most frequent spelling, and write the
/// other spellings as that name. Only this task adds to `genres`, so no two
/// imports wait for each other over a new name. `genre_counts` lists every
/// spelling that items carry.
async fn name_genres(pool: &PgPool) -> sqlx::Result<()> {
    let new: Vec<String> = sqlx::query_scalar(
        "SELECT genre FROM genre_counts c
         WHERE NOT EXISTS (SELECT FROM genres g WHERE g.name=c.genre)
         GROUP BY genre HAVING sum(items)>0",
    )
    .fetch_all(pool)
    .await?;
    if new.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO genres(key,name)
         SELECT DISTINCT ON (heya_genre_key(genre)) heya_genre_key(genre),genre
         FROM genre_counts WHERE genre=ANY($1) GROUP BY genre
         ORDER BY heya_genre_key(genre),sum(items) DESC,genre
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(&new)
    .execute(&mut *tx)
    .await?;
    let other: Vec<String> =
        sqlx::query_scalar("SELECT v FROM unnest($1::text[]) v WHERE heya_genre(v)<>v")
            .bind(&new)
            .fetch_all(&mut *tx)
            .await?;
    if !other.is_empty() {
        // An item that has two spellings keeps the first.
        sqlx::query(
            "DELETE FROM entities_details d USING (
                 SELECT entity_id,ordinal,row_number() OVER (
                     PARTITION BY entity_id,heya_genre(value) ORDER BY ordinal) AS nth
                 FROM entities_details WHERE key='genre' AND octet_length(value)<=2500
                     AND entity_id IN (SELECT entity_id FROM entities_details
                         WHERE key='genre' AND octet_length(value)<=2500 AND value=ANY($1))
             ) twice
             WHERE d.entity_id=twice.entity_id AND d.key='genre' AND d.ordinal=twice.ordinal
               AND twice.nth>1",
        )
        .bind(&other)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE entities_details SET value=heya_genre(value)
             WHERE key='genre' AND octet_length(value)<=2500 AND value=ANY($1)",
        )
        .bind(&other)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

async fn pass(pool: &PgPool) -> sqlx::Result<usize> {
    let mut tx = pool.begin().await?;
    // Two passes at once could each miss what the other is about to write.
    if !sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext('entity_copies'))")
        .fetch_one(&mut *tx)
        .await?
    {
        return Ok(0);
    }
    let changed: Vec<Uuid> = sqlx::query_scalar(
        "DELETE FROM entity_copies_due WHERE entity_id IN (
             SELECT entity_id FROM entity_copies_due LIMIT $1 FOR UPDATE SKIP LOCKED)
         RETURNING entity_id",
    )
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    if !changed.is_empty() {
        sqlx::query("SELECT entity_copies_refresh($1)")
            .bind(&changed)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(changed.len())
}
