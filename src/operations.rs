//! Local operator commands. Never include a connection string or a raw driver error in a support report.
use std::{io::{self, Write}, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use sqlx::PgPool;
use tokio::{process::Command, time::timeout};
use uuid::Uuid;

use crate::{account, cli, db, diagnostics, storage};

#[derive(Subcommand)]
pub enum Session {
    /// Show active sign-ins for one account without bearer tokens.
    List { name: String },
    /// End one sign-in and its playback tickets by session ID.
    Revoke { id: Uuid },
    /// End every sign-in for an account without changing its password.
    RevokeAll { name: String },
}

pub async fn sessions(pool: &PgPool, action: Session) -> Result<()> {
    let mut tx = pool.begin().await?;
    let count = match action {
        Session::List { name } => {
            let rows: Vec<serde_json::Value> = sqlx::query_scalar(
                "SELECT jsonb_build_object('id',s.id,'client',s.client_name,
                 'created_at',s.created_at,'expires_at',s.expires_at)
                 FROM login_session s JOIN account a ON a.id=s.account_id
                 WHERE a.username=$1 AND s.expires_at>now() ORDER BY s.created_at DESC",
            )
            .bind(name)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            return cli::json(&rows);
        }
        Session::Revoke { id } => {
            let result = sqlx::query("DELETE FROM login_session WHERE id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            ensure!(result.rows_affected() == 1, "unknown session");
            1
        }
        Session::RevokeAll { name } => {
            let id: Uuid = sqlx::query_scalar("SELECT id FROM account WHERE username=$1 FOR UPDATE")
                .bind(name)
                .fetch_optional(&mut *tx)
                .await?
                .context("unknown account")?;
            sqlx::query("DELETE FROM login_session WHERE account_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
        }
    };
    tx.commit().await?;
    println!("Revoked {count} session(s).");
    Ok(())
}

pub async fn setup(pool: &PgPool) -> Result<()> {
    let populated: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM account)")
        .fetch_one(pool)
        .await?;
    ensure!(!populated, "accounts exist already. Use `user list` or `user promote`.");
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
    ensure!(!name.is_empty() && !name.contains(char::is_control), "invalid name");
    let password = rpassword::prompt_password("New password (12–1024 UTF-8 bytes): ")?;
    account::validate_new_password(&password)?;
    ensure!(password == rpassword::prompt_password("Repeat password: ")?, "passwords differ");
    let hash = account::hash(&password)?;
    // Never hold a database lock while waiting for terminal input.
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE account IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let inserted = sqlx::query(
        "INSERT INTO account(username,password_hash,is_admin)
         SELECT $1,$2,true WHERE NOT EXISTS (SELECT FROM account)",
    )
    .bind(name)
    .bind(hash)
    .execute(&mut *tx)
    .await?;
    ensure!(inserted.rows_affected() == 1, "another operator created an account");
    tx.commit().await?;
    println!("Administrator created. Run `heya serve --worker --cron` and sign in locally.");
    println!("Add a library in Administration, then grant access with `heya user grant <name> <library>`.");
    Ok(())
}

pub async fn support(command: cli::Command) -> Result<()> {
    let pool = db::connect().await.map_err(|_| anyhow::anyhow!("database unavailable"))?;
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
                sqlx::query_as("SELECT count(*) FILTER (WHERE worker), count(*) FILTER (WHERE cron)
                    FROM service_instance WHERE seen_at >= now() - interval '20 seconds'")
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
    let Some(value) = std::env::var_os("HEYA_MIN_FREE_MIB") else { return Ok(()) };
    let minimum: u64 = value.to_str().and_then(|s| s.parse().ok()).context("invalid HEYA_MIN_FREE_MIB")?;
    if minimum == 0 { return Ok(()) }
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
        .await.context("disk check timed out")?.context("disk check unavailable")?;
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
    ensure!(available.context("unrecognized disk report")? >= minimum, "data volume below HEYA_MIN_FREE_MIB");
    Ok(())
}

pub async fn disk_guard(stop: tokio_util::sync::CancellationToken) -> Result<()> {
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(30)) => check_space().await?,
        }
    }
}
