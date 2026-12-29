//! Accepts, without a person, the suggestion of an album that nothing speaks
//! against: the one candidate of the group "clear", by the same artist, of the
//! same year, with every song on one release of that year at its length. Each goes into
//! `metadata_undo` under [`BATCH`], so that the review page takes back one or
//! all of them. What a person dismissed, chose or placed by hand stays.

use std::{collections::HashMap, time::Duration};

use heya_metadata_client::{
    Client,
    api::{EditionSong, LinkQuery},
};
use sqlx::postgres::PgAdvisoryLock;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{cache, fix, grouping::unattended_client, review, settles::settles, undo, *};
use crate::metadata::{checks, sure_album::on_release};

/// The undo of everything that was accepted here.
pub(super) const BATCH: Uuid = Uuid::from_u128(0x01a2_b000_0000_7000_8000_0000_5afe_0001);
/// What was compared, with the files and the suggestion it was compared for.
const JOB: &str = "album_sure:2";
/// What an earlier form of the rule accepted is held against the present one.
const AGAIN_JOB: &str = "album_sure_again:1";
const ROUND: i64 = 20;
const PAUSE: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(60);
const WAIT: Duration = Duration::from_secs(30);
const AGAIN: Duration = Duration::from_secs(3600);
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub async fn accept_sure(pool: PgPool, stop: CancellationToken) -> anyhow::Result<()> {
    let sure = async {
        let mut later: HashMap<Uuid, Instant> = HashMap::new();
        loop {
            if let Err(error) = again(&pool).await {
                tracing::warn!(target: "heya::http::admin::metadata::sure", %error, "could not look at accepted suggestions again");
            }
            let pause = match pass(&pool, &mut later).await {
                Ok(true) => PAUSE,
                Ok(false) => IDLE,
                Err(error) => {
                    tracing::warn!(target: "heya::http::admin::metadata::sure", %error, "could not accept sure suggestions");
                    IDLE
                }
            };
            tokio::time::sleep(pause).await;
        }
    };
    // The runs that an administrator starts share the task.
    stop.run_until_cancelled(async { tokio::join!(sure, fix::run(&pool)) })
        .await;
    Ok(())
}

fn api(error: ApiError) -> anyhow::Error {
    anyhow::anyhow!(error.into_problem().1.code)
}

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    title: String,
    receipt: Uuid,
    version: String,
}

