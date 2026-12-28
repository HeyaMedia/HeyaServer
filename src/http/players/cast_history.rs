//! Per-account sightings of casting devices. The player list sends no addresses.
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
};

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::Session;

#[derive(Serialize, JsonSchema)]
pub(super) struct SeenCastDevice {
    name: String,
    seen_at: DateTime<Utc>,
}

/// The player and sign-in use the same ID in every app of the account.
pub(in crate::http) fn cast_player_id(account: Uuid, key: &str) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"heya.cast.player:");
    hash.update(account.as_bytes());
    hash.update(key.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// Called only for devices accepted from a home report. Manual entries and
/// other accounts' reports never count as a sighting.
pub(in crate::http) async fn remember_cast_sightings(
    pool: &PgPool,
    account: Uuid,
    keys: &[String],
) -> sqlx::Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO cast_device_seen AS s (account_id, device_id)
         SELECT $1,id FROM cast_devices WHERE device_key=ANY($2) ORDER BY id
         ON CONFLICT (account_id,device_id) DO UPDATE SET seen_at=now()
         WHERE s.seen_at<now()-interval '10 minutes'",
    )
    .bind(account)
    .bind(keys)
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn seen(pool: &PgPool, session: &Session) -> sqlx::Result<Vec<SeenCastDevice>> {
    let devices: Vec<(String, String, String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT d.device_key,d.name,host(d.address),s.seen_at
         FROM cast_devices d
         LEFT JOIN cast_device_seen s ON s.device_id=d.id AND s.account_id=$1
         WHERE $2 OR d.everyone OR EXISTS (SELECT FROM cast_device_accounts a
             WHERE a.device_id=d.id AND a.account_id=$1)",
    )
    .bind(session.user)
    .bind(session.admin)
    .fetch_all(pool)
    .await?;
    if devices.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = devices
        .iter()
        .map(|(key, _, _, _)| cast_player_id(session.user, key))
        .collect();
    // A prior player session also counts, including ones from before sightings
    // were tracked. Its ID is tied to both this device and this account.
    let used: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT id,last_seen_at FROM account_sessions WHERE account_id=$1 AND id=ANY($2)",
    )
    .bind(session.user)
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let used: HashMap<_, _> = used.into_iter().collect();
    let mut history: Vec<_> = devices
        .into_iter()
        .zip(ids)
        .filter_map(|((key, name, address, seen), id)| {
            let when = seen.max(used.get(&id).copied())?;
            let shown = if session.admin || !names_address(&name, &address) {
                name.clone()
            } else if key.starts_with("airplay:") {
                "AirPlay".to_owned()
            } else {
                "Chromecast".to_owned()
            };
            Some((
                (address, name),
                SeenCastDevice {
                    name: shown,
                    seen_at: when,
                },
            ))
        })
        .collect();
    history.sort_by(|(_, a), (_, b)| b.seen_at.cmp(&a.seen_at).then(a.name.cmp(&b.name)));
    let mut same_device = HashSet::new();
    Ok(history
        .into_iter()
        .filter_map(|(key, device)| same_device.insert(key).then_some(device))
        .take(20)
        .collect())
}

fn names_address(name: &str, address: &str) -> bool {
    name.contains(address)
        || name.split_whitespace().any(|token| {
            let token = token.trim_matches(['(', ')', '[', ']', ',']);
            token.parse::<IpAddr>().is_ok() || token.parse::<SocketAddr>().is_ok()
        })
}
