//! Offline transfer only. No server path reads the public application tables.
//! A dedicated transaction keeps the source still. A second connection commits
//! each target part with its receipt. A retry always checks every source row.
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use riverqueue::migrate::PostgresMigrator;
use sha2::{Digest, Sha384};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};

use super::{HISTORY, MIGRATIONS, SCHEMA};

use crate::{LAYOUT, WRITERS};
const LOAD: &str = include_str!("../../../../scripts/tables/copy.sql");
const MAP: &str = include_str!("../../../../scripts/tables/compare.sql");
const RIVER: [&str; 5] = [
    "river_migration",
    "river_leader",
    "river_queue",
    "river_job",
    "river_notification",
];

fn parts(sql: &'static str) -> impl Iterator<Item = (&'static str, &'static str)> {
    sql.split("-- part ")
        .skip(1)
        .map(|p| p.split_once('\n').expect("part name"))
}

fn layout(name: &str) -> &'static str {
    parts(LAYOUT)
        .find(|(n, _)| *n == name)
        .expect("layout part")
        .1
}

// The projections are the single source of names and scope predicates.
// They are temporary, prefixed, and never shadow an application relation.
fn sources() -> Vec<&'static str> {
    MAP.lines()
        .filter_map(|line| line.strip_prefix("CREATE VIEW check_0217."))
        .map(|s| s.strip_suffix(" AS").expect("projection name"))
        .collect()
}

async fn alone(conn: &mut PgConnection, guard: i32) -> Result<()> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database()
           AND backend_type='client backend' AND pid NOT IN (pg_backend_pid(),$1)",
    )
    .bind(guard)
    .fetch_one(conn)
    .await?;
    ensure!(
        count == 0,
        "stop the server, workers, scheduler and other clients first ({count} connected)"
    );
    Ok(())
}

async fn source(conn: &mut PgConnection) -> Result<()> {
    let versions: Vec<(i64, Vec<u8>, bool)> = sqlx::query_as(
        "SELECT version,checksum,success FROM public._sqlx_migrations ORDER BY version",
    )
    .fetch_all(&mut *conn)
    .await?;
    ensure!(
        versions.len() == 207
            && versions.len() == HISTORY.iter().count()
            && HISTORY
                .iter()
                .zip(&versions)
                .all(|(m, (v, c, ok))| *ok && m.version == *v && m.checksum.as_ref() == c),
        "the source must have the complete, unchanged 0217 history"
    );
    let clean: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM public.playlist_links)
          AND EXISTS (SELECT FROM public.file_steps_fill WHERE done_at IS NOT NULL)
          AND (SELECT count(*)=191 FROM pg_tables WHERE schemaname='public')",
    )
    .fetch_one(&mut *conn)
    .await?;
    ensure!(
        clean,
        "check table inventory, old playlist links and the file step cursor"
    );
    Ok(())
}

async fn part(conn: &mut PgConnection, name: &str, sql: &str) -> Result<()> {
    let digest = Sha384::digest(sql.as_bytes());
    let saved: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT digest FROM heya_transfer.parts WHERE name=$1")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(saved) = saved {
        ensure!(
            saved.as_slice() == &digest[..],
            "changed transfer part {name}"
        );
        return Ok(());
    }
    let timer = Instant::now();
    println!("Starting {name}");
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut *tx)
        .await
        .with_context(|| format!("transfer part {name}"))?;
    sqlx::query(
        "INSERT INTO heya_transfer.parts VALUES ($1,$2,transaction_timestamp(),clock_timestamp())",
    )
    .bind(name)
    .bind(&digest[..])
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    println!("Finished {name} in {:.2} s", timer.elapsed().as_secs_f64());
    Ok(())
}

