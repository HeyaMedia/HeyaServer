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

/// The server and the test template each set their own migration policy.
pub fn migrations() -> sqlx::migrate::Migrator {
    sqlx::migrate!("../../migrations")
}

#[cfg(test)]
extern crate self as heya_base;
#[cfg(test)]
#[path = "../../../tests/service/postgres.rs"]
mod test_postgres;
