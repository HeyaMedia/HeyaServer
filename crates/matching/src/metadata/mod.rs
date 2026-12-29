//! Resolve saved matching requests and follow changes published by the metadata service.
use ::server::metadata::*;
use anyhow::{Context, Result};
use heya_metadata_client::{
    Read, Uuid,
    api::{LinkQuery, Search},
};
use heya_server_media::json;
type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

mod acoustic;
mod ahead;
mod album_editions;
mod artist_names;
mod barcode;
mod genres;
mod hierarchy;
mod items;
mod joint_artists;
mod kept;
mod listed;
mod music_credits;
mod music_facts;
mod music_series;
mod performers;
mod person_join;
mod second_try;
mod snapshots;
mod song_version;
mod storefront;
mod sync;
mod viewing_orders;
mod work;
mod wrong_artists;

pub use sync::{consume, merged_artists, read_album_series, read_performers};

pub async fn run(
    command: Metadata,
    reindex: impl AsyncFn(&sqlx::PgPool, &str) -> Result<()>,
) -> Result<()> {
    let action = match command.action {
        Action::Enqueue {
            item,
            evidence,
            sections,
            upstream: _,
            retry,
        } => {
            let mut d: heya_metadata_client::api::Discovery = if evidence == "-" {
                serde_json::from_reader(std::io::stdin().lock())?
            } else {
                serde_json::from_str(&evidence)?
            };
            d.language.get_or_insert(command.language);
            let pool = local().await?;
            items::enqueue(&pool, &item, d, sections, retry).await?;
            return json(&items::cached(&pool, &item).await?);
        }
        Action::Reindex { library } => {
            return reindex(&local().await?, &library).await;
        }
        Action::Refresh { library } => {
            let pool = local().await?;
            let mut tx = pool.begin().await?;
            let id =
                    sqlx::query_scalar("SELECT l.id FROM libraries l JOIN libraries_config c ON c.library_id=l.id
                        AND c.library_path_id IS NULL AND c.key='metadata_lookups' AND c.value='true'
                        WHERE l.name=$1 AND l.removed_at IS NULL FOR SHARE OF l")
                        .bind(library)
                        .fetch_one(&mut *tx)
                        .await
                        .context("expected a library with metadata lookups enabled")?;
            let queued = recheck(&mut tx, Recheck::Library(id)).await?;
            tx.commit().await?;
            return json(&serde_json::json!({"queued":queued}));
        }
        Action::Backfill {
            series: Some(id), ..
        } => {
            let client = service_at(command.url.as_deref())?;
            let checked = hierarchy::reconcile_series(&local().await?, &client, id).await?;
            return json(&serde_json::json!({"checked": checked}));
        }
        Action::Backfill {
            series: None,
            library,
            limit,
            retry_errors,
        } => {
            let queued =
                hierarchy::backfill(&local().await?, library.as_deref(), limit, retry_errors)
                    .await?;
            return json(&serde_json::json!({"queued": queued}));
        }
        Action::QueueDisplayLinks {
            library,
            item,
            limit,
            retry_errors,
        } => {
            let queued = display_links::queue(
                &local().await?,
                library.as_deref(),
                item,
                limit,
                retry_errors,
            )
            .await?;
            return json(&serde_json::json!({"queued": queued}));
        }
        Action::Edit { item, fields } => {
            let fields: serde_json::Value = serde_json::from_str(&fields)?;
            let id = Uuid::parse_str(&item).context("expected a local entity UUID")?;
            writer::replace_overrides(&local().await?, id, fields).await?;
            return Ok(());
        }
        Action::Select { item, choice } => {
            let pool = local().await?;
            items::select(&pool, &item, choice).await?;
            return json(&items::cached(&pool, &item).await?);
        }
        Action::Cached { item } => return json(&items::cached(&local().await?, &item).await?),
        remote => remote,
    };
    let client = service_at(command.url.as_deref())?;
    let lang = Some(command.language.as_str());
    match action {
        Action::Sync => json(
            &sync::tick(
                &local().await?,
                &client,
                true,
                &mut sync::Consumer::default(),
            )
            .await?,
        ),
        Action::Enqueue { .. }
        | Action::Edit { .. }
        | Action::Select { .. }
        | Action::Reindex { .. }
        | Action::Refresh { .. }
        | Action::Backfill { .. }
        | Action::QueueDisplayLinks { .. }
        | Action::Cached { .. } => {
            unreachable!()
        }
        Action::Search { query, kind } => json(
            &client
                .search(&Search {
                    q: query,
                    kind,
                    language: Some(command.language),
                    ..Default::default()
                })
                .await?,
        ),
        Action::Get { id } => match client.record(id, lang, None).await? {
            Read::Found { value, .. } => json(&value),
            Read::Pending(receipt) => json(&serde_json::json!({
                "state":"pending","request_id":receipt.id,"retry_after":receipt.retry_after.as_secs()
            })),
            Read::Redirect(target) => {
                json(&serde_json::json!({"state":"redirect","target":target}))
            }
            Read::Unchanged { .. } => anyhow::bail!("unexpected conditional response"),
        },
        Action::Sources { id } => json(&client.sources(id, lang).await?),
        Action::Links {
            id,
            relation,
            offset,
        } => json(
            &client
                .links(
                    id,
                    &LinkQuery {
                        relation,
                        offset,
                        language: Some(command.language),
                        ..Default::default()
                    },
                )
                .await?,
        ),
        Action::Discography { artist } => json(&client.discography(artist).await?),
        Action::AnimeTitles { title } => json(&client.anime_titles(&title).await?),
        Action::RecordingMatches { id } => json(&client.recording_matches(id).await?),
    }
}

fn service_at(address: Option<&str>) -> Result<heya_metadata_client::Client> {
    address.map_or_else(service::required, service::client_at)
}

async fn local() -> Result<sqlx::PgPool> {
    let pool = crate::db::connect().await?;
    crate::db::ready(&pool).await?;
    Ok(pool)
}
