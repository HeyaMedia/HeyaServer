//! What a match review needs for each row, and accepting the items that have
//! one candidate.

use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use futures_util::{StreamExt, stream};
use heya_metadata_client::{
    Client, Read,
    api::{CatalogBulk, Detail, Hit, Record},
};

use super::*;
use crate::library::{
    Kind,
    assigned::{Parsed, reason_text},
};
use crate::metadata::{review_client, same_runtime};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/libraries/{id}/review/approve",
        post_with(approve, |op| {
            errors::<409>(
                admin(op, "adminApproveMatches")
                    .summary("Accept the items that have exactly one candidate, or count them")
                    .response::<200, Json<Approval>>()
                    .response::<404, Json<Problem>>(),
                &["enrichment_disabled"],
            )
        }),
    )
}

/// One record that an item or file could be.
#[derive(Clone, Serialize, JsonSchema)]
pub(super) struct Candidate {
    /// Send this to `/v1/admin/metadata/{id}/select`.
    pub choice: Uuid,
    pub provider_id: Option<Uuid>,
    pub kind: String,
    pub title: String,
    pub year: Option<i32>,
    pub artist: Option<String>,
    pub poster: Option<String>,
    pub runtime_minutes: Option<i32>,
    /// Title, year or runtime agree and no other candidate has this title.
    pub sure: bool,
    /// Why it is or is not a sure match, one fact per entry.
    pub why: Vec<String>,
}

#[derive(Default)]
pub(super) struct Wanted {
    pub title: String,
    pub year: Option<i32>,
    pub duration_ms: Option<i64>,
}

fn name_key(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn year(date: Option<&str>) -> Option<i32> {
    date?.get(..4)?.parse().ok()
}

pub(super) fn poster(record: &Record) -> Option<String> {
    crate::http::choose_artwork(&serde_json::to_value(&record.artwork).ok()?, "poster")
}

pub(super) fn runtime(record: &Record) -> Option<i32> {
    match &record.detail {
        Detail::Movie(film) => film.runtime.filter(|minutes| *minutes > 0),
        _ => None,
    }
}

/// The saved records of these candidates. A record that nobody opened before
/// can still be on its way. Reading it starts the fetch, so a later request
/// has it.
pub(super) async fn records(client: &Client, mut ids: Vec<Uuid>) -> HashMap<Uuid, Record> {
    ids.sort_unstable();
    ids.dedup();
    let mut found = HashMap::new();
    for chunk in ids.chunks(32) {
        let request = CatalogBulk {
            ids: chunk.to_vec(),
            language: None,
            depth: 0,
            queue_missing: false,
        };
        if let Ok(Ok(page)) =
            tokio::time::timeout(Duration::from_secs(10), client.bulk(&request)).await
        {
            for item in page.items {
                found.insert(item.edition.record.id, item.edition.record);
            }
        }
    }
    let missing: Vec<_> = ids
        .into_iter()
        .filter(|id| !found.contains_key(id))
        .take(100)
        .collect();
    let mut reads = stream::iter(missing.into_iter().map(|id| async move {
        match client.record(id, None, None).await {
            Ok(Read::Found { value, .. }) => Some((id, value.record)),
            _ => None,
        }
    }))
    .buffer_unordered(8);
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(read) = reads.next().await {
            found.extend(read);
        }
    })
    .await;
    found
}

