pub mod addresses;
pub mod db;
pub mod environment;
pub mod journal;
pub mod keys;
pub mod outbound;
pub mod pinned;
pub mod ratings;
pub mod rounds;
pub mod schedule;
pub mod settings;
pub mod storage;
pub mod window;

pub type Timestamp = chrono::DateTime<chrono::Utc>;

/// Only transfer reads the original chain. No old file runs on a fresh install.
pub fn history() -> sqlx::migrate::Migrator {
    sqlx::migrate!("../../migrations")
}

// The four ports can commit by path. Both installation paths concatenate
// these same sections in the same order, after the shared definitions.
pub(crate) const WRITERS: &str = concat!(
    include_str!("../../../scripts/tables/functions.sql"),
    "\n",
    include_str!("../../../scripts/tables/2a.sql"),
    "\n",
    include_str!("../../../scripts/tables/2b.sql"),
    "\n",
    include_str!("../../../scripts/tables/2c.sql"),
    "\n",
    include_str!("../../../scripts/tables/2d.sql")
);
pub(crate) const LAYOUT: &str = include_str!("../../../scripts/tables/schema.sql");

/// Zero identifies the layout. Historical versions start at one.
pub fn migrations() -> sqlx::migrate::Migrator {
    use sqlx::{
        SqlSafeStr,
        migrate::{Migration, MigrationType, Migrator},
    };
    let start = Migration::new(
        0,
        "server tables".into(),
        MigrationType::Simple,
        sqlx::AssertSqlSafe(format!("{LAYOUT}\n{WRITERS}")).into_sql_str(),
        false,
    );
    let mut migrator = Migrator {
        migrations: vec![start].into(),
        ..Migrator::DEFAULT
    };
    migrator.create_schema(db::SCHEMA);
    migrator
}

#[cfg(test)]
extern crate self as heya_base;
#[cfg(test)]
#[path = "../../../tests/service/postgres.rs"]
mod test_postgres;