async fn prepare(conn: &mut PgConnection) -> Result<()> {
    let (exists,resume):(bool,bool)=sqlx::query_as(
        "SELECT to_regnamespace('heya_server') IS NOT NULL,to_regnamespace('heya_transfer') IS NOT NULL"
    ).fetch_one(&mut *conn).await?;
    ensure!(
        exists == resume,
        "target already exists or the checkpoint is missing"
    );
    let mut digest = Sha384::new();
    for text in [LAYOUT, LOAD, MAP, WRITERS] {
        digest.update(text);
    }
    let manifest = digest.finalize();
    if !resume {
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(
            "CREATE SCHEMA heya_transfer;
            CREATE TABLE heya_transfer.parts(name text PRIMARY KEY, digest bytea NOT NULL,
                started_at timestamptz NOT NULL, finished_at timestamptz NOT NULL);",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(layout("tables")).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO heya_transfer.parts VALUES ('layout',$1,transaction_timestamp(),clock_timestamp())")
            .bind(&manifest[..]).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    let original: Vec<u8> =
        sqlx::query_scalar("SELECT digest FROM heya_transfer.parts WHERE name='layout'")
            .fetch_one(conn)
            .await?;
    ensure!(
        original.as_slice() == &manifest[..],
        "resume with the same transfer binary"
    );
    Ok(())
}

async fn river(conn: &mut PgConnection) -> Result<()> {
    // River's enum belongs to its own schema. Cast through the label, and use
    // named columns so that an old dropped column cannot shift another value.
    for table in RIVER {
        let (cols,values):(String,String)=sqlx::query_as(
            "SELECT string_agg(quote_ident(attname),', ' ORDER BY attnum),
              string_agg(CASE WHEN attname='state' AND atttypid=to_regtype('river_job_state')
                THEN 'state::text::heya_server.river_job_state' ELSE quote_ident(attname) END,', ' ORDER BY attnum)
             FROM pg_attribute WHERE attrelid=to_regclass($1) AND attnum>0 AND NOT attisdropped"
        ).bind(format!("heya_server.{table}")).fetch_one(&mut *conn).await?;
        let pre = if table == "river_migration" {
            "DELETE FROM heya_server.river_migration;"
        } else {
            ""
        };
        part(
            conn,
            table,
            &format!(
                "{pre} INSERT INTO heya_server.{table} ({cols}) SELECT {values} FROM public.{table}"
            ),
        )
        .await?;
    }
    Ok(())
}

async fn sequences(conn: &mut PgConnection) -> Result<()> {
    for (seq, table, field, original) in [
        (
            "work_source_id",
            "work",
            "id",
            "album_labels_due album_plays_due music_collections_due music_credit_names music_names_due title_streams_due",
        ),
        ("work_ticket_seq", "work", "ticket", ""),
        (
            "library_deltas_source_id",
            "library_deltas",
            "id",
            "library_counts library_sizes genre_counts letter_counts",
        ),
        (
            "room_messages_id_seq",
            "room_messages",
            "id",
            "room_messages",
        ),
        ("river_job_id_seq", "river_job", "id", "river_job"),
        (
            "river_notification_id_seq",
            "river_notification",
            "id",
            "river_notification",
        ),
    ] {
        let mut query = format!(
            "SELECT max({field})+1 AS n FROM heya_server.{table}
            UNION ALL SELECT last_value+is_called::int FROM heya_server.{seq}"
        );
        for old in original.split_whitespace() {
            query.push_str(&format!(
                " UNION ALL SELECT last_value+is_called::int FROM public.{old}_id_seq"
            ));
        }
        let set =
            format!("SELECT setval('heya_server.{seq}', max(n),false) FROM ({query}) numbers");
        sqlx::raw_sql(AssertSqlSafe(set))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn compare(conn: &mut PgConnection, table: &str, river: bool) -> Result<i64> {
    let digest = |from: &str| {
        // Binary records include the enum type OID, which differs for River.
        let row = if river {
            "to_jsonb(t)::text"
        } else {
            "md5(record_send(t))"
        };
        format!(
            "SELECT count(*) AS n,sum(h) AS total,bit_xor(h) AS parity FROM
            (SELECT hashtextextended({row},217) AS h FROM {from} t OFFSET 0) rows"
        )
    };
    let to = if river {
        format!("heya_server.{table}")
    } else {
        format!("pg_temp.verify_{table}")
    };
    let sql = format!(
        "SELECT a.n,a IS NOT DISTINCT FROM b FROM ({}) a CROSS JOIN ({}) b",
        digest(&format!("public.{table}")),
        digest(&to)
    );
    let (count, same): (i64, bool) = sqlx::query_as(AssertSqlSafe(sql)).fetch_one(conn).await?;
    ensure!(same, "source and destination differ for {table}");
    Ok(count)
}

/// Start or resume while the original server is stopped. Keep the two
/// connections private to this command and close them even after an error.
pub async fn transfer(pool: &PgPool) -> Result<()> {
    super::check_path(pool).await?;
    let mut control = pool.acquire().await?.detach();
    let mut lock = control.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await?;
    let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(217,135)")
        .fetch_one(&mut *lock)
        .await?;
    ensure!(held, "another transfer is running");
    let names = sources();
    ensure!(names.len() == 185, "incomplete column map");
    let tables = names
        .iter()
        .copied()
        .chain(RIVER)
        .chain(["playlist_links"])
        .map(|s| format!("public.{s}"))
        .collect::<Vec<_>>()
        .join(",");
    {
        let mut conn = pool.acquire().await?;
        alone(&mut conn, pid).await?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "LOCK TABLE {tables} IN SHARE MODE NOWAIT"
        )))
        .execute(&mut *lock)
        .await?;
        source(&mut conn).await?;
        prepare(&mut conn).await?;
    }
    let river_migrator = PostgresMigrator::new(pool.clone());
    river_migrator.migrate_up().await?;
    super::sort_jobs_at_once(pool).await?;
    let mut conn = pool.acquire().await?.detach();
    alone(&mut conn, pid).await?;
    for (name, sql) in parts(LOAD) {
        part(&mut conn, &format!("copy_{name}"), sql).await?;
    }
    river(&mut conn).await?;
    sequences(&mut conn).await?;
    for group in ["keys", "references"] {
        for (i, statement) in layout(group).trim().split_terminator(";\n").enumerate() {
            part(&mut conn, &format!("{group}_{i}"), statement).await?;
        }
    }
    part(&mut conn, "readers", layout("readers")).await?;
    alone(&mut conn, pid).await?;
    let views = MAP
        .replace("CREATE SCHEMA check_0217;", "")
        .replace("CREATE VIEW check_0217.", "CREATE TEMP VIEW verify_");
    sqlx::raw_sql(AssertSqlSafe(views))
        .execute(&mut conn)
        .await?;
    let mut total = 0;
    for table in names.into_iter().chain(RIVER) {
        let timer = Instant::now();
        let count = compare(&mut conn, table, RIVER.contains(&table)).await?;
        println!(
            "Checked {table}, {count} rows in {:.2} s",
            timer.elapsed().as_secs_f64()
        );
        total += count;
    }
    let valid:bool=sqlx::query_scalar(
        "SELECT (SELECT count(*)=140 FROM pg_tables WHERE schemaname='heya_server')
          AND NOT EXISTS (SELECT FROM pg_index i JOIN pg_class c ON c.oid=i.indrelid
                WHERE c.relnamespace='heya_server'::regnamespace AND NOT i.indisvalid)
          AND NOT EXISTS (SELECT FROM pg_constraint WHERE connamespace='heya_server'::regnamespace
                AND (NOT convalidated OR (contype='f' AND NOT EXISTS
                  (SELECT FROM pg_class WHERE oid=confrelid AND relnamespace='heya_server'::regnamespace))))"
    ).fetch_one(&mut conn).await?;
    ensure!(valid, "check indexes, references and table count");
    let targets: Vec<String> =
        sqlx::query_scalar("SELECT quote_ident(tablename) FROM pg_tables WHERE schemaname=$1")
            .bind(SCHEMA)
            .fetch_all(&mut conn)
            .await?;
    // A freshly copied heap has no visibility map. Let the first browse,
    // credit and library counts read their covering indexes immediately.
    // No page needs to vacuum the large out-of-line values for this.
    let stats = Instant::now();
    for target in targets {
        let covering = matches!(
            target.as_str(),
            "credit_totals"
                | "entities"
                | "entity_copies"
                | "entity_fields"
                | "entity_files"
                | "entity_metadata"
                | "entity_specs"
                | "file_mix"
                | "file_steps"
                | "item_credits"
                | "library_deltas"
                | "library_files"
                | "list_items"
        );
        let operation = if covering {
            "VACUUM (ANALYZE, PROCESS_TOAST FALSE)"
        } else {
            "ANALYZE"
        };
        let timer = Instant::now();
        sqlx::raw_sql(AssertSqlSafe(format!("{operation} heya_server.{target}")))
            .execute(&mut conn)
            .await?;
        if covering {
            println!(
                "Vacuumed {target} in {:.2} s",
                timer.elapsed().as_secs_f64()
            );
        }
    }
    println!(
        "Updated statistics in {:.2} s",
        stats.elapsed().as_secs_f64()
    );
    alone(&mut conn, pid).await?;
    let start = MIGRATIONS.iter().next().context("missing baseline")?;
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(WRITERS).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO heya_server._sqlx_migrations(version,description,success,checksum,execution_time)
        VALUES ($1,$2,true,$3,0)").bind(start.version).bind(start.description.as_ref())
        .bind(start.checksum.as_ref()).execute(&mut *tx).await?;
    sqlx::raw_sql("DROP TABLE heya_transfer.parts; DROP SCHEMA heya_transfer;")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    lock.commit().await?;
    conn.close().await?;
    control.close().await?;
    super::check_ready(pool, true).await?;
    println!("Checked {total} rows. Distance indexes build after startup.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, test_postgres::Postgres};

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn stopped_transfer_is_exclusive_restartable_and_separate() -> Result<()> {
        let pg = Postgres::start().await;
        let (url, initial) = pg.empty_database("transfer").await;
        initial.close().await;
        let next = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let old_url = url.split('?').next().unwrap();
        let old = PgPool::connect(old_url).await?;
        HISTORY.run(&old).await?;
        PostgresMigrator::new(old.clone()).migrate_up().await?;
        sqlx::raw_sql(
            "INSERT INTO accounts(username,password_hash) VALUES('sample','test');
            INSERT INTO river_job(kind,args,max_attempts) VALUES('example','{}',1);
            INSERT INTO libraries(name,kind) VALUES ('Records','music');
            INSERT INTO music_role_people(library_id,fingerprint,role,key,name,spellings,tracks,albums)
              SELECT id,uuidv7(),'composer','river','River','River',1,1 FROM libraries;
            INSERT INTO backups DEFAULT VALUES;",
        )
        .execute(&old)
        .await?;
        assert!(db::ready(&next).await.is_err());
        assert!(db::migrate(&next).await.is_err());
        let error = transfer(&next).await.unwrap_err();
        assert!(error.to_string().contains("other clients"), "{error}");
        let created: bool = sqlx::query_scalar("SELECT to_regnamespace('heya_server') IS NOT NULL")
            .fetch_one(&old)
            .await?;
        assert!(!created);
        old.close().await;

        // Leave a committed first batch and an incomplete target. Neither
        // normal startup nor a fresh migration can treat it as complete.
        {
            let mut conn = next.acquire().await?;
            prepare(&mut conn).await?;
            let (_, sql) = parts(LOAD).find(|(n, _)| *n == "accounts").unwrap();
            part(&mut conn, "copy_accounts", sql).await?;
        }
        assert!(db::migrate(&next).await.is_err());
        assert!(db::ready(&next).await.is_err());
        transfer(&next).await?;
        assert!(db::ready(&next).await.is_err());
        db::migrate(&next).await?;
        db::ready(&next).await?;
        assert!(transfer(&next).await.is_err());
        let counts: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM accounts),(SELECT count(*) FROM river_job),
                    (SELECT count(*) FROM task_runs WHERE record_type='backup'),
                    (SELECT count(*) FROM _sqlx_migrations)",
        )
        .fetch_one(&next)
        .await?;
        let receipts = (HISTORY.iter().count() + MIGRATIONS.iter().count()) as i64;
        assert_eq!(counts, (1, 1, 1, receipts));
        // Matching row hashes cannot tell whether a title moved to another
        // page. Check the sort order of every mapped text column as well.
        let mut check = next.begin().await?;
        sqlx::raw_sql(MAP).execute(&mut *check).await?;
        let changed: Vec<String> = sqlx::query_scalar(
            "SELECT old.relname || '.' || src.attname
             FROM pg_class old JOIN pg_attribute src ON src.attrelid=old.oid
             JOIN pg_class mapped ON mapped.relname=old.relname
             JOIN pg_attribute dst ON dst.attrelid=mapped.oid AND dst.attname=src.attname
             WHERE old.relnamespace='public'::regnamespace
               AND mapped.relnamespace='check_0217'::regnamespace
               AND src.attcollation<>dst.attcollation ORDER BY 1",
        )
        .fetch_all(&mut *check)
        .await?;
        check.rollback().await?;
        assert!(changed.is_empty(), "collation changed for {changed:?}");
        let visible: bool = sqlx::query_scalar(
            "SELECT relpages > 0 AND relallvisible = relpages FROM pg_class
             WHERE oid='heya_server.credit_totals'::regclass",
        )
        .fetch_one(&next)
        .await?;
        assert!(
            visible,
            "the people index must be usable without heap reads"
        );
        assert!(
            sqlx::query("SELECT * FROM entity_progress")
                .execute(&next)
                .await
                .is_err()
        );
        sqlx::query("DELETE FROM river_job").execute(&next).await?;
        sqlx::query("UPDATE accounts SET username='changed'")
            .execute(&next)
            .await?;
        let old = PgPool::connect(old_url).await?;
        let separate: bool = sqlx::query_scalar(
            "SELECT NOT ('heya_server' = ANY(current_schemas(false)))
                AND 'entities'::regclass = 'public.entities'::regclass
                AND 'accounts'::regclass = 'public.accounts'::regclass
                AND to_regclass('work') IS NULL",
        )
        .fetch_one(&old)
        .await?;
        assert!(separate, "the old server must see only its own tables");
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM accounts WHERE username='sample'),
                    (SELECT count(*) FROM river_job),(SELECT count(*) FROM _sqlx_migrations)",
        )
        .fetch_one(&old)
        .await?;
        assert_eq!(counts, (1, 1, 207));
        assert!(
            sqlx::query("SELECT * FROM account_items")
                .execute(&old)
                .await
                .is_err()
        );
        assert!(db::ready(&old).await.is_err());
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version=1")
            .execute(&next)
            .await?;
        assert!(db::ready(&next).await.is_err());
        old.close().await;
        next.close().await;
        Ok(())
    }
}
