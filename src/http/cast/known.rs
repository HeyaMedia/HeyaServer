//! The devices that the server remembers, and which accounts may use them.
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use serde_json::json;
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;

use super::{
    Device, Repeat, State,
    link::{DEVICE, Link, RECEIVER},
};

const DISCOVERY: &str = "urn:x-cast:com.google.cast.receiver.discovery";
/// Somebody waits at a button.
const PATIENCE: Duration = Duration::from_secs(5);
/// The part of [`PATIENCE`] for the name, which not every device tells.
const NAME: Duration = Duration::from_millis(1500);
/// More than any home has. Beyond it a report adds nothing here.
const MOST: i64 = 500;

#[derive(sqlx::FromRow)]
struct Row {
    device_key: String,
    name: String,
    model: String,
    address: String,
    port: i32,
    shows_video: bool,
    by_hand: bool,
    allowed: bool,
}

/// Take from the report of an app what its account may use, remember it, and
/// add the devices typed by hand.
pub(super) async fn allowed(
    pool: &PgPool,
    account: Uuid,
    admin: bool,
    found: Vec<Device>,
) -> sqlx::Result<Vec<Device>> {
    // Unknown devices may only be introduced by accounts that are permitted to
    // cast (administrators, any account while no device restrictions exist, or
    // accounts allowed on at least one device).
    let may_cast: bool = sqlx::query_scalar(
        "SELECT $2 OR NOT EXISTS (SELECT FROM cast_devices)
             OR EXISTS (
                 SELECT FROM cast_devices d
                 WHERE d.everyone OR EXISTS (
                     SELECT FROM cast_device_accounts a
                     WHERE a.device_id=d.id AND a.account_id=$1
                 )
             )",
    )
    .bind(account)
    .bind(admin)
    .fetch_one(pool)
    .await?;
    let keys: Vec<_> = found.iter().map(|d| d.key.clone()).collect();
    let ips: Vec<_> = found.iter().map(|d| d.address.ip().to_string()).collect();
    let ports: Vec<_> = found.iter().map(|d| i32::from(d.address.port())).collect();
    let known: Vec<Row> = sqlx::query_as(
        "SELECT d.device_key,d.name,d.model,host(d.address) AS address,d.port,d.shows_video,
                d.by_hand,$2 OR d.everyone OR EXISTS (SELECT FROM cast_device_accounts a
                    WHERE a.device_id=d.id AND a.account_id=$1) AS allowed
         FROM cast_devices d
         WHERE d.device_key IN (SELECT unnest($3::text[])) OR d.by_hand
            OR (d.address,d.port) IN (SELECT a::inet,p FROM unnest($4::text[],$5::int[]) t(a,p))
         ORDER BY d.device_key",
    )
    .bind(account)
    .bind(admin)
    .bind(&keys)
    .bind(&ips)
    .bind(&ports)
    .fetch_all(pool)
    .await?;
    let at = |row: &Row| {
        let ip: IpAddr = row.address.parse().ok()?;
        Some(SocketAddr::new(ip, u16::try_from(row.port).ok()?))
    };
    let mut devices = Vec::with_capacity(found.len());
    let mut to_remember = Vec::new();
    for mut device in found {
        let matching: Vec<&Row> = known
            .iter()
            .filter(|row| row.device_key == device.key || at(row) == Some(device.address))
            .collect();
        // Another key does not open a device that the account may not use.
        if matching.iter().any(|row| !row.allowed) {
            continue;
        }
        if let Some(manual) = matching.iter().find(|row| row.by_hand) {
            // Administrator-entered devices keep their configured address/port
            // and are never overwritten by nearby reports.
            let Some(address) = at(manual).filter(|addr| super::at_home(addr.ip())) else {
                continue;
            };
            device.address = address;
            devices.push(device);
            continue;
        }
        if !super::standard_port(device.air(), device.address.port()) {
            continue;
        }
        if matching.is_empty() && !may_cast {
            continue;
        }
        to_remember.push(device.clone());
        devices.push(device);
    }
    remember(pool, &to_remember).await?;
    let seen: Vec<_> = devices.iter().map(|device| device.key.clone()).collect();
    super::players::remember_cast_sightings(pool, account, &seen).await?;
    for row in known.iter().filter(|row| row.by_hand && row.allowed) {
        let Some(address) = at(row).filter(|addr| super::at_home(addr.ip())) else {
            continue;
        };
        let there = |d: &Device| d.key == row.device_key || d.address == address;
        if !devices.iter().any(there) {
            devices.push(Device {
                key: row.device_key.clone(),
                name: row.name.clone(),
                model: row.model.clone(),
                video: row.shows_video,
                state: State::Ready,
                repeat: Repeat::Off,
                dj: false,
                tracks: None,
                address,
                seen: HashMap::new(),
            });
        }
    }
    Ok(devices)
}