/// False when there is nothing to do now.
async fn pass(pool: &PgPool, later: &mut HashMap<Uuid, Instant>) -> anyhow::Result<bool> {
    let Some(client) = unattended_client() else {
        return Ok(false);
    };
    // A silent or full service is asked later.
    if client.lookup_places().await == 0 {
        return Ok(false);
    }
    let lock = PgAdvisoryLock::new("heya:metadata:sure_albums");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(false);
    };
    later.retain(|_, at| at.elapsed() < AGAIN);
    let sql = format!(
        "SELECT e.id,e.display_title AS title,m.lookup_request_key AS receipt,v.version
         FROM (SELECT entity_id,lookup_request_key FROM entity_metadata
             WHERE match_state='needs_review' AND review_group='clear'
               AND review_group_key=lookup_request_key AND dismissed_fingerprint IS NULL
               AND review_choice_key IS NULL OFFSET 0) m
         JOIN entities e ON e.id=m.entity_id AND e.kind='album' AND e.available
         JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
             AND c.key='metadata_lookups' AND c.value='true'
         CROSS JOIN LATERAL (SELECT md5(m.lookup_request_key::text || coalesce(string_agg(
                 t.id::text || t.title || ':' || coalesce(t.duration_ms,0),',' ORDER BY t.id),''))
             AS version FROM entities t
             WHERE t.parent_id=e.id AND t.kind='track' AND t.available) v
         LEFT JOIN steps b ON b.family='check' AND b.step=$1 AND b.entity_id=e.id
         WHERE split_part(coalesce(b.input_state,''),' ',1)<>v.version
           AND e.id NOT IN (SELECT unnest($2::uuid[]))
           AND NOT EXISTS (SELECT FROM entities t JOIN entity_files f ON f.entity_id=t.id
               JOIN file_details d ON d.file_id=f.file_id AND d.key='assigned'
               WHERE t.parent_id=e.id)
           AND ({}) IS NULL
         ORDER BY e.id LIMIT $3",
        settles("e.id", "e.parent_id", "e.kind", "true")
    );
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL jit=off").execute(&mut *tx).await?;
    let due: Vec<Due> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(JOB)
        .bind(later.keys().copied().collect::<Vec<_>>())
        .bind(ROUND)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    if due.is_empty() {
        return Ok(false);
    }
    let items = due
        .iter()
        .map(|d| (d.id, "album".to_owned(), d.title.clone()))
        .collect();
    let waiting = review::wanted_all(pool, items).await.map_err(api)?;
    let found = cache::unattended(review::gather(pool, &waiting, Instant::now() + WAIT))
        .await
        .map_err(api)?;
    for ((id, wanted), found) in waiting.iter().zip(&found) {
        let Some(item) = due.iter().find(|d| d.id == *id) else {
            continue;
        };
        let outcome = match review::only(wanted, found) {
            Err("candidates_unavailable") => {
                later.insert(*id, Instant::now());
                continue;
            }
            Err(_) => "not_clear",
            Ok((hit, judged)) => {
                let songs: Vec<(String, Option<i64>)> = sqlx::query_as(
                    "SELECT title,duration_ms FROM entities
                     WHERE parent_id=$1 AND kind='track' AND available",
                )
                .bind(id)
                .fetch_all(pool)
                .await?;
                let releases = match hit.id {
                    Some(record) if !songs.is_empty() => {
                        match releases(client, record, songs.len()).await {
                            Ok(found) => found,
                            Err(error) => {
                                tracing::warn!(target: "heya::http::admin::metadata::sure", %error, album = %id, "could not read a track list");
                                later.insert(*id, Instant::now());
                                continue;
                            }
                        }
                    }
                    _ => Vec::new(),
                };
                let mut outcome = rule(judged.artist, wanted.year, judged.year, &songs, &releases);
                if outcome == "takes"
                    && let Some(record) = hit.id
                    && namesake(pool, client, *id, record).await?.is_some()
                {
                    outcome = "namesake";
                }
                if outcome == "takes" {
                    let Some(choice) = hit.candidate.or(hit.id) else {
                        continue;
                    };
                    accept(pool, *id, item.receipt, choice).await.map_err(api)?;
                }
                outcome
            }
        };
        let state = format!("{} {outcome}", item.version);
        checks::save(pool, JOB, &[(*id, state)], KEEP).await?;
    }
    Ok(true)
}

/// Add the accepted record and the time to the rows of the accepted list.
pub(super) async fn describe(pool: &PgPool, rows: &mut [ReviewRow]) -> Result<()> {
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    let accepted: Vec<(Uuid, crate::Timestamp, String, i64, Option<i32>)> = sqlx::query_as(
        "SELECT u.root_id,u.accepted_at,u.choice_key,
                (SELECT count(*) FROM entities t
                 WHERE t.parent_id=u.root_id AND t.kind='track' AND t.available),
                (SELECT x.record_songs FROM album_editions x
                 WHERE x.album_id=u.root_id AND x.record_songs IS NOT NULL)
         FROM metadata_undo u
         WHERE u.batch_id=$1 AND u.entity_id=u.root_id AND u.root_id=ANY($2)
           AND u.undone_at IS NULL",
    )
    .bind(BATCH)
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let record = |choice: &str| choice.strip_prefix("select:").and_then(|c| c.parse().ok());
    let keys: Vec<_> = accepted
        .iter()
        .filter_map(|(_, _, choice, ..)| record(choice).map(cache::Key::Record))
        .collect();
    for key in &keys {
        cache::want(pool, key.clone());
    }
    cache::wait(&keys, Instant::now() + Duration::from_millis(600)).await;
    for row in rows {
        let Some((_, at, choice, here, there)) = accepted.iter().find(|found| found.0 == row.id)
        else {
            continue;
        };
        row.accepted_at = Some(*at);
        let Some(id) = record(choice) else {
            continue;
        };
        let Some(details) = cache::record(id).flatten() else {
            row.candidates_pending = cache::record(id).is_none();
            continue;
        };
        row.candidates = vec![review::Candidate {
            choice: id,
            provider_id: Some(id),
            kind: "release_group".into(),
            title: details.title.clone(),
            year: details.year,
            artist: (!details.artists.is_empty()).then(|| details.artists.join(", ")),
            note: details.note.clone(),
            poster: details.poster.clone(),
            album: None,
            duration_ms: None,
            duration_here_ms: None,
            edition: None,
            runtime_minutes: None,
            songs_here: Some(*here),
            songs_there: there.or(details.songs),
            songs_there_to: None,
            year_here: row.year,
            year_there: details.year,
            sure: true,
            why: Vec::new(),
            why_say: Vec::new(),
            details_pending: false,
        }];
    }
    Ok(())
}

