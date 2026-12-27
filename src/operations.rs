//! Local operator commands. Never include a connection string or a raw driver error in a support report.
use std::{
    io::{self, Write},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use sqlx::PgPool;
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

use crate::{account, cli, db, diagnostics, storage};

#[derive(Subcommand)]
pub enum Session {
    /// Show active sign-ins and API tokens for one account without bearer tokens.
    List { name: String },
    /// End one sign-in or API token and its playback tickets by session ID.
    Revoke { id: Uuid },
    /// End every sign-in and API token for an account without changing its password.
    RevokeAll { name: String },
}

pub async fn sessions(pool: &PgPool, action: Session) -> Result<()> {
    let mut tx = pool.begin().await?;
    let count = match action {
        Session::List { name } => {
            #[derive(sqlx::FromRow, serde::Serialize)]
            struct SignIn {
                id: Uuid,
                client: Option<String>,
                created_at: crate::Timestamp,
                last_seen_at: crate::Timestamp,
                expires_at: crate::Timestamp,
                api_token: bool,
            }
            let rows = sqlx::query_as::<_, SignIn>(
                "SELECT s.id,s.device_name AS client,s.created_at,s.last_seen_at,s.expires_at,s.api_token
                 FROM account_sessions s JOIN accounts a ON a.id=s.account_id
                 WHERE a.username=$1 AND s.revoked_at IS NULL AND s.expires_at>now()
                 ORDER BY s.created_at DESC",
            )
            .bind(name)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            return cli::json(&rows);
        }
        Session::Revoke { id } => {
            let count = account::revoke(&mut *tx, account::Revoke::One { id, owner: None }).await?;
            ensure!(count == 1, "unknown session");
            1
        }
        Session::RevokeAll { name } => {
            let id: Uuid =
                sqlx::query_scalar("SELECT id FROM accounts WHERE username=$1 FOR UPDATE")
                    .bind(name)
                    .fetch_optional(&mut *tx)
                    .await?
                    .context("unknown account")?;
            account::revoke(&mut *tx, account::Revoke::All(id)).await?
        }
    };
    tx.commit().await?;
    println!("Revoked {count} session(s).");
    Ok(())
}

pub async fn setup(pool: &PgPool) -> Result<()> {
    let populated: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM accounts)")
        .fetch_one(pool)
        .await?;
    ensure!(
        !populated,
        "accounts exist already. Use `user list` or `user promote`."
    );
    let root = storage::dir("");
    std::fs::create_dir_all(&root).context("create the data directory")?;
    drop(tempfile::tempfile_in(root).context("check data directory write access")?);
    check_space().await?;
    eprintln!("Create the first administrator. Library access requires a separate grant.");
    eprint!("Administrator name: ");
    io::stderr().flush()?;
    let mut name = String::new();
    io::stdin().read_line(&mut name)?;
    let name = name.trim();
    ensure!(account::valid_username(name), account::USERNAME_RULE);
    let password = rpassword::prompt_password("New password (at most 1024 UTF-8 bytes): ")?;
    account::validate_new_password(&password)?;
    ensure!(
        password == rpassword::prompt_password("Repeat password: ")?,
        "passwords differ"
    );
    let hash = account::hash(&password)?;
    // Never hold a database lock while waiting for terminal input.
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let id: Option<uuid::Uuid> = sqlx::query_scalar(
        "INSERT INTO accounts(username,password_hash,is_admin)
         SELECT $1,$2,true WHERE NOT EXISTS (SELECT FROM accounts) RETURNING id",
    )
    .bind(name)
    .bind(hash)
    .fetch_optional(&mut *tx)
    .await?;
    let id = id.context("another operator created an account")?;
    crate::rights::set_all_libraries(&mut tx, id, true).await?;
    crate::library::markers::online::start_enabled(&mut tx).await?;
    db::audit_by(
        &mut tx,
        db::By::CommandLine(name),
        "account.first_administrator",
        "account",
        id,
    )
    .await?;
    tx.commit().await?;
    println!("Administrator created. Run `heya serve --worker --cron` and sign in locally.");
    println!(
        "Intro and credits times come from TheIntroDB and AniSkip. They see the titles in your video libraries and this server's address. You can turn this off in Administration, under Skip intro/credits."
    );
    println!("Add a library in Administration. This account may open all libraries.");
    Ok(())
}

