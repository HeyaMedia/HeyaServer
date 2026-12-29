mod areas;

use anyhow::{Context, Result};
use clap::Parser;
use server::{
    TITLE, accelerator, account,
    cli::{self, Cli, Command},
    db, http, jobs, operations, run, runtime, scheduler, shutdown, sonic, stats,
};
use std::time::Duration;

fn main() -> Result<()> {
    http::install(areas::areas());
    let services = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Unoptimised builds need far more stack for each nested step.
        .thread_stack_size(8 << 20)
        .build()?;
    let result = services.block_on(start());
    // Leftover tasks own child processes, such as FFmpeg. Drop them first, but
    // do not wait for a blocked thread.
    services.shutdown_timeout(Duration::from_secs(5));
    if !runtime::restarting() {
        return result;
    }
    if let Err(error) = result {
        tracing::warn!(%error, "a service failed while it stopped");
    }
    runtime::replace()
}

async fn start() -> Result<()> {
    let cli = Cli::parse();
    if matches!(cli.command, Command::Doctor | Command::Ready { .. }) {
        // Keep driver logs and raw connection errors out of diagnostic output.
        return operations::support(cli.command).await;
    }
    cli.logging()?;
    if let Command::Sonic { action } = cli.command {
        return sonic::command(action).await;
    }
    if let Command::Hardware = cli.command {
        return cli::json(&accelerator::diagnostics().await);
    }
    if let Command::Openapi = cli.command {
        return cli::json(&http::documented().1);
    }
    if let Command::Metadata(command) = cli.command {
        return heya_matching::run(command, heya_library::reindex).await;
    }
    if let Command::Clock { listen, address } = cli.command {
        tracing::info!(%listen, "a clock for AirPlay speakers");
        return tokio::select! {
            end = heya_airplay::clock::serve(listen, address) => end,
            () = shutdown() => Ok(()),
        };
    }

    if let Command::Transfer = cli.command {
        return db::transfer_stopped().await;
    }
    let serves = matches!(
        cli.command,
        Command::Serve { .. } | Command::Worker { .. } | Command::Cron { action: None }
    );
    let pool = if serves {
        db::connect_for_work().await?
    } else {
        db::connect().await?
    };
    if let Command::Migrate = cli.command {
        db::migrate(&pool).await?;
        println!("{TITLE} · database up to date");
        return Ok(());
    }

    db::ready(&pool)
        .await
        .context("check the database and run `migrate`")?;
    let changes = matches!(
        cli.command,
        Command::Setup
            | Command::Session { .. }
            | Command::User { .. }
            | Command::Library { .. }
            | Command::Cron { action: Some(_) }
    );
    match cli.command {
        Command::Doctor | Command::Ready { .. } => unreachable!(),
        Command::Setup => operations::setup(&pool).await?,
        Command::Session { action } => operations::sessions(&pool, action).await?,
        Command::User { action } => account::command(&pool, action).await?,
        Command::Library { action } => {
            heya_library::command(&pool, action, heya_matching::merged_artists).await?
        }
        Command::Queues {
            action: cli::Queues::List,
        } => cli::json(&http::queue_states(&pool).await?)?,
        Command::Serve {
            listen,
            worker,
            cron,
            web_dir,
        } => {
            let web = web_dir
                .filter(|directory| !directory.is_empty())
                .map(|directory| http::Web::new(directory.as_ref()))
                .transpose()?;
            run(&pool, Some((listen, web)), worker, cron).await?;
        }
        Command::Worker { cron } => run(&pool, None, true, cron).await?,
        Command::Cron { action: None } => run(&pool, None, false, true).await?,
        Command::Cron {
            action: Some(action),
        } => scheduler::command(&pool, action).await?,
        Command::QueuePing => {
            let id = jobs::ping(pool.clone()).await?;
            println!("Queued probe {id}");
        }
        Command::Stats { json } => {
            let stats = stats::read(&pool).await?;
            if json {
                cli::json(&stats)?;
            } else {
                stats.print();
            }
        }
        Command::Sonic { .. }
        | Command::Transfer
        | Command::Migrate
        | Command::Openapi
        | Command::Clock { .. }
        | Command::Hardware
        | Command::Metadata(_) => {
            unreachable!()
        }
    }
    if changes {
        // The open clients of administrators read again what they show.
        http::tell_administrators(&pool, "/v1/admin").await;
    }
    tokio::time::timeout(Duration::from_secs(5), pool.close()).await?;
    Ok(())
}