/// The releases of the record, or the record itself, each with its year.
async fn releases(
    client: &Client,
    record: Uuid,
    songs: usize,
) -> anyhow::Result<Vec<(Option<i32>, Vec<EditionSong>)>> {
    Ok(client
        .editions(record, songs)
        .await?
        .editions
        .into_iter()
        .filter(|e| e.id == record || e.group == Some(record))
        .map(|e| (review::year(e.date.as_deref()), e.songs))
        .collect())
}

/// The record of the album's matched artist and those that the release names,
/// when it is none of them: two artists of one name.
pub(super) async fn namesake(
    pool: &PgPool,
    client: &Client,
    album: Uuid,
    record: Uuid,
) -> anyhow::Result<Option<String>> {
    let ours: Option<Uuid> = sqlx::query_scalar(
        "SELECT m.provider_entity_key FROM entities e
         JOIN entity_metadata m ON m.entity_id=e.parent_id AND m.match_state='ready'
         WHERE e.id=$1",
    )
    .bind(album)
    .fetch_optional(pool)
    .await?
    .flatten();
    let Some(ours) = ours else {
        return Ok(None);
    };
    let query = LinkQuery {
        relation: Some("artist_credit".into()),
        ..Default::default()
    };
    let theirs: Vec<Uuid> = client
        .links(record, &query)
        .await?
        .links
        .into_iter()
        .filter_map(|link| link.entity_id)
        .collect();
    Ok((!theirs.is_empty() && !theirs.contains(&ours)).then(|| {
        let theirs: Vec<_> = theirs.iter().map(Uuid::to_string).collect();
        format!("{ours}/{}", theirs.join("+"))
    }))
}

/// Look once at each accepted album with the present rule. A single song whose
/// length no longer fits is taken back, and waits to be picked by hand. What
/// else would now refuse an album is only noted.
async fn again(pool: &PgPool) -> anyhow::Result<()> {
    let Some(client) = unattended_client() else {
        return Ok(());
    };
    let due: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT e.id,e.display_title,u.choice_key FROM metadata_undo u
         JOIN entities e ON e.id=u.entity_id AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
         WHERE u.batch_id=$1 AND u.entity_id=u.root_id AND u.undone_at IS NULL
           AND NOT EXISTS (SELECT FROM steps b
               WHERE b.family='check' AND b.step=$2 AND b.entity_id=e.id)
         ORDER BY e.id LIMIT $3",
    )
    .bind(BATCH)
    .bind(AGAIN_JOB)
    .bind(ROUND)
    .fetch_all(pool)
    .await?;
    for (id, title, choice) in due {
        let Some(record) = choice.strip_prefix("select:").and_then(|c| c.parse().ok()) else {
            continue;
        };
        let songs: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT title,duration_ms FROM entities
             WHERE parent_id=$1 AND kind='track' AND available",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        let found = releases(client, record, songs.len()).await?;
        let wanted = review::wanted_all(pool, vec![(id, "album".to_owned(), title)])
            .await
            .map_err(api)?;
        let year = wanted.first().and_then(|(_, wanted)| wanted.year);
        let holding: Vec<_> = found
            .iter()
            .filter(|(_, release)| on_release(&songs, release))
            .map(|(year, _)| *year)
            .collect();
        let short = songs.len() == 1 && !found.is_empty() && holding.is_empty();
        let other = namesake(pool, client, id, record).await?;
        let years = if holding.contains(&year) {
            String::new()
        } else {
            format!(" year={year:?}/{holding:?}")
        };
        let mut note = format!(
            "{}{}{years}",
            if short { "short" } else { "kept" },
            other.map(|o| format!(" namesake={o}")).unwrap_or_default(),
        );
        if short {
            let mut tx = pool.begin().await?;
            match undo::take_back(&mut tx, BATCH, id).await.map_err(api)? {
                None => {
                    // Not a refusal of a person.
                    sqlx::query(
                        "UPDATE entity_metadata SET dismissed_fingerprint=NULL
                         WHERE entity_id=$1 AND dismissed_fingerprint='undone'",
                    )
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    tracing::info!(target: "heya::http::admin::metadata::sure", album = %id, "took back a suggestion of one song");
                }
                Some(reason) => note = format!("{note} not_taken_back={reason}"),
            }
        }
        checks::save(pool, AGAIN_JOB, &[(id, note)], KEEP).await?;
    }
    Ok(())
}

