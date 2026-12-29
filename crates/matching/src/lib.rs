//! Background metadata matching and command execution.
use ::server::*;
mod metadata;
pub use metadata::{consume, merged_artists, read_album_series, read_performers, run};

#[cfg(test)]
#[path = "../../../tests/service/postgres.rs"]
mod test_postgres;
