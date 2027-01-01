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

const LAST_BEFORE_TRANSFER: i64 = 217;

fn numbered_migrations() -> sqlx::migrate::Migrator {
    sqlx::migrate!("../../migrations")
}

/// The old layout ends at the migration used for transfer.
pub fn history() -> sqlx::migrate::Migrator {
    let mut history = numbered_migrations();
    history
        .migrations
        .to_mut()
        .retain(|m| m.version <= LAST_BEFORE_TRANSFER);
    history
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

/// Start with the transferred layout and apply subsequent migrations.
pub fn migrations() -> sqlx::migrate::Migrator {
    use sqlx::{
        SqlSafeStr,
        migrate::{Migration, MigrationType},
    };
    let start = Migration::new(
        0,
        "server tables".into(),
        MigrationType::Simple,
        sqlx::AssertSqlSafe(format!("{LAYOUT}\n{WRITERS}")).into_sql_str(),
        false,
    );
    let mut migrator = numbered_migrations();
    let migrations = migrator.migrations.to_mut();
    migrations.retain(|m| m.version > LAST_BEFORE_TRANSFER);
    migrations.insert(0, start);
    migrator.create_schema(db::SCHEMA);
    migrator
}

#[cfg(test)]
extern crate self as heya_base;
#[cfg(test)]
#[path = "../../../tests/service/postgres.rs"]
mod test_postgres;
