mod agree;
mod assessment;
mod cache;
mod choose;
mod editor;
mod fields;
mod files;
mod fix;
mod grouping;
mod item_files;
mod notes;
mod numbering;
mod order;
mod review;
mod settles;
mod sure;
mod tree;
mod undo;
mod waiting;

use super::*;
use crate::metadata::{
    FingerprintCandidate, FingerprintMatch, Recheck, acoustid, fingerprint_candidates,
    fingerprint_matches, queue_hierarchy, recheck, retry_in, review_candidates, select_in,
    set_title,
};
use futures_util::{StreamExt, stream};
pub use grouping::sort_reviews;
use heya_metadata_client::api::{Hit, StoppedProvider};
use notes::{FRONT_ISSUES, ISSUES, PAGE_ISSUES};
pub use settles::settles;
pub use sure::accept_sure;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(editor::routes())
        .merge(files::routes())
        .merge(item_files::routes())
        .merge(numbering::routes())
        .merge(order::routes())
        .merge(review::routes())
        .merge(tree::routes())
        .merge(undo::routes())
        .merge(fix::routes())
        .api_route(
            "/v1/admin/metadata/providers",
            get_with(stopped_providers, |op| {
                admin(op, "adminStoppedProviders")
                    .summary("Name the metadata providers that are not asked at the moment")
                    .description("Empty while everything runs. Items that need one of them wait and go on by themselves.")
                    .response::<200, Json<Vec<StoppedProvider>>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/review",
            get_with(review_page, |op| {
                admin(op, "adminLibraryReview")
                    .summary("Review local evidence and match decisions in one library")
                    .response::<200, Json<ReviewPage>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/review/select",
            post_with(choose::choose, |op| {
                errors::<409>(
                    admin(op, "adminChooseMatches")
                        .summary("Accept the chosen candidates of up to 200 items")
                        .response::<200, Json<choose::ChoiceResults>>()
                        .response::<404, Json<Problem>>(),
                    &["enrichment_disabled", "undo_taken"],
                )
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/review",
            post_with(decide, |op| {
                admin(op, "adminReviewDecision")
                    .summary("Apply one versioned local decision or queue a replacement match")
                    .response::<204, ()>()
            })
            .get_with(fields::read, |op| {
                admin(op, "adminReviewFields")
                    .summary("Compare the saved catalog edition and local field locks")
                    .response::<200, Json<fields::ReviewFields>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}",
            get_with(lookup, |op| {
                admin(op, "adminLookup")
                    .summary("Read the current match and candidate list for one available item")
                    .response::<200, Json<Lookup>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/matches",
            get_with(matches_for_review, |op| {
                admin(op, "adminSearchMatches")
                    .summary("Find saved replacement records of the same kind for manual review")
                    .response::<200, Json<Vec<ReviewMatch>>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/match",
            get_with(assessment::read, |op| {
                admin(op, "adminMatchAssessment")
                    .summary(
                        "Explain current match evidence and identify the first unresolved parent",
                    )
                    .response::<200, Json<assessment::MatchAssessment>>()
                    .response::<404, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/refresh",
            post_with(refresh_item, |op| {
                admin(op, "adminRefreshItem")
                    .summary("Revalidate the current matched record without changing its identity")
                    .response::<202, Json<Revalidation>>()
            }),
        )
        .api_route(
            "/v1/admin/libraries/{id}/metadata/refresh",
            post_with(refresh_library, |op| {
                admin(op, "adminRefreshLibrary")
                    .summary("Queue conditional reads of matched records in an enabled library")
                    .response::<202, Json<Revalidation>>()
            }),
        )
        .api_route(
            "/v1/admin/metadata",
            get_with(lookups, |op| {
                admin(op, "adminLookups")
                    .summary("View item lookups, pending choices and snapshot errors")
                    .response_with::<200, Json<Vec<Lookup>>, _>(total_header)
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/retry",
            post_with(retry, |op| {
                admin(op, "adminRetryLookup")
                    .summary("Retry the current lookup or reopen one eligible parent scope")
                    .response::<202, ()>()
            }),
        )
        .api_route(
            "/v1/admin/metadata/{id}/select",
            post_with(select, |op| {
                admin(op, "adminSelectLookup")
                    .summary("Choose a candidate from this item's current result")
                    .response::<202, Json<Selected>>()
            }),
        )
}

async fn stopped_providers(_: Admin) -> Result<Json<Vec<StoppedProvider>>> {
    let client = crate::metadata::review_client().map_err(ApiError::unavailable)?;
    let stopped = client
        .stopped_providers()
        .await
        .map_err(|error| ApiError::unavailable(anyhow::Error::from(error)))?;
    Ok(Json(stopped))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewFilter {
    /// Local item UUID, or text in the title of the item, its parent or its series or artist.
    q: Option<String>,
    scope: Option<String>,
    /// artist, album, track, movie, series, season, episode, book or audiobook.
    kind: Option<String>,
    /// Why an item waits for a selection: clear, one, same_name, several, none
    /// or unread. Or `settles` for items that need no choice of their own and
    /// `not_found` for items that no provider knows. Without a group, the
    /// `attention` and `ambiguous` scopes hold neither.
    group: Option<String>,
    /// `automatic`: only the albums that the server accepted by itself and
    /// that were not taken back, newest first. `scope` is then ignored.
    accepted: Option<String>,
    /// Add the songs of each album candidate, with their lengths.
    songs: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// The rows may come without the counts. The page then says `counts_pending`.
    later: Option<bool>,
    /// `counts`: the counts without any row, after a page with `counts_pending`.
    part: Option<String>,
}

const KINDS: [&str; 9] = [
    "artist",
    "album",
    "track",
    "movie",
    "series",
    "season",
    "episode",
    "book",
    "audiobook",
];
const GROUPS: [&str; 8] = [
    "clear",
    "one",
    "same_name",
    "several",
    "none",
    "unread",
    "settles",
    "not_found",
];

#[derive(Default, Serialize, JsonSchema)]
struct ReviewCounts {
    pending: i64,
    matched: i64,
    rejected: i64,
    retryable: i64,
    blocked: i64,
    /// Rows that the scope, kind and group leave.
    total: i64,
    /// Rows of the scope and group by kind.
    kinds: std::collections::BTreeMap<String, i64>,
    /// Rows of the scope and kind that wait for a selection, by why they do.
    groups: std::collections::BTreeMap<String, i64>,
    /// Items that need no choice of their own, by kind. They are in no other
    /// count.
    settles: std::collections::BTreeMap<String, i64>,
    /// Artists with a choice to make and no album here, by kind. The `settles`
    /// group holds them too. They are in no other count.
    guests: std::collections::BTreeMap<String, i64>,
    /// Items that no provider knows, and songs of such an album, by kind.
    /// They are in no other count.
    not_found: std::collections::BTreeMap<String, i64>,
}

#[derive(Deserialize)]
struct Tally {
    status: String,
    local_kind: String,
    review_group: Option<String>,
    bucket: Option<String>,
    scoped: bool,
    count: i64,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct ReviewRow {
    id: Uuid,
    kind: String,
    title: String,
    context: Option<String>,
    year: Option<i32>,
    status: String,
    reason: String,
    /// Why an item waits for a selection: clear, one, same_name, several, none
    /// or unread.
    #[sqlx(rename = "review_group")]
    group: Option<String>,
    /// Why the item is not asked about: `album`, `open_work` or `guest`, or
    /// `album_not_found` for a song of an album that no provider knows.
    settles: Option<String>,
    state: Option<String>,
    enabled: bool,
    has_lookup: bool,
    version: String,
    entity_id: Option<Uuid>,
    proposed: Option<String>,
    local_title: Option<String>,
    evidence: String,
    sidecars: Vec<String>,
    duplicates: Vec<String>,
    absolute_order: bool,
    number: Option<i32>,
    latest: Option<String>,
    occurred_at: Option<crate::Timestamp>,
    /// A person said that the record is right. `reopen` takes it back.
    kept: bool,
    /// The places that disagree, when the item waits because of an NFO file.
    #[sqlx(skip)]
    conflict: Option<notes::NoteConflict>,
    /// The file of an item that has one, relative to its library folder.
    #[sqlx(skip)]
    path: Option<String>,
    /// The folder that holds the files of the item.
    #[sqlx(skip)]
    folder: Option<String>,
    #[sqlx(skip)]
    files: i64,
    /// The first file of the item, to listen to a sample of it.
    #[sqlx(skip)]
    file_id: Option<Uuid>,
    /// The title, year and numbers that the names and tags gave.
    #[sqlx(skip)]
    parsed: crate::library::assigned::Parsed,
    /// Why the item waits, in plain words to show to a person.
    #[sqlx(skip)]
    reason_text: String,
    /// The sentences of `reason_text`, in its order, for other languages. Empty
    /// where `reason` alone tells the text.
    #[sqlx(skip)]
    reason_say: Vec<crate::http::say::Say>,
    /// Filled while the item waits for a selection.
    #[sqlx(skip)]
    candidates: Vec<review::Candidate>,
    /// The candidates are still being read. Ask again.
    #[sqlx(skip)]
    candidates_pending: bool,
    /// When the server accepted it, in the `accepted=automatic` list.
    #[sqlx(skip)]
    accepted_at: Option<crate::Timestamp>,
}

#[derive(Serialize, JsonSchema)]
struct ReviewPage {
    /// Null while `counts_pending`.
    counts: Option<ReviewCounts>,
    /// The rows came first: ask for the counts with `part=counts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    counts_pending: Option<bool>,
    rows: Vec<ReviewRow>,
    /// With `accepted`, send this to the library's undo to take rows back.
    batch: Option<Uuid>,
}

// Shared projection for both admin metadata lists. A row that only carries a
// dismissal or season order remains an unmatched item without a lookup.
const CATALOG: &str = r#"
    WITH catalog AS NOT MATERIALIZED (
        SELECT e.id, e.library_id, e.kind AS local_kind, e.parent_id, e.title, e.display_title,
               e.year, e.entity_key, e.xmin::text AS entity_version, m.xmin::text AS metadata_version,
               CASE WHEN e.kind = 'series' THEN CASE WHEN coalesce(s.anime, l.kind = 'anime')
                    THEN 'anime' ELSE 'tv' END ELSE e.kind END AS kind,
               coalesce(cfg.value = 'true', false) AS enabled,
               CASE WHEN m.match_state = 'needs_review' THEN 'needs_selection'
                    WHEN m.match_state = 'no_match' AND m.language IS NULL AND m.last_error IS NULL
                         AND m.provider_entity_key IS NULL AND m.evidence_fingerprint IS NULL
                         AND m.lookup_request_key IS NULL THEN NULL
                    ELSE m.match_state END AS state,
               -- What a person took back is never accepted in bulk again.
               CASE WHEN m.match_state = 'needs_review' THEN coalesce(CASE
                    WHEN m.review_group_key = m.lookup_request_key THEN
                        CASE WHEN m.review_group = 'clear' AND m.dismissed_fingerprint = 'undone'
                             THEN 'one' ELSE m.review_group END END,
                    'unread') END AS review_group,
               m.provider_entity_key AS entity_id, m.attempts, m.next_retry_at, m.last_error,
               m.lookup_request_key, m.review_choice_key, m.season_order, m.evidence_fingerprint,
               m.dismissed_fingerprint, m.refreshed_at, m.document_key
        FROM entities e JOIN libraries l ON l.id = e.library_id AND l.removed_at IS NULL
            AND ($1::uuid IS NULL OR l.id = $1)
        LEFT JOIN libraries_config cfg ON cfg.library_id = l.id AND cfg.library_path_id IS NULL
            AND cfg.key = 'metadata_lookups'
        LEFT JOIN entity_metadata m ON m.entity_id = e.id
        LEFT JOIN entity_specs s ON s.kind='series' AND s.id = e.id
        WHERE e.available AND ($1::uuid IS NULL OR e.library_id = $1)
                          AND ($2::uuid IS NULL OR e.id = $2)
    )"#;

/// A title to compare: without "- Single" and the guests, and only letters and
/// digits.
macro_rules! plain_title {
    ($title:literal) => {
        concat!(
            "regexp_replace(regexp_replace(lower(normalize(",
            $title,
            r", NFKC)), '( - (single|ep)|\s*[(\[]?\m(feat|ft|featuring)\M.*)$', ''), '[^[:alnum:]]', '', 'g')"
        )
    };
}

/// Whether an album `x` of `album_editions` that no edition fits is a question
/// for a person. It is none when the record is right and has no fewer songs:
/// then only the edition stays open, and nobody has to act. The record is right
/// when it has the title or the ID that the files name. A title in another
/// script cannot be compared. There, a match of every song speaks for it.
macro_rules! edition_asks {
    ($title:literal) => {
        concat!(
            "x.state = 'none_fits' AND NOT coalesce(x.songs <= x.record_songs AND (lower(",
            $title,
            ") = lower(x.record_title) OR ",
            plain_title!($title),
            " = ",
            plain_title!("x.record_title"),
            " OR EXISTS (SELECT FROM entity_fields o JOIN entity_fields r
                    ON r.field_type='detail' AND r.entity_id = o.entity_id AND r.key = o.key AND r.value = o.value AND r.ordinal >= 10000
                WHERE o.field_type='detail' AND o.entity_id = x.album_id AND o.key = 'musicbrainz' AND o.ordinal < 10000)
             OR ((",
            $title,
            r" ~ '[\u0370-\u1dff\u2e80-\uffff]') <> (x.record_title ~ '[\u0370-\u1dff\u2e80-\uffff]')
                AND (SELECT bool_and(coalesce(cm.match_state = 'ready', false))
                    FROM entities c LEFT JOIN entity_metadata cm ON cm.entity_id = c.id
                    WHERE c.parent_id = x.album_id AND c.kind = 'track' AND c.available))), false)"
        )
    };
}
use {edition_asks, plain_title};

// Keep the classification identical for the counts, displayed rows and the
// optimistic concurrency check on a submitted decision. It reads
// `review_issues`, which `notes` makes.
const REVIEW_ONE: &str = ", selected AS (SELECT *,false AS part_conflict FROM catalog)";
// The numbers and the edited title are asked for in place, not joined: the
// counts need them only for what a person dismissed, and not for all that waits.
const REVIEW_QUEUE: &str = concat!(
    r#",
    review_facts AS (
        SELECT q.*, coalesce((SELECT season_number FROM entity_specs WHERE kind='season' AND id = q.id),
                   (SELECT episode_number FROM entity_specs WHERE kind='episode' AND id = q.id),
                   (SELECT track_number FROM entity_specs WHERE kind='track' AND id = q.id)) AS number,
               q.state IS NOT NULL AS has_lookup,
               q.entity_id IS NOT NULL AND q.state IN ('queued', 'pending') AS replacing,
               coalesce(q.season_order = 'absolute', false) AS absolute_order,
               -- Matched, but no edition of the record has songs of the files' lengths.
               q.state = 'ready' AND q.review_choice_key IS NULL AND EXISTS (SELECT FROM album_editions x
                   WHERE x.album_id = q.id AND "#,
    edition_asks!("q.title"),
    r#") AS no_edition,
               CASE WHEN q.state = 'ready' THEN q.last_error END AS refresh_error,
               CASE WHEN q.state IS DISTINCT FROM 'ready' THEN q.last_error END AS error_code,
               coalesce(f.issue, CASE WHEN q.part_conflict THEN 'embedded_title_conflict' END) AS issue,
               (SELECT value FROM entity_fields WHERE field_type='edit' AND entity_id = q.id AND key = 'title') AS local_title,
               coalesce(q.evidence_fingerprint, md5(ROW(q.entity_key, q.title, q.year,
                   f.issue, f.content_stamp,
                   (SELECT season_number FROM entity_specs WHERE kind='season' AND id = q.id),
                   (SELECT episode_number FROM entity_specs WHERE kind='episode' AND id = q.id),
                   (SELECT track_number FROM entity_specs WHERE kind='track' AND id = q.id))::text)) AS fingerprint,
               md5(ROW(q.entity_version, q.metadata_version, q.enabled, f.issue, f.content_stamp,
                   (SELECT season_number FROM entity_specs WHERE kind='season' AND id = q.id),
                   (SELECT episode_number FROM entity_specs WHERE kind='episode' AND id = q.id),
                   (SELECT track_number FROM entity_specs WHERE kind='track' AND id = q.id),
                   (SELECT value FROM entity_fields WHERE field_type='edit' AND entity_id = q.id AND key = 'title'))::text) AS version
        FROM selected q
        LEFT JOIN review_issues f ON f.entity_id=q.id
    ), review_queue AS (
        SELECT r.*, CASE
            -- Hash a row only when there is a dismissal to compare.
            WHEN CASE WHEN r.dismissed_fingerprint IS NOT NULL
                THEN r.dismissed_fingerprint = r.fingerprint END
                -- Of an item with a record, a person said that it is right.
                THEN CASE WHEN r.state = 'ready' AND r.entity_id IS NOT NULL THEN 'matched' ELSE 'rejected' END
            WHEN r.no_edition THEN 'pending'
            WHEN r.issue IS NOT NULL OR r.state IN ('needs_selection', 'queued', 'pending') THEN 'pending'
            WHEN NOT r.enabled AND r.state IS DISTINCT FROM 'ready' THEN 'blocked'
            WHEN NOT r.has_lookup OR r.error_code = 'parent_required' THEN 'blocked'
            WHEN r.state IN ('failed', 'no_match') OR r.refresh_error IS NOT NULL THEN 'retryable'
            ELSE 'matched' END AS status
    FROM review_facts r
    )"#
);

// The items that can wait for anything: `review_queue` calls every other item
// matched. Keep the condition as in the index `entity_metadata_open`.
const REVIEW_OPEN: &str = concat!(
    r#",
    open AS MATERIALIZED (
        SELECT m.entity_id AS id FROM entity_metadata m
        WHERE NOT (m.match_state = 'ready' AND m.last_error IS NULL
                   AND m.dismissed_fingerprint IS NULL)
        -- One title at a time: the list is short, the titles are many.
        UNION SELECT e.id FROM work u
        CROSS JOIN LATERAL (SELECT id, library_id, available FROM entities
                            WHERE id = u.entity_id OFFSET 0) e
        WHERE u.queue='unlisted' AND e.library_id = $1 AND e.available
          AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id = e.id)
        UNION SELECT link.entity_id FROM library_files f
        JOIN entity_files link ON link.file_id = f.id
        WHERE f.library_id = $1 AND f.status <> 'missing'
          AND f.last_error IN ('sidecar_conflict', 'sidecar_unverified', 'invalid_sidecar')
        UNION SELECT unnest($4::uuid[])
        UNION SELECT e.id FROM album_editions x
        -- One album at a time: these are few, the titles are many.
        CROSS JOIN LATERAL (SELECT id, title FROM entities
                            WHERE id = x.album_id AND library_id = $1 OFFSET 0) e
        WHERE "#,
    edition_asks!("e.title"),
    ")"
);
/// `selected` for all these items.
const REVIEW_WAITING: &str = ", selected AS (
        SELECT q.*, q.id = ANY($4::uuid[]) AS part_conflict FROM catalog q
        WHERE $3::text IS NULL AND q.id IN (SELECT id FROM open)
    )";
/// `selected` for the first of these items alone. Rows go by ID, so a page that
/// these fill is the page of them all.
const REVIEW_FRONT: &str = ",
    front AS MATERIALIZED (SELECT id FROM open ORDER BY id LIMIT 2000),
    selected AS (
        SELECT q.*, q.id = ANY($4::uuid[]) AS part_conflict FROM catalog q
        WHERE $3::text IS NULL AND q.id IN (SELECT id FROM front)
    )";

const DUPLICATE_KEYS: &str = r#",
    duplicate_keys AS MATERIALIZED (
        SELECT kind, lower(title) AS title, year, parent_id
        FROM entities
        WHERE library_id = $1 AND available
          AND kind IN ('movie', 'series', 'artist', 'album', 'book', 'audiobook')
        GROUP BY kind, lower(title), year, parent_id HAVING count(*) > 1
    )"#;

async fn review_page(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(filter): Query<ReviewFilter>,
) -> Result<Json<ReviewPage>> {
    let query = filter.q.as_deref().unwrap_or_default().trim();
    if query.len() > 256 || query.chars().any(char::is_control) {
        return Err(invalid());
    }
    let item = Uuid::parse_str(query).ok();
    let kind = filter.kind.as_deref();
    let group = filter.group.as_deref();
    if kind.is_some_and(|v| !KINDS.contains(&v)) || group.is_some_and(|v| !GROUPS.contains(&v)) {
        return Err(invalid());
    }
    let search = (!query.is_empty() && item.is_none()).then_some(query);
    let conflicts = assessment::shared_conflicts(&pool, id, item).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    // These statements read a library once. Compiling them first takes
    // seconds, several times what it saves.
    sqlx::query("SET LOCAL jit=off").execute(&mut *tx).await?;
    sqlx::query("SELECT id FROM libraries WHERE id = $1 AND removed_at IS NULL")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let accepted = match filter.accepted.as_deref() {
        None => None,
        Some("automatic") => Some(sure::BATCH),
        Some(_) => return Err(invalid()),
    };
    let name = match accepted {
        Some(_) => "all",
        None => filter.scope.as_deref().unwrap_or("attention"),
    };
    let scope = match name {
        "attention" => "q.status IN ('pending','retryable','blocked')",
        "all" => "true",
        "pending" => "q.status='pending'",
        "matched" => "q.status='matched'",
        "rejected" => "q.status='rejected'",
        "retryable" => "q.status='retryable'",
        "blocked" => "q.status='blocked'",
        "ambiguous" => "q.state='needs_selection'",
        "missing" => "q.state IS NULL OR q.state='no_match'",
        "expired" => "q.last_error LIKE '%expired%' OR q.error_code='candidate_not_found'",
        "conflicts" => "q.issue IS NOT NULL OR q.last_error LIKE '%conflict%'",
        "duplicates" => "EXISTS (SELECT FROM duplicate_keys d
            WHERE d.kind = q.local_kind AND d.title = lower(q.title)
              AND d.year IS NOT DISTINCT FROM q.year AND d.parent_id IS NOT DISTINCT FROM q.parent_id)",
        "seasons" => "q.kind='season'",
        _ => return Err(invalid()),
    };
    let duplicates = if filter.scope.as_deref() == Some("duplicates") {
        DUPLICATE_KEYS
    } else {
        ""
    };
    // Match names once per library. Descendants inherit the match without
    // resolving file evidence or making provider calls for every search hit.
    let selected = r#", names AS MATERIALIZED (
        SELECT id FROM entities WHERE $3::text IS NOT NULL AND library_id=$1 AND available
          AND (strpos(lower(title),lower($3))>0 OR strpos(lower(display_title),lower($3))>0)
    ), selected AS (
        SELECT q.*, q.id=ANY($4::uuid[]) AS part_conflict FROM catalog q
        WHERE ($3::text IS NULL OR q.id IN (SELECT id FROM names)
           OR q.parent_id IN (SELECT id FROM names)
           OR q.parent_id IN (SELECT p.id FROM entities p JOIN names n ON p.parent_id=n.id
                              WHERE p.library_id=$1 AND p.available))
    "#;
    // The batch is a constant of the server, so it can be part of the text.
    let (only, order) = match accepted {
        Some(batch) => {
            let kept = format!(
                "FROM metadata_undo u WHERE u.batch_id='{batch}' AND u.entity_id=u.root_id
                 AND u.undone_at IS NULL"
            );
            (
                format!("AND q.id IN (SELECT u.root_id {kept})"),
                format!("(SELECT u.accepted_at {kept} AND u.root_id=q.id) DESC, q.id"),
            )
        }
        None => (String::new(), "q.id".to_owned()),
    };
    let searched = format!("{selected}{only})");
    // A search finds few items, and these scopes also hold matched ones.
    let open = search.is_none()
        && item.is_none()
        && accepted.is_none()
        && !matches!(name, "all" | "matched" | "duplicates" | "seasons");
    let selected = if open {
        format!("{REVIEW_OPEN}{REVIEW_WAITING}")
    } else {
        searched
    };
    let counts_only = match filter.part.as_deref() {
        None => false,
        Some("counts") => true,
        Some(_) => return Err(invalid()),
    };
    let later = open && !counts_only && filter.later == Some(true);
    let rows = limit(filter.limit).min(50);
    let start = offset(filter.offset, None)?;
    // One pass finds the status of each item, for the counts and for the page.
    // An item that settles itself or was not found is counted there and in no
    // other place.
    let bucket = format!(
        "CASE WHEN q.status IN ('pending','retryable','blocked') AND q.issue IS NULL
                   AND q.state IN ('needs_selection','no_match')
              THEN coalesce({}, CASE WHEN q.state='no_match' THEN 'not_found' END) END",
        settles(
            "q.id",
            "q.parent_id",
            "q.local_kind",
            "q.state='needs_selection'"
        )
    );
    let chooses = group.is_none() && matches!(name, "attention" | "ambiguous");
    let of_group = match group {
        Some("settles") => "q.bucket IN ('album','open_work','guest')",
        Some("not_found") => "q.bucket IN ('not_found','album_not_found')",
        Some(_) => "q.bucket IS NULL AND q.review_group = $8",
        None if chooses => "q.bucket IS NULL",
        None => "true",
    };
    let buckets = |selected: &str, issues: &str| {
        format!(
            "{CATALOG}{selected}{issues}{REVIEW_QUEUE}{duplicates}, buckets AS MATERIALIZED (
            SELECT q.id, q.status, q.local_kind, q.review_group, {bucket} AS bucket,
                   coalesce(({scope}), false) AS scoped
            -- The fence finds a status once, not at each place that asks for it.
            FROM (SELECT * FROM review_queue OFFSET 0) q
        ), page AS (
            SELECT q.id, q.bucket, row_number() OVER (ORDER BY {order}) AS place
            FROM buckets q WHERE q.scoped
                AND ($7::text IS NULL OR q.local_kind = $7)
                AND ($8::text IS NULL OR true) AND ({of_group})
            ORDER BY place LIMIT $5 OFFSET $6
        )"
        )
    };
    let mut front = None;
    if later {
        let first = format!(
            "{} SELECT ARRAY(SELECT id FROM page ORDER BY place),
                    ARRAY(SELECT bucket FROM page ORDER BY place)",
            buckets(&format!("{REVIEW_OPEN}{REVIEW_FRONT}"), FRONT_ISSUES)
        );
        let found: (Vec<Uuid>, Vec<Option<String>>) = sqlx::query_as(sqlx::AssertSqlSafe(first))
            .bind(id)
            .bind(item)
            .bind(search)
            .bind(&conflicts)
            .bind(rows)
            .bind(start)
            .bind(kind)
            .bind(group)
            .fetch_one(&mut *tx)
            .await?;
        // Fewer can have others behind them.
        if found.0.len() as i64 == rows {
            front = Some(found);
        }
    }
    let summary = format!(
        "{}, tallies AS (
            SELECT status, local_kind, CASE WHEN bucket IS NULL THEN review_group END AS review_group,
                   bucket, scoped, count(*) AS count
            FROM buckets GROUP BY 1, 2, 3, 4, 5
        )
        SELECT (SELECT coalesce(jsonb_agg(t), '[]') FROM tallies t),
               ARRAY(SELECT id FROM page ORDER BY place),
               ARRAY(SELECT bucket FROM page ORDER BY place)",
        buckets(&selected, ISSUES)
    );
    let counts_pending = front.is_some();
    let (tallies, mut ids, mut buckets) = if let Some((ids, buckets)) = front {
        (Vec::new(), ids, buckets)
    } else {
        let (sqlx::types::Json(tallies), ids, buckets) = sqlx::query_as::<
            _,
            (
                sqlx::types::Json<Vec<Tally>>,
                Vec<Uuid>,
                Vec<Option<String>>,
            ),
        >(sqlx::AssertSqlSafe(summary))
        .bind(id)
        .bind(item)
        .bind(search)
        .bind(&conflicts)
        .bind(rows)
        .bind(start)
        .bind(kind)
        .bind(group)
        .fetch_one(&mut *tx)
        .await?;
        (tallies, ids, buckets)
    };
    if counts_only {
        ids.clear();
        buckets.clear();
    }
    let mut counts = ReviewCounts::default();
    if open && !counts_pending {
        let items: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(items),0)::bigint FROM library_deltas WHERE measure='titles' AND library_id=$1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        counts.matched = items - tallies.iter().map(|tally| tally.count).sum::<i64>();
    }
    for tally in tallies {
        if let Some(bucket) = tally.bucket.as_deref() {
            let unknown = matches!(bucket, "not_found" | "album_not_found");
            let of = if unknown {
                &mut counts.not_found
            } else if bucket == "guest" {
                &mut counts.guests
            } else {
                &mut counts.settles
            };
            *of.entry(tally.local_kind.clone()).or_default() += tally.count;
            let asked = match group {
                Some("settles") => !unknown,
                Some("not_found") => unknown,
                _ => false,
            };
            let shown = asked || (group.is_none() && !chooses);
            if tally.scoped && shown {
                if kind.is_none_or(|v| v == tally.local_kind) {
                    counts.total += tally.count;
                }
                *counts.kinds.entry(tally.local_kind).or_default() += tally.count;
            }
            continue;
        }
        let status = match tally.status.as_str() {
            "pending" => &mut counts.pending,
            "matched" => &mut counts.matched,
            "rejected" => &mut counts.rejected,
            "retryable" => &mut counts.retryable,
            _ => &mut counts.blocked,
        };
        *status += tally.count;
        if !tally.scoped {
            continue;
        }
        let of_kind = kind.is_none_or(|v| v == tally.local_kind);
        let of_group = group.is_none_or(|v| tally.review_group.as_deref() == Some(v));
        if of_kind && of_group {
            counts.total += tally.count;
        }
        if of_group {
            *counts.kinds.entry(tally.local_kind).or_default() += tally.count;
        }
        if let Some(found) = tally.review_group.filter(|_| of_kind) {
            *counts.groups.entry(found).or_default() += tally.count;
        }
    }

    // Expand display evidence only for paged IDs. The sidecar fields are a
    // whitelist and the audit lookup shares one scan across the page.
    let page = format!(
        r#"{CATALOG}, selected AS (
            SELECT q.*, q.id = ANY($4::uuid[]) AS part_conflict FROM catalog q
            WHERE q.id = ANY($3::uuid[])
        ){PAGE_ISSUES}{REVIEW_QUEUE}, page AS MATERIALIZED (
            SELECT q.*, chosen.bucket, chosen.place FROM review_queue q
            JOIN unnest($3::uuid[], $5::text[]) WITH ORDINALITY AS chosen(item, bucket, place)
                ON chosen.item = q.id
        ), duplicate_rows AS (
            SELECT q.id AS item, d.title, d.year, d.id,
                   row_number() OVER (PARTITION BY q.id ORDER BY d.id) AS position
            FROM page q JOIN entities d ON d.library_id = q.library_id AND d.kind = q.local_kind
                AND d.id <> q.id AND lower(d.title) = lower(q.title)
                AND d.year IS NOT DISTINCT FROM q.year AND d.parent_id IS NOT DISTINCT FROM q.parent_id
            WHERE d.available AND d.kind IN ('movie', 'series', 'artist', 'album', 'book', 'audiobook')
        ), activity AS (
            SELECT DISTINCT ON (a.object_key) a.object_key, a.action, a.created_at
            FROM audit_log a JOIN page q ON a.object_key = q.id::text
            WHERE a.object_type = 'metadata' ORDER BY a.object_key, a.created_at DESC, a.id DESC
        )
        SELECT q.id, q.title, q.kind, q.year, q.status,
               CASE WHEN q.bucket IS NULL THEN q.review_group END AS review_group,
               nullif(q.bucket, 'not_found') AS settles, q.state, q.enabled, q.has_lookup, q.version,
               nullif(concat_ws(' · ', g.title, p.title), '') AS context,
               q.entity_id, q.absolute_order, q.number, q.local_title,
               coalesce(q.issue, CASE WHEN q.no_edition THEN 'no_edition_fits'
                   WHEN q.replacing THEN 'replacement_pending'
                   WHEN NOT q.enabled AND q.state IS DISTINCT FROM 'ready' THEN 'enrichment_disabled'
                   WHEN NOT q.has_lookup AND p.id IS NOT NULL AND pm.match_state IS DISTINCT FROM 'ready' THEN 'parent_unmatched'
                   WHEN NOT q.has_lookup THEN 'missing_lookup_evidence' END,
                   q.error_code, q.refresh_error, q.state, 'missing_lookup_evidence') AS reason,
               coalesce(CASE WHEN q.state IN ('queued', 'pending', 'failed')
                             AND q.review_choice_key LIKE 'entity:%' THEN substr(q.review_choice_key, 8) END,
                   CASE WHEN q.document_key IS NOT NULL AND q.local_title IS NULL THEN q.display_title END,
                   q.entity_id::text) AS proposed,
               concat_ws(' · ', p.title, q.title, q.year::text,
                   CASE WHEN q.number IS NOT NULL THEN '#' || q.number END, ids.evidence) AS evidence,
               ARRAY(SELECT hint FROM (
                   SELECT DISTINCT left(string_agg(substr(d.key, 5) || ': ' || d.value,
                       ' · ' ORDER BY d.key, d.ordinal), 320) AS hint
                   FROM entity_files link
                   JOIN library_files n ON n.primary_file_id = link.file_id
                       AND n.class = 'sidecar' AND n.status <> 'missing'
                   JOIN file_details d ON d.file_id = n.id
                   WHERE link.entity_id = q.id AND q.issue IS NOT NULL AND d.key IN
                       ('nfo_kind', 'nfo_title', 'nfo_year', 'nfo_season', 'nfo_tmdb', 'nfo_imdb',
                        'nfo_tvdb', 'nfo_anidb', 'nfo_musicbrainz_album', 'nfo_musicbrainz_track')
                   GROUP BY n.id
               ) hints ORDER BY hint LIMIT 4) AS sidecars,
               ARRAY(SELECT concat_ws(' · ', d.title, d.year::text, d.id::text)
                   FROM duplicate_rows d WHERE d.item = q.id AND d.position <= 5
                   ORDER BY d.position) AS duplicates,
               a.action AS latest, a.created_at AS occurred_at,
               q.status = 'matched' AND coalesce(q.dismissed_fingerprint = q.fingerprint, false) AS kept
        FROM page q LEFT JOIN entities p ON p.id = q.parent_id AND p.library_id = q.library_id
        LEFT JOIN entities g ON g.id = p.parent_id AND g.library_id = q.library_id
        LEFT JOIN entity_metadata pm ON pm.entity_id = p.id
        LEFT JOIN activity a ON a.object_key = q.id::text
        LEFT JOIN LATERAL (
            SELECT string_agg(d.key || ': ' || d.value, ' · ' ORDER BY d.key) AS evidence
            FROM (SELECT DISTINCT ON (key) key, value FROM entity_fields
                WHERE field_type='detail' AND entity_id = q.id AND ordinal < 10000 AND key IN ('tmdb', 'imdb', 'tvdb',
                    'tvmaze', 'anidb', 'musicbrainz', 'musicbrainz_release', 'apple', 'isbn', 'openlibrary', 'asin')
                ORDER BY key, ordinal) d
        ) ids ON true ORDER BY q.place"#
    );
    let mut rows = sqlx::query_as::<_, ReviewRow>(sqlx::AssertSqlSafe(page))
        .bind(id)
        .bind(item)
        .bind(&ids)
        .bind(&conflicts)
        .bind(&buckets)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;

    review::describe(&pool, &mut rows, filter.songs == Some(true)).await?;
    waiting::explain(&pool, &mut rows).await?;
    notes::describe(&pool, &mut rows).await?;
    if accepted.is_some() {
        sure::describe(&pool, &mut rows).await?;
    }
    Ok(Json(ReviewPage {
        counts: (!counts_pending).then_some(counts),
        counts_pending: counts_pending.then_some(true),
        rows,
        batch: accepted,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReviewAction {
    /// The record of a matched item is right.
    Keep,
    /// Leave an item without a match.
    Reject,
    Reopen,
    EditTitle,
    ResetTitle,
    EditYear,
    ResetYear,
    EditOverview,
    ResetOverview,
    PinArtwork,
    ResetArtwork,
    Match,
    Original,
    Fingerprint,
    Season,
    Absolute,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewDecision {
    library_id: Uuid,
    version: String,
    action: ReviewAction,
    /// Decimal year, overview text, saved artwork ID to pin or artwork slot to reset.
    value: Option<String>,
    title: Option<String>,
    entity_id: Option<Uuid>,
}

async fn decide(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<ReviewDecision>,
) -> Result<StatusCode> {
    use ReviewAction::*;
    let mut tx = pool.begin().await?;
    let enabled = library_enabled(&mut tx, input.library_id).await?;
    let kind: String = sqlx::query_scalar(
        "SELECT kind FROM entities WHERE id = $1 AND library_id = $2 AND available FOR UPDATE",
    )
    .bind(id)
    .bind(input.library_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("SELECT entity_id FROM entity_metadata WHERE entity_id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let sql = format!(
        "{CATALOG}{REVIEW_ONE}{ISSUES}{REVIEW_QUEUE}
        SELECT fingerprint, state, number, state = 'ready' AND entity_id IS NOT NULL
        FROM review_queue WHERE version = $3"
    );
    let Some((fingerprint, state, number, matched)) = sqlx::query_as::<
        _,
        (String, Option<String>, Option<i32>, Option<bool>),
    >(sqlx::AssertSqlSafe(sql))
    .bind(input.library_id)
    .bind(id)
    .bind(&input.version)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(conflict("review_changed"));
    };
    let operation = match &input.action {
        Keep => "metadata.kept",
        Reject => "metadata.rejected",
        Reopen => "metadata.reopened",
        EditTitle => "metadata.title_edited",
        ResetTitle => "metadata.title_reset",
        EditYear => "metadata.year_edited",
        ResetYear => "metadata.year_reset",
        EditOverview => "metadata.overview_edited",
        ResetOverview => "metadata.overview_reset",
        PinArtwork => "metadata.artwork_pinned",
        ResetArtwork => "metadata.artwork_reset",
        Match => "metadata.rematched",
        Original => "metadata.original_requested",
        Fingerprint => "metadata.fingerprint_requested",
        Season => "metadata.season_order",
        Absolute => "metadata.absolute_order",
    };
    if matches!(input.action, Keep) && matched != Some(true) {
        return Err(conflict("match_required"));
    }
    match input.action {
        // An album that fits no edition keeps the record that it has.
        Keep | Reject
            if sqlx::query(
                "UPDATE album_editions SET state='kept' WHERE album_id=$1 AND state='none_fits'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                != 0 => {}
        Keep | Reject => {
            sqlx::query(
                "INSERT INTO entity_metadata (entity_id, match_state, dismissed_fingerprint)
                 VALUES ($1, 'no_match', $2) ON CONFLICT (entity_id) DO UPDATE
                 SET dismissed_fingerprint = excluded.dismissed_fingerprint",
            )
            .bind(id)
            .bind(fingerprint)
            .execute(&mut *tx)
            .await?;
        }
        Reopen => {
            sqlx::query(
                "UPDATE entity_metadata SET dismissed_fingerprint = NULL WHERE entity_id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        EditTitle | ResetTitle => {
            let title = if matches!(input.action, EditTitle) {
                Some(
                    input
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| {
                            !title.is_empty()
                                && title.chars().count() <= 256
                                && !title.chars().any(char::is_control)
                        })
                        .ok_or_else(invalid)?,
                )
            } else {
                None
            };
            if !set_title(&mut tx, id, title)
                .await
                .map_err(ApiError::unavailable)?
            {
                return Err(conflict("title_unchanged"));
            }
        }
        EditYear | ResetYear | EditOverview | ResetOverview | PinArtwork | ResetArtwork => {
            if !matches!(
                kind.as_str(),
                "series" | "movie" | "season" | "episode" | "artist" | "album" | "track"
            ) {
                return Err(invalid());
            }
            fields::edit(&mut tx, id, &input).await?;
        }
        Fingerprint => {
            if kind != "track"
                || !enabled
                || matches!(state.as_deref(), Some("queued" | "pending" | "ready"))
            {
                return Err(conflict("match_busy_or_disabled"));
            }
            if !acoustid::connection(&mut *tx).await?.connected() {
                return Err(conflict("acoustid_not_connected"));
            }
            // Pin this attempt to the current file. The worker rechecks the
            // association before sending only the compressed fingerprint.
            let file = sqlx::query_scalar::<_, Uuid>(
                "SELECT f.id FROM entity_files ef JOIN library_files f ON f.id=ef.file_id
                 JOIN sonic_analysis a ON a.file_id=f.id JOIN entities e ON e.id=ef.entity_id
                 WHERE ef.entity_id=$1 AND f.status='ok' AND NOT f.rescan_needed
                   AND octet_length(a.fingerprint) BETWEEN 64 AND 65536
                   AND e.duration_ms BETWEEN 1000 AND 86400000
                 ORDER BY f.id LIMIT 1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| conflict("fingerprint_unavailable"))?;
            let queued = sqlx::query(
                "INSERT INTO entity_metadata AS m(entity_id,match_state,review_choice_key,lookup_retry_key,next_retry_at)
                 VALUES ($1,'queued',$2,$3,now()) ON CONFLICT(entity_id) DO UPDATE SET
                    match_state='queued',review_choice_key=$2,lookup_retry_key=$3,next_retry_at=now(),
                    last_error=NULL,attempts=0,lookup_request_key=NULL,refresh_request_key=NULL,
                    dismissed_fingerprint=CASE WHEN dismissed_fingerprint='undone' THEN 'undone' END
                 WHERE m.provider_entity_key IS NULL AND m.document_key IS NULL",
            ).bind(id).bind(format!("fingerprint:{file}")).bind(Uuid::now_v7()).execute(&mut *tx).await?;
            if queued.rows_affected() != 1 {
                return Err(conflict("review_changed"));
            }
        }
        Match | Original => {
            if !enabled
                || matches!(state.as_deref(), Some("queued" | "pending"))
                || (state.is_none()
                    && (!matches!(input.action, Match)
                        || !matches!(
                            kind.as_str(),
                            "series"
                                | "movie"
                                | "season"
                                | "episode"
                                | "artist"
                                | "album"
                                | "track"
                        )))
            {
                return Err(conflict("match_busy_or_disabled"));
            }
            let entity = if matches!(input.action, Match) {
                Some(
                    input
                        .entity_id
                        .filter(|v| !v.is_nil())
                        .ok_or_else(invalid)?,
                )
            } else {
                None
            };
            if state.is_none() {
                // A child without an automatic match has no lookup row yet.
                // The normal worker still verifies the requested record kind.
                sqlx::query(
                    "INSERT INTO entity_metadata(entity_id,match_state) VALUES($1,'no_match')
                     ON CONFLICT(entity_id) DO NOTHING",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            if !retry_in(&mut tx, id, entity).await? {
                return Err(conflict("missing_lookup_evidence"));
            }
        }
        Season | Absolute => {
            let absolute = matches!(input.action, Absolute);
            if kind != "season" || number.is_none() {
                return Err(conflict("numbered_season_required"));
            }
            if absolute
                && !sqlx::query_scalar::<_, bool>(
                    "SELECT count(*) > 0 AND count(*) = count(DISTINCT ep.absolute_number)
                     FROM entities e LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id = e.id
                     WHERE e.parent_id = $1 AND e.kind = 'episode' AND e.available",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?
            {
                return Err(conflict("absolute_positions_required"));
            }
            sqlx::query(
                "INSERT INTO entity_metadata (entity_id, match_state, season_order)
                 VALUES ($1, 'no_match', $2) ON CONFLICT (entity_id) DO UPDATE
                 SET season_order = excluded.season_order",
            )
            .bind(id)
            .bind(if absolute { "absolute" } else { "season" })
            .execute(&mut *tx)
            .await?;
            // The new metadata row version invalidates in-flight reconciliation.
            if enabled {
                queue_hierarchy(&mut tx, vec![id]).await?;
            }
        }
    }
    audit(&mut tx, &actor, operation, id).await?;
    tx.commit().await?;
    if matches!(
        operation,
        "metadata.artwork_pinned" | "metadata.artwork_reset"
    ) && let Err(error) = crate::http::client::prune_uploads(&pool, id).await
    {
        tracing::warn!(target: "heya::http::admin::metadata", %error, item = %id, "could not delete a replaced upload");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize, JsonSchema)]
#[schemars(rename = "LookupFilter")]
struct Filter {
    library_id: Option<Uuid>,
    /// Use blocked for available items without a lookup row. no_match also includes these items.
    state: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    /// Include the filtered total in the X-Total-Count header.
    include_total: Option<bool>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Lookup {
    id: Uuid,
    library_id: Uuid,
    kind: String,
    title: String,
    enabled: bool,
    #[schemars(extend("enum" = ["queued","pending","ready","no_match","needs_selection","failed"]))]
    state: String,
    attempts: i32,
    request_id: Option<Uuid>,
    entity_id: Option<Uuid>,
    /// An upstream error code or a local transport error. Providers can introduce new codes.
    error_code: Option<String>,
    due: Option<crate::Timestamp>,
    refresh_pending: bool,
    checked_at: Option<crate::Timestamp>,
    refresh_error: Option<String>,
    #[schemars(with = "Vec<Hit>")]
    #[sqlx(skip)]
    candidates: Vec<Hit>,
    /// The list answered before the candidates were read. Ask again.
    #[sqlx(skip)]
    candidates_pending: bool,
    /// How the candidates that hold recording details compare with the local file.
    #[sqlx(skip)]
    fingerprint_candidates: Vec<FingerprintCandidate>,
    /// Why a fingerprint bound the current record. Null for other matches.
    #[sqlx(skip)]
    fingerprint: Option<FingerprintMatch>,
}

async fn lookups(
    _: Admin,
    State(pool): State<PgPool>,
    Query(f): Query<Filter>,
) -> Result<List<Lookup>> {
    let total = if f.include_total == Some(true) {
        let items = lookup_items(f.state.as_deref());
        let sql = format!("{CATALOG}{items} SELECT count(*) FROM lookup_items");
        Some(
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(f.library_id)
                .bind(None::<Uuid>)
                .bind(&f.state)
                .fetch_one(&pool)
                .await?,
        )
    } else {
        None
    };
    Ok(page(read(pool, f, None).await?, total))
}

async fn lookup(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Lookup>> {
    read(pool, Filter::default(), Some(id))
        .await?
        .pop()
        .map(Json)
        .ok_or_else(hidden)
}
/// The items of one state, or of every state. The items of a state are read from
/// where few rows name them, and never looked for among all.
fn lookup_items(state: Option<&str>) -> String {
    let listed = "SELECT entity_id AS id FROM entity_metadata WHERE match_state =";
    let (sought, among) = match state {
        None => (String::new(), ""),
        Some(state) => {
            let ids = match state {
                // An item without a lookup row counts as one without a match.
                "no_match" | "blocked" => format!(
                    "{listed} 'no_match' UNION ALL SELECT u.entity_id FROM work u
                     WHERE u.queue='unlisted' AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id = u.entity_id)"
                ),
                "needs_selection" => format!("{listed} 'needs_review'"),
                _ => format!("{listed} $3"),
            };
            (
                format!(", sought AS MATERIALIZED ({ids})"),
                "q.id IN (SELECT id FROM sought) AND",
            )
        }
    };
    format!(
        "{sought}, lookup_items AS NOT MATERIALIZED (
            SELECT q.* FROM catalog q
            WHERE {among} ($3::text IS NULL OR coalesce(q.state, 'no_match') = $3
                   OR ($3 = 'blocked' AND q.state IS NULL))
              AND (q.state IS NOT NULL OR q.kind <> 'season'
                   OR EXISTS (SELECT FROM entity_specs s WHERE s.kind='season' AND s.id = q.id))
        )"
    )
}

/// How long the list waits for candidates. It says which ones are missing.
const CANDIDATES_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

async fn read(pool: PgPool, f: Filter, id: Option<Uuid>) -> Result<Vec<Lookup>> {
    let items = lookup_items(f.state.as_deref());
    // Few items wait for a time. Among all states the others come in the order
    // of their IDs, so that part stops after the rows it needs.
    let from = if f.state.is_none() && id.is_none() {
        "((SELECT * FROM lookup_items WHERE next_retry_at IS NOT NULL)
          UNION ALL (SELECT * FROM lookup_items WHERE next_retry_at IS NULL
                     ORDER BY id LIMIT $4::bigint + $5::bigint)) i"
    } else {
        "lookup_items"
    };
    // Page the local IDs before diagnosing ancestor matches or reading candidates.
    let sql = format!(
        r#"{CATALOG}{items}, page AS MATERIALIZED (
            SELECT * FROM {from} ORDER BY next_retry_at DESC NULLS LAST, id LIMIT $4 OFFSET $5
        )
        SELECT i.id, i.library_id, i.kind, i.title, i.enabled,
               coalesce(i.state, 'no_match') AS state,
               coalesce(i.attempts, pm.attempts, 0) AS attempts,
               i.lookup_request_key AS request_id, i.entity_id,
               CASE
                   WHEN i.state = 'ready' THEN NULL
                   WHEN i.last_error <> 'parent_required' THEN i.last_error
                   WHEN i.entity_id IS NOT NULL AND i.state IN ('queued', 'pending') THEN 'replacement_pending'
                   WHEN i.state IS NOT NULL AND i.last_error IS DISTINCT FROM 'parent_required'
                       THEN CASE WHEN i.state = 'no_match' THEN 'no_match' END
                   WHEN NOT i.enabled THEN 'enrichment_disabled'
                   WHEN i.kind IN ('book', 'audiobook') AND NOT (i.kind = ANY($6)) THEN 'unsupported_kind'
                   WHEN i.kind IN ('album', 'track') AND EXISTS (SELECT FROM entity_fields d
                       WHERE d.field_type='detail' AND d.entity_id = i.id AND d.key IN ('musicbrainz', 'musicbrainz_release', 'apple'))
                       THEN 'lookup_not_queued'
                   WHEN i.kind = 'track' AND (t.disc_number IS NULL OR t.track_number IS NULL)
                       THEN 'missing_track_position'
                   WHEN i.kind NOT IN ('track', 'album', 'episode', 'season') THEN 'missing_lookup_evidence'
                   WHEN p.id IS NULL OR NOT p.available THEN 'parent_missing'
                   WHEN pm.match_state IS NULL OR pm.match_state = 'no_match' THEN 'parent_unmatched'
                   WHEN pm.match_state IN ('queued', 'pending') THEN 'parent_pending'
                   WHEN pm.match_state = 'needs_review' THEN 'parent_selection_required'
                   WHEN pm.match_state <> 'ready' THEN 'parent_failed'
                   WHEN pm.document_key IS NULL AND pm.last_error IS NOT NULL THEN 'parent_refresh_failed'
                   WHEN pm.document_key IS NULL THEN 'parent_refresh_pending'
                   WHEN pm.next_retry_at IS NOT NULL THEN coalesce(pm.last_error, 'parent_reconciliation_pending')
                   ELSE coalesce(pm.last_error, 'parent_reconciliation_required')
               END AS error_code,
               CASE WHEN i.state IS NULL OR i.last_error = 'parent_required' THEN pm.next_retry_at
                    ELSE i.next_retry_at END AS due,
               coalesce(i.state = 'ready' AND i.next_retry_at IS NOT NULL, false) AS refresh_pending,
               i.refreshed_at AS checked_at,
               CASE WHEN i.state = 'ready' THEN i.last_error END AS refresh_error
        FROM page i LEFT JOIN entities p ON p.id = i.parent_id
        LEFT JOIN entity_metadata pm ON pm.entity_id = p.id
        LEFT JOIN entity_specs t ON t.kind='track' AND t.id = i.id
        ORDER BY i.next_retry_at DESC NULLS LAST, i.id"#
    );
    let mut rows = sqlx::query_as::<_, Lookup>(sqlx::AssertSqlSafe(sql))
        .bind(f.library_id)
        .bind(id)
        .bind(f.state)
        .bind(limit(f.limit))
        .bind(offset(f.offset, None)?)
        .bind(&heya_metadata_client::api::KINDS[..])
        .fetch_all(&pool)
        .await?;

    // The chooser opens from either endpoint. Load live candidates only for
    // accessible rows awaiting a choice, with no transaction held during I/O.
    let pool = &pool;
    let waits =
        |row: &Lookup| row.enabled && row.state == "needs_selection" && row.request_id.is_some();
    let listed = id.is_none();
    if listed {
        let keys: Vec<_> = rows
            .iter()
            .filter(|row| waits(row))
            .filter_map(|row| Some(cache::Key::Hits(row.id, row.request_id?)))
            .collect();
        for key in &keys {
            cache::want_alone(pool, key.clone());
        }
        cache::wait(&keys, tokio::time::Instant::now() + CANDIDATES_WAIT).await;
    }
    stream::iter(rows.iter_mut().filter(|row| waits(row)))
    .for_each_concurrent(8, |row| async move {
        if listed {
            match row.request_id.and_then(|receipt| cache::hits(row.id, receipt)) {
                // A read that failed has no candidates to show.
                Some(hits) => row.candidates = hits.map_or_else(Vec::new, |hits| hits.to_vec()),
                None => {
                    row.candidates_pending = true;
                    return;
                }
            }
        } else {
            row.candidates = candidates(pool, row.id).await;
        }
        match fingerprint_candidates(pool, row.id, &row.candidates).await {
            Ok(evidence) => row.fingerprint_candidates = evidence,
            Err(error) => {
                tracing::warn!(target: "heya::http::admin::metadata", item = %row.id, %error, "could not compare fingerprint candidates")
            }
        }
    })
    .await;
    let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
    let mut found = fingerprint_matches(pool, &ids).await?;
    for row in &mut rows {
        row.fingerprint = found.remove(&row.id);
    }
    Ok(rows)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReviewSearch {
    /// A title, alias or provider ID, up to 256 UTF-8 bytes.
    q: String,
}

#[derive(Serialize, JsonSchema)]
struct ReviewMatch {
    id: Uuid,
    title: String,
    date: Option<String>,
    /// The provider's season or season/episode, when applicable.
    slot: Option<String>,
    already_linked: bool,
}

async fn matches_for_review(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(filter): Query<ReviewSearch>,
) -> Result<Json<Vec<ReviewMatch>>> {
    let q = filter.q.trim();
    if q.is_empty() || q.len() > 256 || q.chars().any(char::is_control) {
        return Err(invalid());
    }
    let (library, current, series): (Uuid, Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT e.library_id,m.provider_entity_key,
            (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=CASE e.kind
                WHEN 'season' THEN e.parent_id WHEN 'episode' THEN p.parent_id END
              AND key='tmdb' ORDER BY ordinal DESC LIMIT 1)
         FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
            AND c.key='metadata_lookups' AND c.value='true'
         LEFT JOIN entities p ON p.id=e.parent_id AND p.library_id=l.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE e.id=$1 AND e.available
           AND e.kind IN ('movie','series','season','episode','artist','album','track')",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    let hits = crate::metadata::review_search(&pool, id, q.to_owned(), series.as_deref())
        .await
        .map_err(ApiError::unavailable)?;
    let ids: Vec<_> = hits.iter().filter_map(|(hit, _)| hit.id).collect();
    let linked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT m.provider_entity_key FROM entity_metadata m
         JOIN entities e ON e.id=m.entity_id AND e.available AND e.library_id=$1
         WHERE m.provider_entity_key=ANY($2)",
    )
    .bind(library)
    .bind(ids)
    .fetch_all(&pool)
    .await?;
    Ok(Json(
        hits.into_iter()
            .filter_map(|(hit, slot)| {
                let id = hit.id.filter(|id| Some(*id) != current)?;
                Some(ReviewMatch {
                    id,
                    title: hit.title,
                    date: hit.date,
                    slot,
                    already_linked: linked.contains(&id),
                })
            })
            .collect(),
    ))
}

async fn candidates(pool: &PgPool, id: Uuid) -> Vec<Hit> {
    match review_candidates(pool, id).await {
        Ok(hits) => hits,
        Err(error) => {
            tracing::warn!(target: "heya::http::admin::metadata", item = %id, %error, "could not read metadata review candidates");
            Vec::new()
        }
    }
}

async fn library_enabled(tx: &mut PgConnection, id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT coalesce((SELECT value = 'true' FROM libraries_config
                 WHERE library_id = l.id AND library_path_id IS NULL AND key = 'metadata_lookups'
                 FOR SHARE), false)
         FROM libraries l WHERE l.id = $1 AND l.removed_at IS NULL FOR SHARE OF l",
    )
    .bind(id)
    .fetch_one(tx)
    .await?)
}

async fn active(tx: &mut PgConnection, id: Uuid) -> Result<()> {
    let library_id: Uuid = sqlx::query_scalar(
        "SELECT e.library_id FROM entities e JOIN libraries l ON l.id = e.library_id
         WHERE e.id = $1 AND e.available AND l.removed_at IS NULL
         FOR UPDATE OF e FOR SHARE OF l",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !library_enabled(tx, library_id).await? {
        return Err(conflict("enrichment_disabled"));
    }
    Ok(())
}

async fn retry(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    active(&mut tx, id).await?;
    let own_lookup: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_metadata WHERE entity_id = $1
           AND last_error IS DISTINCT FROM 'parent_required'
           AND (match_state IN ('failed', 'needs_review') OR (match_state = 'no_match'
                AND (language IS NOT NULL OR evidence_fingerprint IS NOT NULL OR last_error IS NOT NULL))))",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if own_lookup {
        if !retry_in(&mut tx, id, None).await? {
            return Err(conflict("not_retryable"));
        }
    } else if !crate::metadata::start_root(&mut tx, id)
        .await
        .map_err(ApiError::unavailable)?
    {
        // For an unbound child, requeue the matched parent's reconciliation.
        let queued = sqlx::query(
            "UPDATE entity_metadata pm SET next_retry_at = now(), attempts = 0, last_error = NULL
             FROM entities e JOIN entities p ON p.id = e.parent_id AND p.available
             LEFT JOIN entity_metadata m ON m.entity_id = e.id
             LEFT JOIN entity_specs t ON t.kind='track' AND t.id = e.id
             LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id = e.id
             LEFT JOIN entity_specs s ON s.kind='season' AND s.id = e.id
             WHERE e.id = $1 AND pm.entity_id = p.id AND pm.match_state = 'ready' AND pm.next_retry_at IS NULL
               AND (m.entity_id IS NULL OR (m.match_state = 'no_match' AND m.provider_entity_key IS NULL
                    AND m.dismissed_fingerprint IS NULL AND m.review_choice_key IS NULL))
               AND CASE e.kind
                   WHEN 'track' THEN t.track_number IS NOT NULL
                   WHEN 'episode' THEN ep.episode_number IS NOT NULL
                       AND (pm.season_order IS DISTINCT FROM 'absolute' OR ep.absolute_number IS NOT NULL)
                   WHEN 'season' THEN s.season_number IS NOT NULL
                   ELSE e.kind = 'album' END",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if queued.rows_affected() != 1 {
            return Err(conflict("not_retryable"));
        }
    }
    audit(&mut tx, &actor, "metadata.retried", id).await?;
    tx.commit().await?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "MatchChoice")]
struct Choice {
    /// Use the provider candidate token when present, otherwise the catalog ID.
    choice: Uuid,
    /// Names this choice for an undo. Calls of one action share it. The
    /// server makes one when it is left out.
    batch: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct Selected {
    /// Send this to the library's undo to take the choice back.
    undo: Uuid,
}

async fn select(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(data): Json<Choice>,
) -> Result<(StatusCode, Json<Selected>)> {
    let batch = undo::batch(&pool, &actor, data.batch).await?;
    let current = read(pool.clone(), Filter::default(), Some(id))
        .await?
        .pop()
        .ok_or_else(hidden)?;
    if !current.enabled {
        return Err(conflict("enrichment_disabled"));
    }
    let receipt = current
        .request_id
        .filter(|_| {
            current
                .candidates
                .iter()
                .any(|hit| hit.candidate.or(hit.id) == Some(data.choice))
        })
        .ok_or_else(|| conflict("invalid_candidate"))?;

    let mut tx = pool.begin().await?;
    active(&mut tx, id).await?;
    let current_receipt = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT lookup_request_key FROM entity_metadata
         WHERE entity_id = $1 AND match_state = 'needs_review' FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if current_receipt != Some(receipt) {
        return Err(conflict("invalid_candidate"));
    }
    undo::remember(&mut tx, batch, Some(actor.0.user), id, data.choice).await?;
    if !select_in(&mut tx, &id.to_string(), data.choice).await? {
        return Err(conflict("invalid_candidate"));
    }
    audit(&mut tx, &actor, "metadata.selected", id).await?;
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Selected { undo: batch })))
}

#[derive(Serialize, JsonSchema)]
struct Revalidation {
    /// Matched items newly marked for refresh. Pending work is not counted twice.
    queued: i64,
}

async fn refresh_item(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Revalidation>)> {
    let mut tx = pool.begin().await?;
    active(&mut tx, id).await?;
    let matched: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM entity_metadata WHERE entity_id = $1
                        AND match_state = 'ready' AND provider_entity_key IS NOT NULL)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !matched {
        return Err(conflict("match_required"));
    }
    let queued = recheck(&mut tx, Recheck::Item(id)).await?;
    if queued > 0 {
        audit(&mut tx, &actor, "metadata.refreshed", id).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Revalidation { queued })))
}

async fn refresh_library(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<(StatusCode, Json<Revalidation>)> {
    let mut tx = pool.begin().await?;
    if !library_enabled(&mut tx, id).await? {
        return Err(conflict("enrichment_disabled"));
    }
    let queued = recheck(&mut tx, Recheck::Library(id)).await?;
    if queued > 0 {
        audit(&mut tx, &actor, "library.refreshed", id).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(Revalidation { queued })))
}
