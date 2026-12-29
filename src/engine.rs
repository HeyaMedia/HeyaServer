pub use heya_base::addresses;
pub use heya_server_media::accelerator;
pub use heya_server_media::account;
pub use heya_server_media::background;
mod cli;
pub use heya_base::db;
pub mod diagnostics;
pub use heya_analysis::faces;
mod first_start;
pub mod http;
pub mod jobs;
pub use heya_base::journal;
pub use heya_base::keys;
pub mod library;
pub mod metadata;
pub mod operations;
pub use heya_base::outbound;
pub use heya_base::pinned;
pub use heya_base::rounds;
pub use heya_server_media::rights;
pub mod runtime;
pub mod scheduler;
pub use heya_analysis::sonic;
pub use heya_imports::scrobble;
pub use heya_imports::services;
pub use heya_server_media::smb;
pub mod stats;
pub use heya_base::storage;
#[cfg(test)]
#[path = "../tests/service/postgres.rs"]
mod test_postgres;

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::{Cli, Command};
use sqlx::PgPool;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use heya_base::Timestamp;

pub const NAME: &str = "heya";
pub const TITLE: &str = "Heya media server";
pub const VERSION: &str = env!("HEYA_SERVER_VERSION");

pub fn serve(areas: http::Areas) -> Result<()> {
    http::install(areas);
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
        return (http::areas().metadata_command)(command).await;
    }
    if let Command::Clock { listen, address } = cli.command {
        tracing::info!(%listen, "a clock for AirPlay speakers");
        return tokio::select! {
            end = heya_airplay::clock::serve(listen, address) => end,
            () = shutdown() => Ok(()),
        };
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
        Command::Library { action } => (http::areas().library_command)(&pool, action).await?,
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

// Bind before starting background work. A failed role must not leave the
// other roles running and reporting a healthy process.
async fn run(
    pool: &PgPool,
    http: Option<(SocketAddr, Option<http::Web>)>,
    worker: bool,
    cron: bool,
) -> Result<()> {
    let serving = http.is_some();
    let development = runtime::development();
    if development {
        ensure!(
            !worker && !cron,
            "HEYA_DEVELOPMENT runs no worker and no scheduler"
        );
        db::share(pool).await?;
    }
    db::name_newer(pool).await?;
    first_start::check_data_folder()?;
    let stop = CancellationToken::new();
    let mut tasks = JoinSet::<Result<()>>::new();
    runtime::watch(stop.clone());
    if std::env::var_os("HEYA_MIN_FREE_MIB").is_some() {
        operations::check_space().await?;
        tasks.spawn(operations::disk_guard(stop.clone()));
    }
    if let Some((listen, web)) = http {
        let socket = tokio::net::TcpListener::bind(listen)
            .await
            .context("bind HTTP listener")?;
        first_start::prepare(pool).await?;
        http::announce_setup(pool).await?;
        // A process without a worker still needs the stored engine settings.
        jobs::settings::follow(pool);
        http::follow_networks(pool).await?;
        http::follow_certificate(pool).await?;
        http::listening(socket.local_addr()?);
        tokio::spawn(http::measure_folders());
        tokio::spawn(http::read_schedules(pool.clone()));
        tokio::spawn(sonic::index::keep(pool.clone()));
        let app = http::follow_joined_songs(
            pool.clone(),
            http::router(db::connect_for_pages().await?, web),
        );
        // A second server beside this one leaves what plays already to the first.
        let casts = http::follow_casts(pool.clone(), stop.clone(), !development);
        tasks.spawn(async move {
            casts.await;
            Ok(())
        });
        // The server that owns the database does these. A second one would send
        // everybody out of the rooms and mix its load into the history.
        if !development {
            http::follow_domain(pool);
            http::recall_playbacks(pool).await;
            let announcement =
                http::announce_on_network(pool.clone(), socket.local_addr()?, stop.clone());
            tasks.spawn(async move {
                announcement.await;
                Ok(())
            });
            let port = http::follow_router(pool.clone(), stop.clone());
            tasks.spawn(async move {
                port.await;
                Ok(())
            });
            let (own, end) = (pool.clone(), stop.clone());
            tasks.spawn(async move {
                scrobble::history::resume(&own, end).await;
                Ok(())
            });
            let (own, end) = (pool.clone(), stop.clone());
            tasks.spawn(async move {
                runtime::guarded("rooms", || http::keep_rooms(own.clone(), end.clone())).await
            });
            let pauses = http::end_long_pauses(pool.clone(), stop.clone());
            tasks.spawn(async move {
                pauses.await;
                Ok(())
            });
            let load = http::record_load(pool.clone(), stop.clone());
            tasks.spawn(async move {
                load.await;
                Ok(())
            });
        }
        if outbound::offline() {
            tracing::info!("offline: no requests leave this computer");
        }
        tracing::info!(address = %socket.local_addr()?, version = VERSION, "serving {TITLE}");
        let serving = http::serve(socket, pool.clone(), app, stop.clone());
        tasks.spawn(async move {
            serving.await;
            Ok(())
        });
    }
    // The development server has no worker beside it that knows the series.
    if worker || development {
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            tokio::select! {
                () = end.cancelled() => {}
                () = metadata::read_artist_releases(&own) => {}
            }
            Ok(())
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            tokio::select! {
                () = end.cancelled() => Ok(()),
                read = (http::areas().read_performers)(&own) => read,
            }
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("music collections", || {
                library::music_collections::follow(own.clone(), end.clone())
            })
            .await
        });
    }
    if development {
        let own = pool.clone();
        let end = stop.clone();
        tasks.spawn(async move {
            tokio::select! {
                () = end.cancelled() => Ok(()),
                read = (http::areas().read_album_series)(&own) => read,
            }
        });
    }
    if worker {
        tasks.spawn(jobs::work(pool.clone(), stop.clone()));
        tasks.spawn(sonic::video_search::follow(pool.clone(), stop.clone()));
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("copies of a title", || {
                metadata::copies::follow(own.clone(), end.clone())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("streams of a title", || {
                library::title_streams::follow(own.clone(), end.clone())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("credits page", || {
                http::list_credits(own.clone(), end.clone())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("review groups", || {
                (http::areas().sort_reviews)(own.clone(), end.clone())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("sure suggestions", || {
                (http::areas().accept_sure)(own.clone(), end.clone())
            })
            .await
        });
    }
    if cron {
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("scheduler", || scheduler::run(own.clone(), end.clone())).await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("requests", || {
                http::follow_requests(own.clone(), end.clone())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("radio stations", || {
                http::keep_stations(own.clone(), end.clone())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("mixes", || async {
                http::keep_mixes(own.clone(), end.clone()).await;
                Ok(())
            })
            .await
        });
        let (own, end) = (pool.clone(), stop.clone());
        tasks.spawn(async move {
            runtime::guarded("podcast feeds", || {
                http::keep_podcasts(own.clone(), end.clone())
            })
            .await
        });
    }
    if !development {
        tasks.spawn(runtime::heartbeat(
            pool.clone(),
            stop.clone(),
            serving,
            worker,
            cron,
        ));
    }
    let (ordered, mut result) = tokio::select! {
        _ = shutdown() => (true, Ok(())),
        _ = runtime::restart_requested() => (true, Ok(())),
        Some(joined) = tasks.join_next() => (false, joined.unwrap_or_else(|error| Err(error.into()))),
    };
    stop.cancel();
    // Drain every role even if one of them failed or panicked.
    let drain = async {
        while let Some(joined) = tasks.join_next().await {
            let joined = joined.unwrap_or_else(|error| Err(error.into()));
            result = std::mem::replace(&mut result, Ok(())).and(joined);
        }
        // A short write to another service ends; a longer one is finished by
        // the next run. It has no time of its own: the whole drain, this wait
        // too, ends after the patience below, 10 or 12 seconds.
        services::write::settled().await;
    };
    // Event streams and downloads stay open. Clients connect again.
    // With the 5 seconds for leftover tasks this ends before the 20 after which
    // a supervisor kills, so jobs are handed back.
    let patience = if runtime::restarting() { 10 } else { 12 };
    if tokio::time::timeout(Duration::from_secs(patience), drain)
        .await
        .is_err()
    {
        tracing::info!("stopping with connections or jobs still open");
    }
    // Jobs that were cut short go back to their queue, so an ordered stop is
    // no failure of the server.
    if ordered && let Err(error) = result {
        tracing::warn!(%error, "a service did not stop in order");
        return Ok(());
    }
    result
}

/// Only the test harness holds a pipe open on stdin. Even SIGKILL closes its
/// writer. Use a cancellable read so a normal shutdown never waits for stdin.
#[cfg(unix)]
async fn test_parent_gone() {
    use std::os::fd::AsFd;
    use tokio::io::AsyncReadExt;

    if std::env::var("HEYA_TEST_PARENT_PIPE").as_deref() != Ok("1") {
        return std::future::pending().await;
    }
    let input = std::io::stdin().as_fd().try_clone_to_owned();
    let Ok(mut pipe) = input.and_then(tokio::net::unix::pipe::Receiver::from_owned_fd) else {
        return;
    };
    let _ = pipe.read(&mut [0]).await;
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM listener");
        tokio::select! {
            _ = term.recv() => {},
            () = test_parent_gone() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("draining active requests and jobs");
}
