//! Keep `entity_copies` true: the items that are the same title in several
//! libraries. Triggers note an item when its record, parent or number changes,
//! and this task works out only the groups of those. It also adds up
//! `library_counts`, where every item that comes or goes leaves a row.
use anyhow::Result;
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PAUSE: Duration = Duration::from_secs(2);
const BATCH: i64 = 500;
const LOOK_ANYWAY: Duration = Duration::from_secs(600);

pub async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    let mut genres = None;
    let mut letters = None;
    loop {
        if let Err(error) = fold_sizes(&pool).await {
            tracing::warn!(%error, "could not fold the library sizes");
        }
        if let Err(error) = fold_counts(&pool).await {
            tracing::warn!(%error, "could not add up the library counts");
        }
        // Only a new row in a table of changes can ask for these. They read the
        // whole table, and most rounds have nothing new.
        if let Some(rows) = news(&pool, "genre_counts", genres).await {
            let folded = fold_genres(&pool).await;
            let named = name_genres(&pool).await;
            if let Err(error) = &folded {
                tracing::warn!(%error, "could not add up the genre counts");
            }
            if let Err(error) = &named {
                tracing::warn!(%error, "could not name new genres");
            }
            genres = (folded.is_ok() && named.is_ok()).then_some((Instant::now(), rows));
        }
        if let Some(rows) = news(&pool, "letter_counts", letters).await {
            let folded = fold_letters(&pool).await;
            if let Err(error) = &folded {
                tracing::warn!(%error, "could not add up the letter counts");
            }
            letters = folded.is_ok().then_some((Instant::now(), rows));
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

/// How many rows this table ever got, when that is another number than at the
/// last look, or when that look is long ago. PostgreSQL counts them itself. It
/// counts a row about a second after its commit, never before.
async fn news(pool: &PgPool, table: &str, seen: Option<(Instant, i64)>) -> Option<i64> {
    let rows: i64 =
        sqlx::query_scalar("SELECT coalesce(pg_stat_get_tuples_inserted(to_regclass($1)::oid),0)")
            .bind(table)
            .fetch_one(pool)
            .await
            .unwrap_or_default();
    match seen {
        Some((at, old)) if old == rows && at.elapsed() < LOOK_ANYWAY => None,
        _ => Some(rows),
    }
}

/// Turn the changes in `library_sizes` into one row for each library.
async fn fold_sizes(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH old AS (DELETE FROM library_deltas
             WHERE measure='files' AND (SELECT count(*) FROM (SELECT FROM library_deltas WHERE measure='files' LIMIT 500) x)=500
             RETURNING library_id,files,bytes)
         INSERT INTO library_deltas(measure,library_id,files,bytes)
         SELECT 'files',library_id,sum(files),sum(bytes) FROM old GROUP BY library_id",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Turn the changes in `library_counts` into one row for each library and kind.
async fn fold_counts(pool: &PgPool) -> sqlx::Result<()> {
    const MANY: i64 = 500;
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT FROM library_deltas WHERE measure='titles' LIMIT $1) x",
    )
    .bind(MANY)
    .fetch_one(pool)
    .await?;
    if rows < MANY {
        return Ok(());
    }
    sqlx::query(
        "WITH old AS (DELETE FROM library_deltas WHERE measure='titles' RETURNING library_id,kind,items,roots)
         INSERT INTO library_deltas(measure,library_id,kind,items,roots)
         SELECT 'titles',library_id,kind,sum(items),sum(roots) FROM old GROUP BY library_id,kind
         HAVING sum(items)<>0 OR sum(roots)<>0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Turn the changes in the genre rows of `library_deltas` into one row for each library, kind and
/// genre. There are some thousand of those, so it takes more rows to be worth it.
async fn fold_genres(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH old AS (DELETE FROM library_deltas
             WHERE measure='genre' AND (SELECT count(*) FROM library_deltas WHERE measure='genre')>
                   2*(SELECT count(*) FROM (SELECT DISTINCT library_id,kind,genre FROM library_deltas WHERE measure='genre') g)+500
             RETURNING library_id,kind,genre,items)
         INSERT INTO library_deltas(measure,library_id,kind,genre,items)
         SELECT 'genre',library_id,kind,genre,sum(items) FROM old GROUP BY library_id,kind,genre
         HAVING sum(items)<>0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Turn the changes in the letter rows of `library_deltas` into one row for each library, kind and
/// first character.
async fn fold_letters(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query(
        "WITH old AS (DELETE FROM library_deltas
             WHERE measure='letter' AND (SELECT count(*) FROM library_deltas WHERE measure='letter')>
                   2*(SELECT count(*) FROM (SELECT DISTINCT library_id,kind,first FROM library_deltas WHERE measure='letter') l)+500
             RETURNING library_id,kind,first,items)
         INSERT INTO library_deltas(measure,library_id,kind,first,items)
         SELECT 'letter',library_id,kind,first,sum(items) FROM old GROUP BY library_id,kind,first
         HAVING sum(items)<>0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Name the genres that are new, by their most frequent spelling, and write the
/// other spellings as that name. Only this task adds to `genres`, so no two
/// imports wait for each other over a new name. The genre rows of `library_deltas` list every
/// spelling that items carry.
async fn name_genres(pool: &PgPool) -> sqlx::Result<()> {
    let new: Vec<String> = sqlx::query_scalar(
        "SELECT genre FROM library_deltas c
         WHERE c.measure='genre' AND NOT EXISTS (SELECT FROM genres g WHERE g.name=c.genre)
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
         FROM library_deltas WHERE measure='genre' AND genre=ANY($1) GROUP BY genre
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
            "DELETE FROM entity_fields d USING (
                 SELECT entity_id,ordinal,row_number() OVER (
                     PARTITION BY entity_id,heya_genre(value) ORDER BY ordinal) AS nth
                 FROM entity_fields WHERE field_type='detail' AND key='genre' AND octet_length(value)<=2500
                     AND entity_id IN (SELECT entity_id FROM entity_fields
                         WHERE field_type='detail' AND key='genre' AND octet_length(value)<=2500 AND value=ANY($1))
             ) twice
             WHERE d.field_type='detail' AND d.entity_id=twice.entity_id AND d.key='genre' AND d.ordinal=twice.ordinal
               AND twice.nth>1",
        )
        .bind(&other)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE entity_fields SET value=heya_genre(value)
             WHERE field_type='detail' AND key='genre' AND octet_length(value)<=2500 AND value=ANY($1)",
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
        "DELETE FROM work WHERE queue='copies' AND changed_id IN (
             SELECT changed_id FROM work WHERE queue='copies' ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED)
         RETURNING changed_id",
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The kept counts and those of the titles, as text.
    async fn letters(pool: &PgPool) -> sqlx::Result<(Option<String>, Option<String>)> {
        sqlx::query_as(
            "SELECT (SELECT string_agg(concat_ws(':',library_id,kind,first,n),' ' ORDER BY library_id,kind,first)
                     FROM (SELECT library_id,kind,first,sum(items) AS n FROM library_deltas WHERE measure='letter'
                           GROUP BY 1,2,3 HAVING sum(items)<>0) kept),
                    (SELECT string_agg(concat_ws(':',library_id,kind,first,n),' ' ORDER BY library_id,kind,first)
                     FROM (SELECT library_id,kind,left(sort_title,1) AS first,count(*) AS n
                           FROM entities WHERE available GROUP BY 1,2,3) counted)",
        )
        .fetch_one(pool)
        .await
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn letter_counts_follow_the_titles() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("letter_counts_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind)
               VALUES (md5('one')::uuid,'one','music'),(md5('two')::uuid,'two','music');
             -- Changes of every kind, some of them many times to one title.
             DO $$
             DECLARE
                 letters text[] := ARRAY['a','B','é','9','#','z','日',''];
                 pick uuid;
             BEGIN
                 PERFORM setseed(0.42);
                 FOR step IN 1..1500 LOOP
                     SELECT id INTO pick FROM entities ORDER BY random() LIMIT 1;
                     CASE floor(random()*6)::int
                     WHEN 0 THEN
                         DELETE FROM entities WHERE id=pick;
                     WHEN 1 THEN
                         UPDATE entities SET available=NOT available WHERE id=pick;
                     WHEN 2 THEN
                         UPDATE entities SET sort_title=letters[1+floor(random()*8)::int]||step WHERE id=pick;
                     ELSE
                         INSERT INTO entities(library_id,entity_key,title,sort_title,display_title,kind,available)
                         SELECT md5(CASE WHEN random()<0.5 THEN 'one' ELSE 'two' END)::uuid,
                                step||'-'||n,'t',letters[1+floor(random()*8)::int]||n,'t',
                                CASE WHEN random()<0.5 THEN 'movie' ELSE 'artist' END,random()<0.8
                         FROM generate_series(1,3) n;
                     END CASE;
                 END LOOP;
             END $$;",
        )
        .execute(&pool)
        .await?;
        let rows = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM library_deltas WHERE measure='letter'",
            )
        };
        let (kept, counted) = letters(&pool).await?;
        assert!(counted.is_some());
        assert_eq!(kept, counted);
        let before = rows().fetch_one(&pool).await?;
        fold_letters(&pool).await?;
        assert!(rows().fetch_one(&pool).await? < before);
        assert_eq!(letters(&pool).await?, (counted.clone(), counted));

        // A library takes its counts with it.
        sqlx::query("DELETE FROM libraries WHERE name='one'")
            .execute(&pool)
            .await?;
        let (kept, counted) = letters(&pool).await?;
        assert_eq!(kept, counted);
        Ok(())
    }
}
