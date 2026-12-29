//! Seasons where the evidence about files names other episodes than their
//! numbers do, and the decision that a person makes about each season.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use heya_metadata_client::{
    Client,
    api::{self, CatalogBulk, Record},
};
use tokio::time::Instant;

mod compare;

use self::compare::{
    Disagreement, Disagreements, Evidence, Mismatch, Target, mismatches, read_infos,
};
use super::*;
use crate::{
    library::numbering::{self, Carried, Season, Slot},
    metadata::{SeasonList, review_client},
};

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/libraries/{id}/seasons/review",
            get_with(review, |op| {
                admin(op, "adminSeasonReview")
                    .summary("List seasons whose files may sit on the wrong episodes")
                    .response::<200, Json<SeasonPage>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/seasons/{season_id}/numbering",
            get_with(read, |op| {
                admin(op, "adminSeasonNumbering")
                    .summary("Compare the numbers of a season's files with their own IDs")
                    .response::<200, Json<Numbering>>()
                    .response::<404, Json<Problem>>()
            })
            .post_with(move_files, |op| {
                errors::<409>(
                    admin(op, "adminMoveSeasonFiles")
                        .summary("Move files of a season to other episodes, with their history")
                        .response::<200, Json<Moved>>()
                        .response::<404, Json<Problem>>(),
                    REFUSALS,
                )
            }),
        )
        .api_route(
            "/v1/admin/seasons/{season_id}/numbering/undo",
            post_with(undo, |op| {
                errors::<409>(
                    admin(op, "adminUndoSeasonMove")
                        .summary("Undo the latest move made from a season")
                        .response::<200, Json<Moved>>()
                        .response::<404, Json<Problem>>(),
                    REFUSALS,
                )
            }),
        )
        .api_route(
            "/v1/admin/seasons/{season_id}/numbering/keep",
            post_with(keep, |op| {
                admin(op, "adminKeepSeasonNumbering")
                    .summary("Keep the numbering of a season until its files change")
                    .response::<200, Json<Kept>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

const REFUSALS: &[&str] = &[
    "file_not_in_season",
    "nothing_to_move",
    "nothing_to_undo",
    "changed_since",
    "destination_unsupported",
    "slot_conflict",
];

#[derive(Deserialize, JsonSchema)]
struct SeasonPath {
    season_id: Uuid,
}

fn reason(rows: &[Mismatch], files: i64) -> String {
    let Some(first) = rows.first() else {
        return String::new();
    };
    if rows.len() == 1 {
        return first.sentence();
    }
    format!(
        "{} of {files} files disagree. For example: {}",
        rows.len(),
        first.sentence()
    )
}

/// What `reason` says about a season, for other languages.
#[derive(Serialize, JsonSchema)]
struct SeasonReason {
    disagreeing: usize,
    files: i64,
    /// The first file that disagrees. It is the whole reason when it is alone.
    example: Disagreement,
}

fn reason_say(rows: &[Mismatch], files: i64) -> Option<SeasonReason> {
    Some(SeasonReason {
        disagreeing: rows.len(),
        files,
        example: rows.first()?.say(),
    })
}

fn count(rows: &[Mismatch], evidence: Evidence) -> usize {
    rows.iter().filter(|row| row.evidence == evidence).count()
}

/// The last answer for a library, and what the library looked like then.
struct Saved {
    state: String,
    at: Instant,
    seasons: Arc<Disagreements>,
    /// The provider has not been asked yet.
    partial: bool,
}

static SAVED: LazyLock<Mutex<HashMap<Uuid, Saved>>> = LazyLock::new(Default::default);
/// Held while comparing: one library at a time.
static COMPARING: LazyLock<Arc<tokio::sync::Mutex<()>>> = LazyLock::new(Default::default);

/// A library that keeps changing is compared this often at most.
const AGAIN: Duration = Duration::from_secs(30);
const FIRST_WAIT: Duration = Duration::from_millis(700);
const PROVIDER_WAIT: Duration = Duration::from_secs(90);

fn saved() -> std::sync::MutexGuard<'static, HashMap<Uuid, Saved>> {
    SAVED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn keep_answer(library: Uuid, state: String, seasons: Disagreements, partial: bool) {
    let answer = Saved {
        state,
        at: Instant::now(),
        seasons: Arc::new(seasons),
        partial,
    };
    saved().insert(library, answer);
}

/// Changes when the files, assignments or episodes of a library change.
async fn library_state(pool: &PgPool, library: Uuid) -> sqlx::Result<String> {
    sqlx::query_scalar(
        "SELECT concat_ws(' ',
             (SELECT changed_at FROM entities WHERE library_id=$1 ORDER BY changed_at DESC LIMIT 1),
             (SELECT count(*) FROM entity_files WHERE library_id=$1))",
    )
    .bind(library)
    .fetch_one(pool)
    .await
}

async fn compare_library(pool: &PgPool, library: Uuid, state: &str) -> sqlx::Result<()> {
    // A first answer is shown before the provider is asked; a later one waits,
    // so that confirmed files do not lose their mark in between.
    let first = !saved().contains_key(&library);
    let early = |seasons: &Disagreements| {
        if first {
            keep_answer(library, state.to_owned(), seasons.clone(), true);
        }
    };
    let until = Instant::now() + PROVIDER_WAIT;
    let found = mismatches(pool, library, None, until, &early).await?;
    // An unfinished answer matches no state, so that it is read again.
    let state = if found.complete { state } else { "" };
    keep_answer(library, state.to_owned(), found.seasons, false);
    Ok(())
}

/// The disagreements to show, and whether better ones are being read. Only a
/// request starts a comparison.
async fn library_mismatches(
    pool: &PgPool,
    library: Uuid,
) -> sqlx::Result<(Arc<Disagreements>, bool)> {
    let state = library_state(pool, library).await?;
    let answer = |running: bool| {
        saved().get(&library).and_then(|saved| {
            let current = saved.state == state || saved.at.elapsed() < AGAIN;
            (current || !running)
                .then(|| (saved.seasons.clone(), saved.partial && running, current))
        })
    };
    let idle = COMPARING.clone().try_lock_owned();
    if let Some((seasons, pending, true)) = answer(idle.is_err()) {
        return Ok((seasons, pending));
    }
    if let Ok(guard) = idle {
        let (pool, state) = (pool.clone(), state.clone());
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(error) = compare_library(&pool, library, &state).await {
                tracing::warn!(target: "heya::http::admin::metadata::numbering", %error, "could not compare season numbering");
            }
        });
    }
    let until = Instant::now() + FIRST_WAIT;
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let running = COMPARING.try_lock().is_err();
        let late = Instant::now() >= until;
        let saved = saved();
        match saved.get(&library) {
            Some(saved) if saved.state == state && (!saved.partial || late) => {
                return Ok((saved.seasons.clone(), saved.partial));
            }
            Some(saved) if late || !running => return Ok((saved.seasons.clone(), running)),
            None if late || !running => return Ok((Arc::default(), running)),
            _ => {}
        }
    }
}

