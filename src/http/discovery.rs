//! Announce the server on the local network as `_heya._tcp`, so that clients
//! find it without an address. Off by default. The announcement holds the name
//! of the computer, its addresses and the port, and nothing about the server.

use std::{
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// The server setting. `true` announces.
pub(super) const SETTING: &str = "lan_announcement";
const SERVICE: &str = "_heya._tcp.local.";

static ANNOUNCING: AtomicBool = AtomicBool::new(false);

pub(super) fn announcing() -> bool {
    ANNOUNCING.load(Ordering::Relaxed)
}

/// The name that clients see.
pub(super) fn name() -> String {
    let host = sysinfo::System::host_name().unwrap_or_default();
    let host = host.split('.').next().unwrap_or_default();
    // One DNS label holds 63 bytes.
    let mut name: String = host.chars().filter(|c| !c.is_control()).collect();
    while name.len() > 58 {
        name.pop();
    }
    if name.is_empty() { "heya".into() } else { name }
}

pub(super) async fn enabled(pool: &PgPool) -> sqlx::Result<bool> {
    // An offline server is not announced, whatever the setting says.
    if crate::outbound::offline() {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM config WHERE account_id IS NULL AND key=$1 AND value='true')",
    )
    .bind(SETTING)
    .fetch_one(pool)
    .await
}

struct Announcement {
    daemon: ServiceDaemon,
    service: String,
}

impl Announcement {
    fn start(listen: SocketAddr) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        // On the loopback interface it would offer every address of the
        // computer, also those of its virtual networks.
        daemon.disable_interface(vec![IfKind::LoopbackV4, IfKind::LoopbackV6])?;
        let ip = listen.ip();
        if ip == IpAddr::from([0, 0, 0, 0]) {
            daemon.disable_interface(IfKind::IPv6)?;
        }
        let name = name();
        // A name of its own, so that it does not claim the computer's.
        let host = format!("heya-{}.local.", name.replace(' ', "-"));
        let address = if ip.is_unspecified() {
            String::new()
        } else {
            ip.to_string()
        };
        let mut service = ServiceInfo::new(
            SERVICE,
            &name,
            &host,
            address,
            listen.port(),
            None::<std::collections::HashMap<String, String>>,
        )?;
        if ip.is_unspecified() {
            service = service.enable_addr_auto();
        }
        let announced = service.get_fullname().to_owned();
        daemon.register(service)?;
        Ok(Self {
            daemon,
            service: announced,
        })
    }

    /// Say goodbye, so that clients forget the server at once.
    async fn stop(self) {
        if let Ok(done) = self.daemon.unregister(&self.service) {
            let _ = tokio::task::spawn_blocking(move || done.recv_timeout(Duration::from_secs(2)))
                .await;
        }
        let _ = self.daemon.shutdown();
    }
}

/// Follow the setting until the server stops. A server that only this computer
/// reaches is never announced.
pub(crate) async fn announce(pool: PgPool, listen: SocketAddr, stop: CancellationToken) {
    let mut current: Option<Announcement> = None;
    loop {
        match enabled(&pool).await {
            Ok(wanted) => {
                let wanted = wanted && !listen.ip().is_loopback();
                if wanted && current.is_none() {
                    match Announcement::start(listen) {
                        Ok(started) => current = Some(started),
                        Err(error) => {
                            tracing::warn!(%error, "could not announce the server on the network");
                        }
                    }
                } else if !wanted && let Some(running) = current.take() {
                    running.stop().await;
                }
                ANNOUNCING.store(current.is_some(), Ordering::Relaxed);
            }
            Err(error) => tracing::warn!(%error, "could not read the announcement setting"),
        }
        tokio::select! {
            () = stop.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
    if let Some(running) = current {
        running.stop().await;
    }
    ANNOUNCING.store(false, Ordering::Relaxed);
}