pub async fn support(command: cli::Command) -> Result<()> {
    let pool = db::connect()
        .await
        .map_err(|_| anyhow::anyhow!("database unavailable"))?;
    timeout(Duration::from_secs(5), db::ready(&pool))
        .await
        .context("database readiness timed out")?
        .map_err(|_| anyhow::anyhow!("check database identity, SQLx and River migrations"))?;
    match command {
        cli::Command::Doctor => {
            let report = diagnostics::report(&pool)
                .await
                .map_err(|_| anyhow::anyhow!("support report unavailable"))?;
            cli::json(&report)
        }
        cli::Command::Ready { worker, cron } => {
            check_space().await?;
            let (workers, schedulers): (i64, i64) = timeout(
                Duration::from_secs(3),
                sqlx::query_as(
                    "SELECT count(*) FILTER (WHERE 'worker'=ANY(string_to_array(role,'+'))),
                            count(*) FILTER (WHERE 'cron'=ANY(string_to_array(role,'+')))
                     FROM service_status WHERE last_heartbeat_at >= now() - interval '20 seconds'",
                )
                .fetch_one(&pool),
            )
            .await
            .context("role check timed out")?
            .map_err(|_| anyhow::anyhow!("role check unavailable"))?;
            ensure!(!worker || workers > 0, "no recent worker heartbeat");
            ensure!(!cron || schedulers > 0, "no recent scheduler heartbeat");
            println!("Ready. Workers {workers}, schedulers {schedulers}.");
            Ok(())
        }
        _ => bail!("unsupported diagnostic command"),
    }
}

// A configured reserve is an admission condition. Never remove media or caches to recover space.
pub async fn check_space() -> Result<()> {
    let minimum = minimum_free_mib()?;
    if minimum > 0 {
        ensure!(
            available_mib().await? >= minimum,
            "data volume below HEYA_MIN_FREE_MIB"
        );
    }
    Ok(())
}

fn minimum_free_mib() -> Result<u64> {
    let Some(value) = std::env::var_os("HEYA_MIN_FREE_MIB") else {
        return Ok(0);
    };
    value
        .to_str()
        .and_then(|s| s.parse().ok())
        .context("invalid HEYA_MIN_FREE_MIB")
}

async fn available_mib() -> Result<u64> {
    #[cfg(unix)]
    let mut probe = {
        let mut cmd = Command::new("df");
        cmd.env("LC_ALL", "C").arg("-Pk").arg(storage::dir(""));
        cmd
    };
    #[cfg(windows)]
    let mut probe = {
        let mut cmd = Command::new("powershell.exe");
        cmd.env("HEYA_VOLUME_PATH", storage::dir(""))
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "[math]::Floor((Get-Item -LiteralPath $env:HEYA_VOLUME_PATH -ErrorAction Stop).PSDrive.Free / 1MB)"]);
        cmd
    };
    let output = timeout(Duration::from_secs(3), probe.kill_on_drop(true).output())
        .await
        .context("disk check timed out")?
        .context("disk check unavailable")?;
    ensure!(output.status.success(), "cannot inspect data volume");
    let text = std::str::from_utf8(&output.stdout).context("invalid disk report")?;
    #[cfg(unix)]
    let available = text.lines().nth(1).and_then(|row| {
        // A filesystem label or mount path can contain spaces. Capacity follows available blocks.
        let fields: Vec<_> = row.split_whitespace().collect();
        fields.windows(2).find_map(|pair| {
            pair[1].strip_suffix('%')?.parse::<u64>().ok()?;
            Some(pair[0].parse::<u64>().ok()? / 1024)
        })
    });
    #[cfg(windows)]
    let available = text.trim().parse::<u64>().ok();
    available.context("unrecognized disk report")
}

/// Leave room for queued writes and interactive playback above the hard reserve.
/// Both media schedulers share one volume check per worker every 30 seconds.
pub(crate) async fn preparation_space() -> bool {
    use std::time::Instant;
    static LAST: tokio::sync::Mutex<Option<(Instant, bool)>> = tokio::sync::Mutex::const_new(None);
    let mut last = LAST.lock().await;
    if let Some((at, enough)) = *last
        && at.elapsed() < Duration::from_secs(30)
    {
        return enough;
    }
    let enough = match (minimum_free_mib(), available_mib().await) {
        (Ok(reserve), Ok(free)) => free >= reserve.saturating_add(2048),
        _ => false,
    };
    if !enough && last.is_none_or(|(_, previous)| previous) {
        tracing::warn!(
            "paused automatic artwork and video preparation until disk space is available"
        );
    } else if enough && last.is_some_and(|(_, previous)| !previous) {
        tracing::info!("resumed automatic artwork and video preparation");
    }
    *last = Some((Instant::now(), enough));
    enough
}

pub async fn disk_guard(stop: tokio_util::sync::CancellationToken) -> Result<()> {
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(30)) => check_space().await?,
        }
    }
}