/// `takes`, or what speaks against it.
fn rule(
    artist: Option<bool>,
    ours: Option<i32>,
    theirs: Option<i32>,
    songs: &[(String, Option<i64>)],
    releases: &[(Option<i32>, Vec<EditionSong>)],
) -> &'static str {
    let mut holding = releases
        .iter()
        .filter(|(_, release)| on_release(songs, release))
        .peekable();
    if artist != Some(true) {
        "artist"
    } else if ours.is_none() || ours != theirs {
        "year"
    } else if holding.peek().is_none() {
        "songs"
    } else if !holding.any(|(year, _)| *year == ours) {
        "release_year"
    } else {
        "takes"
    }
}

/// The choice, made the way a person's is, unless the item changed meanwhile.
async fn accept(pool: &PgPool, id: Uuid, receipt: Uuid, choice: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    let open: Option<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM entity_metadata
         WHERE entity_id=$1 AND match_state='needs_review' AND lookup_request_key=$2
           AND dismissed_fingerprint IS NULL AND review_choice_key IS NULL FOR UPDATE",
    )
    .bind(id)
    .bind(receipt)
    .fetch_optional(&mut *tx)
    .await?;
    if open.is_none() {
        return Ok(());
    }
    undo::remember(&mut tx, BATCH, None, id, choice).await?;
    if select_in(&mut tx, &id.to_string(), choice).await? {
        tx.commit().await?;
        tracing::info!(target: "heya::http::admin::metadata::sure", album = %id, "accepted a sure suggestion");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{super::agree::same_artist, EditionSong, rule};

    fn release(songs: &[(&str, i64)]) -> Vec<EditionSong> {
        songs
            .iter()
            .map(|(title, seconds)| EditionSong {
                title: (*title).to_owned(),
                duration_ms: Some(seconds * 1000),
                ..Default::default()
            })
            .collect()
    }

    fn files(songs: &[(&str, i64)]) -> Vec<(String, Option<i64>)> {
        songs
            .iter()
            .map(|(title, seconds)| ((*title).to_owned(), Some(seconds * 1000)))
            .collect()
    }

    #[test]
    fn only_a_record_that_nothing_speaks_against() {
        let ours = files(&[("1am", 180)]);
        let year = Some(2024);
        let single = [(year, release(&[("1am", 181)]))];
        assert_eq!(rule(Some(true), year, year, &ours, &single), "takes");
        let artist = same_artist("¥$", &["GeL".to_owned()], &[]);
        assert_eq!(rule(artist, year, year, &ours, &single), "artist");
        assert_eq!(rule(None, year, year, &ours, &single), "artist");
        assert_eq!(rule(Some(true), year, Some(2023), &ours, &single), "year");

        let remixes = files(&[("1am (Night Remix)", 180), ("1am (Day Remix)", 180)]);
        assert_eq!(rule(Some(true), year, year, &remixes, &single), "songs");

        let guests = files(&[("1am (with Someone) ft. Another", 180)]);
        assert_eq!(rule(Some(true), year, year, &guests, &single), "takes");

        // One song has to be closer in length than the songs of an album.
        let close = [(year, release(&[("1am", 190)]))];
        assert_eq!(rule(Some(true), year, year, &ours, &close), "songs");
        let older = [(Some(2013), release(&[("1am", 181)]))];
        assert_eq!(rule(Some(true), year, year, &ours, &older), "release_year");

        let late = [(year, release(&[("1am", 205)]))];
        assert_eq!(rule(Some(true), year, year, &ours, &late), "songs");
    }
}