/// Bring the kept answer up to date after files of one series moved.
async fn moved_series(pool: &PgPool, season: &Season) -> sqlx::Result<()> {
    // No wait for a running comparison: it saw the earlier state, so its answer
    // is read again.
    let state = library_state(pool, season.library_id).await?;
    let until = Instant::now() + WAIT;
    let found = mismatches(
        pool,
        season.library_id,
        Some(season.series_id),
        until,
        &|_| {},
    )
    .await?;
    let seasons: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM entities WHERE parent_id=$1")
        .bind(season.series_id)
        .fetch_all(pool)
        .await?;
    if let Some(saved) = saved().get_mut(&season.library_id) {
        let map = Arc::make_mut(&mut saved.seasons);
        map.retain(|id, _| !seasons.contains(id));
        map.extend(found.seasons);
        saved.state = state;
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SeasonFilter {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct SeasonIssue {
    series_id: Uuid,
    series_title: String,
    season_id: Uuid,
    season_number: i32,
    season_title: String,
    #[serde(serialize_with = "crate::http::poster_address")]
    poster: Option<String>,
    /// Files that disagree with their numbers.
    disagreeing: usize,
    /// Of those, files where the title in the video and an ID name the same
    /// other episode.
    both_files: usize,
    /// Of those, files where only the title in the video says so.
    video_title_files: usize,
    /// Of those, files where only an ID says so.
    id_files: usize,
    files: i64,
    reason: String,
    reason_say: Option<SeasonReason>,
}

#[derive(Serialize, JsonSchema)]
struct SeasonPage {
    /// The library is still being compared. Ask again in a few seconds.
    pending: bool,
    total: usize,
    seasons: Vec<SeasonIssue>,
}

#[derive(sqlx::FromRow)]
struct SeasonRow {
    series_id: Uuid,
    series_title: String,
    season_id: Uuid,
    season_number: i32,
    season_title: String,
    poster: Option<String>,
    files: i64,
    kept: i64,
}

async fn season_rows(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<SeasonRow>> {
    sqlx::query_as(
        "SELECT p.id AS series_id,p.display_title AS series_title,s.id AS season_id,
                n.season_number,s.display_title AS season_title,
                coalesce(
                    (SELECT d.value FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=s.id
                     AND d.key='artwork_poster' ORDER BY d.ordinal DESC LIMIT 1),
                    (SELECT d.value FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=p.id
                     AND d.key='artwork_poster' ORDER BY d.ordinal DESC LIMIT 1)) AS poster,
                c.files,c.kept
         FROM entities s JOIN entity_specs n ON n.kind='season' AND n.id=s.id JOIN entities p ON p.id=s.parent_id
         CROSS JOIN LATERAL (
             SELECT count(DISTINCT f.id) AS files,count(DISTINCT k.file_id) AS kept
             FROM entities e JOIN entity_files ef ON ef.entity_id=e.id
             JOIN library_files f ON f.id=ef.file_id AND f.class='primary' AND f.status<>'missing'
             LEFT JOIN file_details k ON k.file_id=f.id AND k.key='numbering_kept'
                 AND k.ordinal=0
             WHERE e.parent_id=s.id AND e.kind='episode' AND e.available
         ) c
         WHERE s.id=ANY($1) ORDER BY p.sort_title,p.id,n.season_number",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
}

async fn review(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(filter): Query<SeasonFilter>,
) -> Result<Json<SeasonPage>> {
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM libraries WHERE id=$1 AND removed_at IS NULL")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    if !matches!(kind.as_str(), "tv" | "anime") {
        return Err(invalid());
    }
    let skip = offset(filter.offset, None)? as usize;
    let (found, pending) = library_mismatches(&pool, id).await?;
    let ids: Vec<_> = found.keys().copied().collect();
    let mut rows = season_rows(&pool, &ids).await?;
    rows.retain(|row| row.kept < row.files);
    // The strongest evidence comes first.
    rows.sort_by_cached_key(|row| {
        let wrong = found.get(&row.season_id).map_or(&[][..], Vec::as_slice);
        std::cmp::Reverse(
            [Evidence::Both, Evidence::VideoTitle, Evidence::Id].map(|kind| count(wrong, kind)),
        )
    });
    let total = rows.len();
    let seasons = rows
        .into_iter()
        .skip(skip)
        .take(limit(filter.limit) as usize)
        .filter_map(|row| {
            let wrong = found.get(&row.season_id)?;
            Some(SeasonIssue {
                series_id: row.series_id,
                series_title: row.series_title,
                season_id: row.season_id,
                season_number: row.season_number,
                season_title: row.season_title,
                poster: row.poster,
                disagreeing: wrong.len(),
                both_files: count(wrong, Evidence::Both),
                video_title_files: count(wrong, Evidence::VideoTitle),
                id_files: count(wrong, Evidence::Id),
                files: row.files,
                reason: reason(wrong, row.files),
                reason_say: reason_say(wrong, row.files),
            })
        })
        .collect();
    Ok(Json(SeasonPage {
        pending,
        total,
        seasons,
    }))
}

#[derive(Clone, Serialize, JsonSchema)]
struct Episode {
    /// The episode in this library, when it has one.
    id: Option<Uuid>,
    season: i32,
    /// Absent when the provider's list has no place for it.
    number: Option<i32>,
    title: Option<String>,
    overview: Option<String>,
    #[serde(serialize_with = "crate::http::still_address")]
    still: Option<String>,
    duration_ms: Option<i64>,
    /// `tvdb` when the numbers are TVDB's and may differ from the library's.
    numbering: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
struct NumberedFile {
    file_id: Uuid,
    file_name: String,
    duration_ms: Option<i64>,
    /// A person placed this file.
    assigned: bool,
    disagrees: bool,
    /// Why it disagrees.
    reason: Option<String>,
    /// What `reason` says, for other languages.
    reason_say: Option<Disagreement>,
    /// `both`, `video_title` or `id`. Only `both` is certain enough to select
    /// in advance.
    evidence: Option<&'static str>,
    /// The title inside the video.
    video_title: Option<String>,
    /// The title in the NFO file beside it, for information only.
    nfo_title: Option<String>,
    /// The IDs in the NFO file beside it.
    ids: BTreeMap<String, String>,
    current: Vec<Episode>,
    /// The episodes that the evidence names instead. Empty when the file
    /// agrees, or when the evidence does not point to one place.
    proposed: Vec<Episode>,
}

#[derive(Serialize, JsonSchema)]
struct Numbering {
    season_id: Uuid,
    series_id: Uuid,
    series_title: String,
    season_number: i32,
    #[serde(serialize_with = "crate::http::poster_address")]
    poster: Option<String>,
    reason: Option<String>,
    reason_say: Option<SeasonReason>,
    /// The metadata service had not answered everything. Ask again.
    pending: bool,
    /// The numbering of all files was kept.
    kept: bool,
    /// Files in the latest move that can be undone.
    undo_files: Option<usize>,
    files: Vec<NumberedFile>,
    /// The provider's episodes of this season.
    episodes: Vec<Episode>,
}

#[derive(sqlx::FromRow)]
struct Local {
    id: Uuid,
    season: i32,
    number: i32,
    title: String,
    overview: Option<String>,
    still: Option<String>,
    duration_ms: Option<i64>,
    record: Option<Uuid>,
}

impl Local {
    fn episode(&self) -> Episode {
        Episode {
            id: Some(self.id),
            season: self.season,
            number: Some(self.number),
            title: Some(self.title.clone()),
            overview: self.overview.clone(),
            still: self.still.clone(),
            duration_ms: self.duration_ms,
            numbering: None,
        }
    }
}

async fn local_episodes(pool: &PgPool, series: Uuid) -> sqlx::Result<Vec<Local>> {
    sqlx::query_as(
        "SELECT e.id,n.season_number AS season,t.episode_number AS number,e.display_title AS title,
                (SELECT d.value FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key='overview'
                 ORDER BY d.ordinal DESC LIMIT 1) AS overview,
                (SELECT d.value FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id
                 AND d.key='artwork_still' ORDER BY d.ordinal DESC LIMIT 1) AS still,
                e.duration_ms,m.provider_entity_key AS record
         FROM entities s JOIN entity_specs n ON n.kind='season' AND n.id=s.id
         JOIN entities e ON e.parent_id=s.id AND e.kind='episode'
         JOIN entity_specs t ON t.kind='episode' AND t.id=e.id LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE s.parent_id=$1 AND s.kind='season'
         ORDER BY n.season_number,t.episode_number,e.available DESC,e.id",
    )
    .bind(series)
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
struct SeasonFile {
    file_id: Uuid,
    path: String,
    duration_ms: Option<i64>,
    episodes: Vec<Uuid>,
    assigned: bool,
}

async fn season_files(pool: &PgPool, season: Uuid) -> sqlx::Result<Vec<SeasonFile>> {
    sqlx::query_as(
        "WITH linked AS (
             SELECT ef.file_id,array_agg(e.id ORDER BY t.episode_number) AS episodes,
                    min(t.episode_number) AS first
             FROM entities e JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
             JOIN entity_files ef ON ef.entity_id=e.id
             WHERE e.parent_id=$1 AND e.kind='episode' GROUP BY ef.file_id
         )
         SELECT f.id AS file_id,f.path,f.duration_ms,l.episodes,
                EXISTS(SELECT FROM file_details d WHERE d.file_id=f.id AND d.key='assigned')
                    AS assigned
         FROM linked l JOIN library_files f ON f.id=l.file_id AND f.class='primary'
             AND f.status<>'missing'
         ORDER BY l.first,f.path",
    )
    .bind(season)
    .fetch_all(pool)
    .await
}

// The answer goes out within this time with what is there.
const WAIT: Duration = Duration::from_millis(4500);

/// The saved records of these episodes. `false` when some are still to come.
async fn records(
    client: &Client,
    ids: Vec<Uuid>,
    language: Option<&str>,
    until: Instant,
) -> (HashMap<Uuid, Record>, bool) {
    let reads = ids.chunks(32).map(|chunk| {
        let request = CatalogBulk {
            ids: chunk.to_vec(),
            language: language.map(str::to_owned),
            depth: 0,
            queue_missing: true,
        };
        async move { tokio::time::timeout_at(until, client.bulk(&request)).await }
    });
    let mut found = HashMap::new();
    let mut complete = true;
    for page in futures_util::future::join_all(reads).await {
        let Ok(Ok(page)) = page else {
            complete = false;
            continue;
        };
        complete &= page.pending.is_empty() && page.busy.is_empty() && page.deferred.is_empty();
        found.extend(
            page.items
                .into_iter()
                .map(|item| (item.edition.record.id, item.edition.record)),
        );
    }
    (found, complete)
}

fn describe(episode: &mut Episode, record: &Record) {
    if episode.title.is_none() {
        episode.title = Some(record.title.clone());
    }
    if episode.overview.is_none() {
        episode.overview.clone_from(&record.overview);
    }
    if episode.still.is_none() {
        episode.still = record
            .artwork
            .iter()
            .find(|image| image.category == "still")
            .or_else(|| record.artwork.first())
            .map(|image| match image.path.strip_prefix('/') {
                Some(path) => format!("https://image.tmdb.org/t/p/w780/{path}"),
                None => image.path.clone(),
            });
    }
    if episode.duration_ms.is_none() {
        episode.duration_ms = serde_json::to_value(&record.detail)
            .ok()
            .and_then(|detail| detail["data"]["runtime"].as_i64())
            .map(|minutes| minutes * 60_000);
    }
}

fn targeted(target: &Target, by_id: &HashMap<Uuid, &Local>) -> Episode {
    target.id.and_then(|id| by_id.get(&id)).map_or_else(
        || Episode {
            id: None,
            season: target.season,
            number: Some(target.number),
            title: Some(target.title.clone()),
            overview: None,
            still: None,
            duration_ms: None,
            numbering: None,
        },
        |local| local.episode(),
    )
}

async fn find(pool: &PgPool, id: Uuid) -> Result<Season> {
    let mut conn = pool.acquire().await?;
    numbering::season(&mut conn, id).await?.ok_or_else(hidden)
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Path(SeasonPath { season_id }): Path<SeasonPath>,
) -> Result<Json<Numbering>> {
    let until = Instant::now() + WAIT;
    let season = find(&pool, season_id).await?;
    let local = local_episodes(&pool, season.series_id).await?;
    let files = season_files(&pool, season.id).await?;
    let (language, document): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT m.language,m.document_key FROM entities e
             LEFT JOIN entity_metadata m ON m.entity_id=e.id WHERE e.id=$1",
    )
    .bind(season.series_id)
    .fetch_one(&pool)
    .await?;
    let lists: Vec<SeasonList> = match document {
        Some(key) => crate::metadata::document(&key)
            .await
            .ok()
            .and_then(|document| serde_json::from_value(document["season_lists"].clone()).ok())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let found = mismatches(
        &pool,
        season.library_id,
        Some(season.series_id),
        until - Duration::from_millis(1000),
        &|_| {},
    )
    .await?;
    let wrong = found.seasons.get(&season.id).map_or(&[][..], Vec::as_slice);
    let flagged: HashMap<Uuid, &Mismatch> = wrong.iter().map(|row| (row.file_id, row)).collect();
    let by_id: HashMap<Uuid, &Local> = local.iter().map(|e| (e.id, e)).collect();
    let file_ids: Vec<_> = files.iter().map(|file| file.file_id).collect();
    let mut infos = read_infos(&pool, season.library_id, &file_ids).await?;
    let tags: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT file_id,value FROM file_details
         WHERE file_id=ANY($1) AND key='probe_format_tag_title' AND ordinal=0",
    )
    .bind(&file_ids)
    .fetch_all(&pool)
    .await?;
    let mut tags: HashMap<Uuid, String> = tags.into_iter().collect();

    let client = review_client().ok();
    let mut pending = !found.complete;

    // Records of episodes that the library cannot describe itself.
    let mut wanted: HashSet<Uuid> = HashSet::new();
    let mut numbered = Vec::new();
    for file in &files {
        let info = infos.remove(&file.file_id).unwrap_or_default();
        let current: Vec<_> = file
            .episodes
            .iter()
            .filter_map(|id| by_id.get(id))
            .collect();
        let mut proposed: Vec<(Option<Uuid>, Episode)> = Vec::new();
        let mut why = None;
        let mut evidence = None;
        if let Some(mismatch) = flagged.get(&file.file_id) {
            why = Some((mismatch.sentence(), mismatch.say()));
            evidence = Some(mismatch.evidence.name());
            proposed = mismatch
                .proposed
                .iter()
                .map(|target| (target.record, targeted(target, &by_id)))
                .collect();
        }
        wanted.extend(
            proposed
                .iter()
                .filter(|(_, e)| e.overview.is_none())
                .filter_map(|p| p.0),
        );
        let video_title = tags.remove(&file.file_id);
        numbered.push((file, info, why, evidence, video_title, current, proposed));
    }
    let listed = lists.iter().find(|list| list.number == season.number);
    let mut episodes: BTreeMap<i32, (Option<Uuid>, Episode)> = BTreeMap::new();
    for episode in listed.into_iter().flat_map(|list| &list.episodes) {
        episodes.insert(
            episode.number,
            (
                episode.id,
                Episode {
                    id: None,
                    season: season.number,
                    number: Some(episode.number),
                    title: episode.title.clone(),
                    overview: None,
                    still: None,
                    duration_ms: None,
                    numbering: None,
                },
            ),
        );
    }
    let mut placed = BTreeSet::new();
    for episode in local.iter().filter(|e| e.season == season.number) {
        // The first row of a number is the one with files.
        if placed.insert(episode.number) {
            let listed = episodes.get(&episode.number).and_then(|e| e.0);
            episodes.insert(
                episode.number,
                (episode.record.or(listed), episode.episode()),
            );
        }
    }
    wanted.extend(
        episodes
            .values()
            .filter(|(_, e)| e.overview.is_none() || e.still.is_none())
            .filter_map(|e| e.0),
    );
    if let Some(client) = &client
        && !wanted.is_empty()
    {
        let language = api::locale(language.as_deref());
        let (found, complete) =
            records(client, wanted.into_iter().collect(), language, until).await;
        pending |= !complete;
        for (record, episode) in episodes.values_mut().map(|(r, e)| (*r, e)).chain(
            numbered
                .iter_mut()
                .flat_map(|row| row.6.iter_mut().map(|(r, e)| (*r, e))),
        ) {
            if let Some(record) = record.and_then(|id| found.get(&id)) {
                describe(episode, record);
            }
        }
    }

    let files = numbered
        .into_iter()
        .map(
            |(file, info, why, evidence, video_title, current, proposed)| {
                let (reason, reason_say) = why.unzip();
                NumberedFile {
                    file_id: file.file_id,
                    file_name: file
                        .path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&file.path)
                        .to_owned(),
                    duration_ms: file.duration_ms,
                    assigned: file.assigned,
                    disagrees: reason.is_some(),
                    reason,
                    reason_say,
                    evidence,
                    video_title,
                    nfo_title: info.title,
                    ids: info
                        .ids
                        .into_iter()
                        .map(|(source, id)| (source.to_owned(), id))
                        .collect(),
                    current: current.into_iter().map(|e| e.episode()).collect(),
                    proposed: proposed.into_iter().map(|p| p.1).collect(),
                }
            },
        )
        .collect();
    let row = season_rows(&pool, &[season.id]).await?.pop();
    let mut conn = pool.acquire().await?;
    let undo_files = numbering::undoable(&mut conn, &season)
        .await
        .map_err(refusal)?;
    Ok(Json(Numbering {
        season_id: season.id,
        series_id: season.series_id,
        series_title: row
            .as_ref()
            .map_or_else(|| season.series_title.clone(), |r| r.series_title.clone()),
        season_number: season.number,
        reason: row
            .as_ref()
            .filter(|_| !wrong.is_empty())
            .map(|row| reason(wrong, row.files)),
        reason_say: row.as_ref().and_then(|row| reason_say(wrong, row.files)),
        kept: row
            .as_ref()
            .is_some_and(|r| r.files > 0 && r.kept == r.files),
        poster: row.and_then(|row| row.poster),
        pending,
        undo_files,
        files,
        episodes: episodes.into_values().map(|e| e.1).collect(),
    }))
}

fn refusal(error: numbering::Error) -> ApiError {
    match error {
        numbering::Error::Refused("invalid_input") => invalid(),
        numbering::Error::Refused(code) => conflict(code),
        numbering::Error::Failed(error) => ApiError::unavailable(error),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileMove {
    file_id: Uuid,
    season: i32,
    episodes: Vec<i32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MoveFiles {
    files: Vec<FileMove>,
    /// Report what would move, and change nothing.
    #[serde(default)]
    dry_run: bool,
}

#[derive(Serialize, JsonSchema)]
struct MovedFile {
    file_id: Uuid,
    from: Slot,
    to: Slot,
}

#[derive(Serialize, JsonSchema)]
struct Moved {
    dry_run: bool,
    files: Vec<MovedFile>,
    carried: Carried,
}

fn moved(outcome: numbering::Outcome, dry_run: bool) -> Moved {
    Moved {
        dry_run,
        files: outcome
            .files
            .into_iter()
            .map(|file| MovedFile {
                file_id: file.file_id,
                from: file.from,
                to: file.to,
            })
            .collect(),
        carried: outcome.carried,
    }
}

async fn move_files(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(SeasonPath { season_id }): Path<SeasonPath>,
    Json(input): Json<MoveFiles>,
) -> Result<Json<Moved>> {
    if input.files.is_empty() || input.files.len() > 200 {
        return Err(invalid());
    }
    let season = find(&pool, season_id).await?;
    let moves: Vec<_> = input
        .files
        .into_iter()
        .map(|file| numbering::Move {
            file_id: file.file_id,
            to: Slot {
                season: file.season,
                episodes: file.episodes,
            },
            part: None,
        })
        .collect();
    let mut tx = pool.begin().await?;
    let outcome = numbering::apply(&mut tx, &season, &moves)
        .await
        .map_err(refusal)?;
    if input.dry_run {
        tx.rollback().await?;
    } else {
        audit(&mut tx, &actor, "library.season_renumbered", season.id).await?;
        tx.commit().await?;
        moved_series(&pool, &season).await?;
    }
    Ok(Json(moved(outcome, input.dry_run)))
}

async fn undo(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(SeasonPath { season_id }): Path<SeasonPath>,
) -> Result<Json<Moved>> {
    let season = find(&pool, season_id).await?;
    let mut tx = pool.begin().await?;
    let outcome = numbering::undo(&mut tx, &season).await.map_err(refusal)?;
    audit(&mut tx, &actor, "library.season_renumber_undone", season.id).await?;
    tx.commit().await?;
    moved_series(&pool, &season).await?;
    Ok(Json(moved(outcome, false)))
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "KeptNumbers")]
struct Kept {
    /// Files whose numbers were recorded as right.
    files: u64,
}

async fn keep(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(SeasonPath { season_id }): Path<SeasonPath>,
) -> Result<Json<Kept>> {
    let season = find(&pool, season_id).await?;
    let mut tx = pool.begin().await?;
    let files = numbering::keep(&mut tx, &season).await?;
    audit(&mut tx, &actor, "library.season_numbering_kept", season.id).await?;
    tx.commit().await?;
    Ok(Json(Kept { files }))
}
