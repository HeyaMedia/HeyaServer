use std::{io, net::SocketAddr};

use anyhow::Result;
use clap::{
    Parser, Subcommand,
    builder::{Styles, styling::AnsiColor},
};
use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Yellow.on_default().bold())
    .usage(AnsiColor::Yellow.on_default().bold())
    .literal(AnsiColor::Cyan.on_default().bold())
    .placeholder(AnsiColor::Blue.on_default());

#[derive(Parser)]
#[command(
    name = "heya",
    version = crate::VERSION,
    about = "Heya media server",
    styles = STYLES,
    after_help = "Set HEYA_DATABASE_URL for database commands. Run migrate once before starting the service."
)]
pub struct Cli {
    /// Write structured JSON logs to stderr.
    #[arg(long, global = true, env = "HEYA_LOG_JSON")]
    log_json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Discover local FFmpeg devices without connecting to PostgreSQL.
    Hardware,
    /// Print a support report without paths, account names or secrets.
    Doctor,
    /// Check database identity, migrations, disk reserve and required roles.
    Ready {
        /// Require a recent worker heartbeat.
        #[arg(long)]
        worker: bool,
        /// Require a recent scheduler heartbeat.
        #[arg(long)]
        cron: bool,
    },
    /// Guide the first administrator through setup after migration.
    Setup,
    /// Inspect and revoke sign-ins.
    Session {
        #[command(subcommand)]
        action: crate::operations::Session,
    },
    /// Inspect music and manage sonic analysis.
    Sonic {
        #[command(subcommand)]
        action: crate::sonic::Command,
    },
    /// Manage local accounts and library access.
    User {
        #[command(subcommand)]
        action: crate::account::Command,
    },
    /// Register local and read-only SMB media directories and inspect scans.
    Library {
        #[command(subcommand)]
        action: crate::library::Command,
    },
    /// Inspect the job queues. Commands cannot pause or resume them.
    Queues {
        #[command(subcommand)]
        action: Queues,
    },
    /// Query the catalogue or manage local metadata bindings.
    Metadata(crate::metadata::Metadata),
    /// Serve the API and local documentation.
    Serve {
        /// HTTP socket address.
        #[arg(long, env = "HEYA_LISTEN", default_value = "127.0.0.1:3070")]
        listen: SocketAddr,
        /// Process River jobs alongside HTTP.
        #[arg(long, env = "HEYA_WORKER")]
        worker: bool,
        /// Run the UTC scheduler alongside HTTP.
        #[arg(long, env = "HEYA_CRON")]
        cron: bool,
        /// Serve the browser client from this directory. Off when unset or empty.
        #[arg(long, env = "HEYA_WEB_DIR")]
        web_dir: Option<std::ffi::OsString>,
    },
    /// Be the clock that `AirPlay` speakers follow. It needs UDP ports 319 and
    /// 320 in the network of the speakers, and no database.
    Clock {
        /// Where servers ask for the time. They name it in `HEYA_CLOCK`.
        #[arg(long, env = "HEYA_CLOCK_LISTEN", default_value = "0.0.0.0:3073")]
        listen: SocketAddr,
        /// Where speakers see this computer. Needed when servers use another address.
        #[arg(long, env = "HEYA_CLOCK_ADDRESS")]
        address: Option<std::net::Ipv4Addr>,
    },
    /// Process queued jobs until interrupted.
    Worker {
        /// Schedule recurring work alongside the queue worker.
        #[arg(long, env = "HEYA_CRON")]
        cron: bool,
    },
    /// Run the UTC scheduler or manage recurring jobs.
    #[command(alias = "scheduler")]
    Cron {
        #[command(subcommand)]
        action: Option<crate::scheduler::Command>,
    },
    /// Apply embedded database and River migrations.
    Migrate,
    /// Copy the stopped 0217 database into the new server schema.
    Transfer,
    /// Inspect the service, queue and recurring jobs.
    Stats {
        /// Print machine-readable results.
        #[arg(long)]
        json: bool,
    },
    /// Enqueue one diagnostic job to verify a worker.
    QueuePing,
    /// Print the OpenAPI contract without opening the database.
    Openapi,
}

#[derive(Subcommand)]
pub enum Queues {
    /// Show each queue with its job counts and whether it is paused.
    List,
}

impl Cli {
    pub fn logging(&self) -> Result<()> {
        let filter = crate::journal::filter()?;
        let lines = tracing_subscriber::fmt::layer().with_writer(io::stderr);
        let lines = if self.log_json {
            lines.json().boxed()
        } else {
            lines.compact().boxed()
        };
        tracing_subscriber::registry()
            .with(filter)
            .with(lines)
            .with(crate::journal::Journal)
            .init();
        Ok(())
    }
}

pub use heya_server_media::json;

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    #[test]
    fn valid_cli() {
        super::Cli::command().debug_assert();
    }
}
