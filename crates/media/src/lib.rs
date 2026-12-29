use heya_base::{Timestamp, db, keys, outbound, storage};

pub mod accelerator;
pub mod account;
pub mod background;
pub mod http;
pub mod library;
pub mod rights;
pub mod smb;

pub fn json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    serde_json::to_writer_pretty(std::io::stdout().lock(), value)?;
    println!();
    Ok(())
}

pub mod catalog;
pub mod settings;
