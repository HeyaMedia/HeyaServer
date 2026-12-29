pub mod addresses;

pub mod environment;

pub mod pinned;

pub mod storage;

pub mod outbound;

pub mod rounds;

pub mod journal;

pub type Timestamp = chrono::DateTime<chrono::Utc>;

pub mod db;

/// The server and the test template each set their own migration policy.
pub fn migrations() -> sqlx::migrate::Migrator {
    sqlx::migrate!("../../migrations")
}

#[cfg(test)]
extern crate self as heya_base;
#[cfg(test)]
#[path = "../../../tests/service/postgres.rs"]
mod test_postgres;