async fn remember(pool: &PgPool, devices: &[Device]) -> sqlx::Result<()> {
    if devices.is_empty() {
        return Ok(());
    }
    let mut keys = std::collections::HashSet::new();
    let devices: Vec<_> = devices.iter().filter(|d| keys.insert(&d.key)).collect();
    // Apps report every few minutes, so only news is written. Administrator-
    // entered rows (`by_hand`) are never overwritten by app reports.
    sqlx::query(
        "INSERT INTO cast_devices AS d (device_key,name,model,address,port,shows_video)
         SELECT k,n,m,a::inet,p,v
         FROM unnest($1::text[],$2::text[],$3::text[],$4::text[],$5::int[],$6::bool[])
              t(k,n,m,a,p,v)
         WHERE (SELECT count(*) FROM cast_devices)<$7
            OR EXISTS (SELECT FROM cast_devices WHERE device_key=k AND NOT by_hand)
         ORDER BY k
         ON CONFLICT (device_key) DO UPDATE SET name=excluded.name,model=excluded.model,
             address=excluded.address,port=excluded.port,shows_video=excluded.shows_video,
             seen_at=now()
         WHERE NOT d.by_hand
           AND (d.seen_at<now()-interval '1 hour'
             OR (d.name,d.model,d.address,d.port,d.shows_video) IS DISTINCT FROM
                (excluded.name,excluded.model,excluded.address,excluded.port,excluded.shows_video))",
    )
    .bind(devices.iter().map(|d| d.key.clone()).collect::<Vec<_>>())
    .bind(devices.iter().map(|d| d.name.clone()).collect::<Vec<_>>())
    .bind(devices.iter().map(|d| d.model.clone()).collect::<Vec<_>>())
    .bind(
        devices
            .iter()
            .map(|d| d.address.ip().to_string())
            .collect::<Vec<_>>(),
    )
    .bind(
        devices
            .iter()
            .map(|d| i32::from(d.address.port()))
            .collect::<Vec<_>>(),
    )
    .bind(devices.iter().map(|d| d.video).collect::<Vec<_>>())
    .bind(MOST)
    .execute(pool)
    .await?;
    // A device of a guest, or one that is gone. A limit on it is kept.
    sqlx::query(
        "DELETE FROM cast_devices
         WHERE everyone AND NOT by_hand AND seen_at<now()-interval '90 days'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Only check receivers the account knows, on the request's local subnet.
/// Check the stored standard port and send no command over the connection.
pub(super) async fn check_recent(
    pool: &PgPool,
    account: Uuid,
    admin: bool,
    from: IpAddr,
    found: &mut Vec<Device>,
) -> sqlx::Result<()> {
    use futures_util::{StreamExt, stream};
    use std::time::Duration;
    use tokio::{net::TcpStream, time::timeout};

    let rows: Vec<(String, String, String, String, i32, bool, bool)> = sqlx::query_as(
        "SELECT d.device_key,d.name,d.model,host(d.address),d.port,d.shows_video,s.device_id IS NOT NULL
         FROM cast_devices d
         LEFT JOIN cast_device_seen s ON s.device_id=d.id AND s.account_id=$1
         WHERE NOT d.by_hand AND d.seen_at>now()-interval '90 days'
           AND ($2 OR ((d.everyone OR EXISTS (SELECT FROM cast_device_accounts a
               WHERE a.device_id=d.id AND a.account_id=$1))
               AND NOT EXISTS (SELECT FROM cast_devices other
                   WHERE other.address=d.address AND other.port=d.port AND NOT other.everyone
                     AND NOT EXISTS (SELECT FROM cast_device_accounts a
                         WHERE a.device_id=other.id AND a.account_id=$1))))
         ORDER BY d.seen_at DESC",
    )
    .bind(account)
    .bind(admin)
    .fetch_all(pool)
    .await?;
    let candidates: Vec<_> = rows
        .into_iter()
        .filter_map(|(key, name, model, host, port, video, seen)| {
            let at = SocketAddr::new(host.parse().ok()?, u16::try_from(port).ok()?);
            let air = key.starts_with(super::air::KEY);
            if !super::at_home(at.ip())
                || crate::outbound::blocked(&at.ip().to_string())
                || !same_network(from, at.ip())
                || !super::standard_port(air, at.port())
                || air && !video && super::air::clock().is_none()
                || found
                    .iter()
                    .any(|device| device.key == key || device.address == at)
            {
                return None;
            }
            let device = Device {
                key,
                name,
                model,
                video,
                state: State::Ready,
                repeat: Repeat::Off,
                dj: false,
                tracks: None,
                address: at,
                seen: HashMap::new(),
            };
            // A current announcement proves the receiver's presence even when
            // this account has only ever seen it on the other transport.
            let present = found
                .iter()
                .any(|other| other.same_host(&device) && other.protocol() != device.protocol());
            Some((device, seen || present))
        })
        .collect();
    let used_ids: Vec<_> = candidates
        .iter()
        .filter(|(_, seen)| !seen)
        .map(|(device, _)| device.player(account))
        .collect();
    let used: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM account_sessions WHERE account_id=$1 AND id=ANY($2)")
            .bind(account)
            .bind(&used_ids)
            .fetch_all(pool)
            .await?;
    let checked = stream::iter(candidates)
        .filter_map(|(device, seen)| {
            std::future::ready((seen || used.contains(&device.player(account))).then_some(device))
        })
        .take(8)
        .map(|device| async move {
            timeout(
                Duration::from_millis(450),
                TcpStream::connect(device.address),
            )
            .await
            .is_ok_and(|answer| answer.is_ok())
            .then_some(device)
        })
        .buffer_unordered(4)
        .filter_map(std::future::ready)
        .collect::<Vec<_>>()
        .await;
    found.extend(checked);
    Ok(())
}

fn same_network(a: IpAddr, b: IpAddr) -> bool {
    match (a.to_canonical(), b.to_canonical()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a.octets()[..3] == b.octets()[..3],
        (IpAddr::V6(a), IpAddr::V6(b)) => a.octets()[..8] == b.octets()[..8],
        _ => false,
    }
}

/// What a device says about itself.
pub(in crate::http) struct About {
    pub(in crate::http) key: String,
    pub(in crate::http) name: String,
    pub(in crate::http) model: String,
    pub(in crate::http) video: bool,
}

/// The same device has its key with or without dashes.
pub(super) fn key(text: &str) -> String {
    text.trim().replace('-', "").to_lowercase()
}

/// Ask who is at this address. None when it is no Chromecast.
pub(in crate::http) async fn look(at: SocketAddr) -> Option<About> {
    let ask = async {
        let mut link = Link::open(at).await?;
        let status = json!({"type": "GET_STATUS"});
        let right = |body: &serde_json::Value| body["type"] == "RECEIVER_STATUS";
        link.answer((DEVICE, RECEIVER), status, PATIENCE, right)
            .await?;
        let info = json!({"type": "GET_DEVICE_INFO"});
        let right = |body: &serde_json::Value| body["deviceId"].is_string();
        let info = link.answer((DEVICE, DISCOVERY), info, NAME, right).await;
        anyhow::Ok(info.unwrap_or_default())
    };
    let info = timeout(PATIENCE, ask).await.ok()?.ok()?;
    let text = |name: &str| {
        let text = info[name].as_str().unwrap_or_default().trim();
        text.chars().take(80).collect::<String>()
    };
    let or = |text: String, other: String| if text.is_empty() { other } else { text };
    Some(About {
        key: or(key(&text("deviceId")), at.to_string()),
        name: or(text("friendlyName"), format!("Chromecast {}", at.ip())),
        model: text("deviceModel"),
        // The first bit stands for a picture.
        video: info["deviceCapabilities"]
            .as_u64()
            .is_none_or(|all| all & 1 == 1),
    })
}