pub(super) fn assess(
    hits: &[Hit],
    wanted: &Wanted,
    records: &HashMap<Uuid, Record>,
) -> Vec<Candidate> {
    let ours = name_key(&wanted.title);
    let same = hits
        .iter()
        .filter(|hit| name_key(&hit.title) == ours)
        .count();
    hits.iter()
        .filter_map(|hit| {
            let record = hit.id.and_then(|id| records.get(&id));
            let released = year(
                hit.date
                    .as_deref()
                    .or_else(|| record.and_then(|r| r.date.as_deref())),
            );
            let minutes = record.and_then(runtime);
            let title_agrees = name_key(&hit.title) == ours;
            let mut why = vec![
                if title_agrees {
                    "The title is the same."
                } else {
                    "The title differs."
                }
                .to_owned(),
            ];
            let year_agrees = match (wanted.year, released) {
                (Some(ours), Some(theirs)) if ours == theirs => {
                    why.push("The year is the same.".into());
                    Some(true)
                }
                (Some(ours), Some(theirs)) => {
                    why.push(format!("The year is {theirs}, not {ours}."));
                    Some(false)
                }
                _ => {
                    why.push("There is no year to compare.".into());
                    None
                }
            };
            let length_agrees = match (wanted.duration_ms, minutes) {
                (Some(duration), Some(minutes)) => {
                    let agrees = same_runtime(duration, minutes);
                    let local = (duration + 30_000) / 60_000;
                    why.push(if agrees {
                        format!("The runtime agrees: {minutes} minutes.")
                    } else {
                        format!("The runtime is {minutes} minutes, the file is {local}.")
                    });
                    Some(agrees)
                }
                _ if hit.kind == "movie" => {
                    why.push("The runtime is not known yet.".into());
                    None
                }
                _ => None,
            };
            if title_agrees && same > 1 {
                why.push(format!("{same} candidates have this title."));
            }
            Some(Candidate {
                choice: hit.candidate.or(hit.id)?,
                provider_id: hit.id,
                kind: hit.kind.clone(),
                title: hit.title.clone(),
                year: released,
                artist: hit.artist.clone(),
                poster: record.and_then(poster),
                runtime_minutes: minutes,
                sure: title_agrees
                    && same == 1
                    && year_agrees != Some(false)
                    && length_agrees != Some(false)
                    && (year_agrees == Some(true) || length_agrees == Some(true)),
                why,
            })
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct Local {
    id: Uuid,
    kind: String,
    library_kind: Kind,
    first: Option<String>,
    last: Option<String>,
    files: i64,
    duration_ms: Option<i64>,
    title: String,
    year: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    disc: Option<i32>,
    track: Option<i32>,
}

/// The folder that holds both paths, which covers every path between them.
fn common_folder(first: &str, last: &str) -> String {
    let parent = |path: &str| {
        path.rsplit_once('/')
            .map(|(folder, _)| folder.split('/').map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    parent(first)
        .into_iter()
        .zip(parent(last))
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
        .collect::<Vec<_>>()
        .join("/")
}

/// Add the file, the parsed name, the reason and the candidates to each row.
pub(super) async fn describe(pool: &PgPool, rows: &mut [ReviewRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    let locals: Vec<Local> = sqlx::query_as(
        "WITH RECURSIVE tree(root,id) AS (
             SELECT id,id FROM unnest($1::uuid[]) u(id)
             UNION ALL
             SELECT t.root,e.id FROM tree t JOIN entities e ON e.parent_id=t.id
         ), held AS (
             SELECT t.root,min(f.path) AS first,max(f.path) AS last,count(DISTINCT f.id) AS files
             FROM tree t JOIN entity_files ef ON ef.entity_id=t.id
             JOIN library_files f ON f.id=ef.file_id AND f.status<>'missing'
             GROUP BY t.root
         )
         SELECT e.id,e.kind,l.kind AS library_kind,h.first,h.last,coalesce(h.files,0) AS files,
                e.duration_ms,
                CASE e.kind WHEN 'episode' THEN g.title ELSE e.title END AS title,
                CASE e.kind WHEN 'episode' THEN g.year ELSE e.year END AS year,
                coalesce(s.season_number,ps.season_number) AS season,
                ep.episode_number AS episode,t.disc_number AS disc,t.track_number AS track
         FROM entities e JOIN libraries l ON l.id=e.library_id
         LEFT JOIN entities p ON p.id=e.parent_id LEFT JOIN entities g ON g.id=p.parent_id
         LEFT JOIN tv_seasons s ON s.id=e.id LEFT JOIN tv_seasons ps ON ps.id=p.id
         LEFT JOIN tv_episodes ep ON ep.id=e.id LEFT JOIN music_tracks t ON t.id=e.id
         LEFT JOIN held h ON h.root=e.id WHERE e.id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let locals: HashMap<_, _> = locals.into_iter().map(|local| (local.id, local)).collect();

    let waiting: Vec<_> = rows
        .iter()
        .filter(|row| row.enabled && row.state.as_deref() == Some("needs_selection"))
        .map(|row| row.id)
        .collect();
    let hits: BTreeMap<Uuid, Vec<Hit>> = stream::iter(
        waiting
            .into_iter()
            .map(|id| async move { (id, candidates(pool, id).await) }),
    )
    .buffer_unordered(8)
    .collect()
    .await;
    let found = match review_client() {
        Ok(client) => {
            records(
                &client,
                hits.values().flatten().filter_map(|hit| hit.id).collect(),
            )
            .await
        }
        Err(_) => HashMap::new(),
    };

    for row in rows {
        row.reason_text = reason_text(&row.reason).to_owned();
        let Some(local) = locals.get(&row.id) else {
            continue;
        };
        if let (Some(first), Some(last)) = (&local.first, &local.last) {
            // Only an item of one file has a path of its own.
            row.path = (local.files == 1).then(|| first.clone());
            row.folder = Some(common_folder(first, last));
        }
        row.files = local.files;
        let name = local
            .first
            .as_deref()
            .filter(|_| local.files == 1)
            .map(|path| crate::library::assigned::parsed(local.library_kind, path));
        row.parsed = Parsed {
            title: Some(local.title.clone()),
            year: local.year,
            season: local.season,
            episodes: local.episode.into_iter().collect(),
            absolute: name.and_then(|name| name.absolute),
            disc: local.disc,
            track: local.track,
        };
        if let Some(hits) = hits.get(&row.id) {
            let wanted = Wanted {
                title: local.title.clone(),
                year: local.year,
                duration_ms: local.duration_ms.filter(|_| local.kind == "movie"),
            };
            row.candidates = assess(hits, &wanted, &found);
            if let Some(first) = row.candidates.first() {
                row.proposed = Some(first.title.clone());
            }
        }
    }
    Ok(())
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
struct Approve {
    /// movie, series, artist, album, track, book or audiobook.
    kind: Option<String>,
    /// Restrict to these items.
    ids: Option<Vec<Uuid>>,
    /// Report what would be accepted and change nothing.
    dry_run: bool,
    /// Items to examine. Defaults to 100, maximum 200.
    limit: Option<i64>,
    /// Continue after the `next` of an earlier response.
    after: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct Accepted {
    id: Uuid,
    title: String,
    candidate: String,
    candidate_year: Option<i32>,
    candidate_artist: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct Skipped {
    id: Uuid,
    title: String,
    /// no_candidates, several_candidates, kind_mismatch, candidates_unavailable or review_changed.
    reason: String,
}

#[derive(Serialize, JsonSchema)]
struct Approval {
    dry_run: bool,
    /// Queued for matching, or with `dry_run` what would be.
    accepted: Vec<Accepted>,
    skipped: Vec<Skipped>,
    /// Waiting items that this request did not examine.
    remaining: i64,
    next: Option<Uuid>,
}

fn kind_fits(item: &str, hit: &str) -> bool {
    match item {
        "series" => matches!(hit, "tv" | "anime"),
        "album" => matches!(hit, "release_group" | "release"),
        "track" => hit == "recording",
        other => hit == other,
    }
}

async fn approve(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Approve>,
) -> Result<Json<Approval>> {
    if input.ids.as_ref().is_some_and(|ids| ids.len() > 1000) {
        return Err(invalid());
    }
    let mut tx = pool.begin().await?;
    if !library_enabled(&mut tx, id).await? {
        return Err(conflict("enrichment_disabled"));
    }
    tx.commit().await?;
    let size = input.limit.unwrap_or(100).clamp(1, 200);
    // A dismissed item stays dismissed.
    const WAITING: &str =
        "FROM entity_metadata m JOIN entities e ON e.id=m.entity_id AND e.available
        WHERE e.library_id=$1 AND m.match_state='needs_review' AND m.dismissed_fingerprint IS NULL
          AND ($2::text IS NULL OR e.kind=$2) AND ($3::uuid[] IS NULL OR e.id=ANY($3))
          AND ($4::uuid IS NULL OR e.id>$4)";
    let items: Vec<(Uuid, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT e.id,e.kind,e.display_title {WAITING} ORDER BY e.id LIMIT $5"
    )))
    .bind(id)
    .bind(&input.kind)
    .bind(&input.ids)
    .bind(input.after)
    .bind(size)
    .fetch_all(&pool)
    .await?;
    let next = items.last().map(|item| item.0);
    let remaining: i64 = match next {
        Some(last) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) {WAITING}")))
                .bind(id)
                .bind(&input.kind)
                .bind(&input.ids)
                .bind(last)
                .fetch_one(&pool)
                .await?
        }
        None => 0,
    };

    let shared = &pool;
    let mut read: Vec<_> = stream::iter(items.into_iter().map(|item| async move {
        let hits = crate::metadata::review_candidates(shared, item.0).await;
        (item, hits)
    }))
    .buffer_unordered(8)
    .collect()
    .await;
    read.sort_by_key(|(item, _)| item.0);

    let mut report = Approval {
        dry_run: input.dry_run,
        accepted: Vec::new(),
        skipped: Vec::new(),
        remaining,
        next: next.filter(|_| remaining > 0),
    };
    for ((item, kind, title), hits) in read {
        let only = match &hits {
            Err(_) => Err("candidates_unavailable"),
            Ok(hits) => match hits.as_slice() {
                [] => Err("no_candidates"),
                [hit] if !kind_fits(&kind, &hit.kind) => Err("kind_mismatch"),
                [hit] => hit
                    .candidate
                    .or(hit.id)
                    .map(|choice| (hit, choice))
                    .ok_or("no_candidates"),
                _ => Err("several_candidates"),
            },
        };
        let outcome = match only {
            Err(reason) => Err(reason),
            Ok((hit, choice)) => {
                let mut changed = false;
                if !input.dry_run {
                    let mut tx = pool.begin().await?;
                    if select_in(&mut tx, &item.to_string(), choice).await? {
                        audit(&mut tx, &actor, "metadata.selected", item).await?;
                        tx.commit().await?;
                    } else {
                        changed = true;
                    }
                }
                if changed {
                    Err("review_changed")
                } else {
                    Ok((
                        hit.title.clone(),
                        year(hit.date.as_deref()),
                        hit.artist.clone(),
                    ))
                }
            }
        };
        match outcome {
            Ok((candidate, candidate_year, candidate_artist)) => report.accepted.push(Accepted {
                candidate_artist,
                id: item,
                title,
                candidate,
                candidate_year,
            }),
            Err(reason) => report.skipped.push(Skipped {
                id: item,
                title,
                reason: reason.into(),
            }),
        }
    }
    Ok(Json(report))
}
