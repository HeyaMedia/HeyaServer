//! "Fix it as best you can." A run looks at every title that waits for a
//! person and writes down which record it would take, and why. Nothing changes
//! until an administrator starts the same run for good. Then it takes what it
//! wrote down, and leaves out what changed since. What a person chose, refused
//! or took back is never part of a run. One undo takes the whole run back.
//! A model can look at the titles that are left. It only suggests.

use std::{cmp::Reverse, collections::HashMap, time::Duration};

use aide::axum::routing::get_with;
use heya_metadata_client::api::{Hit, versions::same_cut};
use sqlx::postgres::PgAdvisoryLock;
use tokio::time::Instant;

mod ask;

use super::{
    agree::{named, same_title},
    cache::{self, Key},
    grouping::unattended_client,
    review::{self, Judged, Wanted},
    settles::settles,
    *,
};
use crate::{http::ai, metadata::review_candidates};

const ROUND: i64 = 20;
const PAUSE: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_secs(3);
/// The reads of one round.
const WAIT: Duration = Duration::from_secs(20);
/// A title whose candidates could not be read is tried this often.
const TRIES: u32 = 3;
const EXAMPLES: i64 = 20;
/// Of what a model suggests, because a person looks at each.
const SUGGESTIONS: i64 = 200;
/// The most groups and titles that one approval names.
const CHOSEN: usize = 1_000;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/libraries/{id}/review/fix",
        get_with(read, |op| {
            admin(op, "adminReviewFix")
                .summary("Read the newest run that fixes matches, with counts and examples")
                .response::<200, Json<Fixes>>()
                .response::<404, Json<Problem>>()
        })
        .post_with(start, |op| {
            errors::<409>(
                admin(op, "adminFixMatches")
                    .summary("Look at what could be fixed, or fix what a run found")
                    .description(
                        "Start with `dry_run`. It changes nothing and goes on after the answer: \
                         read it again until its state is `found`. Then send its `run` without \
                         `dry_run`. The library's undo takes the run as `undo`, for 30 days. \
                         What a model suggested is taken only when `rules` or `items` names it.",
                    )
                    .response::<202, Json<Fixes>>()
                    .response::<404, Json<Problem>>(),
                &["enrichment_disabled", "fix_running", "dry_run_first"],
            )
        })
        .patch_with(steer, |op| {
            errors::<409>(
                admin(op, "adminSteerFix")
                    .summary("Pause, resume or end a run, or let a model look at what it left")
                    .response::<200, Json<Fixes>>()
                    .response::<404, Json<Problem>>(),
                &[
                    "fix_over",
                    "off",
                    "off_for_account",
                    "no_key",
                    "limit_reached",
                    "key_refused",
                    "no_credit",
                    "model_unknown",
                    "waiting",
                    "unreachable",
                ],
            )
        }),
    )
}

#[derive(Serialize, JsonSchema, Default)]
struct Fixes {
    /// The newest run of the library.
    fix: Option<Fix>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MatchFix")]
struct Fix {
    /// Send this to fix what was found, and later to the library's undo.
    run: Uuid,
    kind: Option<String>,
    /// looking, found, fixing, done or cancelled.
    state: String,
    paused: bool,
    created_at: crate::Timestamp,
    finished_at: Option<crate::Timestamp>,
    /// Titles that wait, and how many of them the run has looked at.
    total: i64,
    examined: i64,
    /// Titles that it would fix, those that it fixed, and those of them that
    /// were taken back.
    fixable: i64,
    fixed: i64,
    undone: i64,
    /// A model looks at titles that the rules left, how many it has looked at,
    /// and how many it still could.
    asking: bool,
    asked: i64,
    to_ask: i64,
    /// Why the model stopped before the end: a code of the AI errors.
    ai_trouble: Option<String>,
    /// What speaks for the records, the best reason first.
    rules: Vec<Part>,
    /// Why the others are left alone.
    left: Vec<Part>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MatchFixPart")]
struct Part {
    /// Of `rules`: songs, most_songs, song_count, length, only, edition,
    /// model (it is sure) or model_likely. Of
    /// `left`: no_candidates, several_candidates, same_name, kind_mismatch,
    /// title_differs, artist_differs, year_differs, songs_differ,
    /// length_differs, namesake, changed or unread.
    code: String,
    kind: String,
    count: i64,
    /// Up to 20, or 200 of what a model suggests.
    examples: Vec<Example>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "MatchFixExample")]
struct Example {
    #[serde(skip)]
    code: String,
    #[serde(skip)]
    fixes: bool,
    #[serde(skip)]
    kind: String,
    #[serde(skip)]
    count: i64,
    id: Uuid,
    title: String,
    artist: Option<String>,
    year: Option<i32>,
    record_title: Option<String>,
    record_artist: Option<String>,
    record_year: Option<i32>,
    /// What the model says about it, in the language of the administrator.
    why: Option<String>,
    /// fixed, changed or failed, once the run came to it.
    result: Option<String>,
}

/// The best reason first.
const RULES: [&str; 8] = [
    "songs",
    "length",
    "most_songs",
    "song_count",
    "edition",
    "only",
    "model",
    "model_likely",
];

async fn library_there(pool: &PgPool, id: Uuid) -> Result<()> {
    sqlx::query("SELECT id FROM libraries WHERE id=$1 AND removed_at IS NULL")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(())
}

async fn newest(pool: &PgPool, library: Uuid) -> Result<Fixes> {
    #[derive(sqlx::FromRow)]
    struct Run {
        id: Uuid,
        kind: Option<String>,
        state: String,
        paused: bool,
        asking: bool,
        ai_trouble: Option<String>,
        created_at: crate::Timestamp,
        finished_at: Option<crate::Timestamp>,
    }
    let run: Option<Run> = sqlx::query_as(
        "SELECT id,kind,state,paused,asking,ai_trouble,created_at,finished_at FROM review_fixes
         WHERE library_id=$1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(library)
    .fetch_optional(pool)
    .await?;
    let Some(run) = run else {
        return Ok(Fixes::default());
    };
    let (total, examined, fixable, fixed, undone, asked, to_ask) =
        sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64, i64)>(
            "SELECT count(*),count(*) FILTER (WHERE rule IS NOT NULL OR reason IS NOT NULL),
                count(rule),count(*) FILTER (WHERE result='fixed'),
                (SELECT count(*) FROM metadata_undo u
                 WHERE u.batch_id=$1 AND u.entity_id=u.root_id AND u.undone_at IS NOT NULL),
                count(*) FILTER (WHERE asked),
                count(*) FILTER (WHERE NOT asked AND reason=ANY($2) AND result IS NULL
                    AND lookup_request_key IS NOT NULL)
         FROM review_fix_items WHERE fix_id=$1",
        )
        .bind(run.id)
        .bind(ask::REASONS.as_slice())
        .fetch_one(pool)
        .await?;
    let rows: Vec<Example> = sqlx::query_as(
        "SELECT x.code,x.fixes,x.kind,x.count,x.id,x.title,p.display_title AS artist,x.year,
                x.record_title,x.record_artist,x.record_year,x.result,x.why
         FROM (SELECT coalesce(i.rule,i.reason) AS code,i.rule IS NOT NULL AS fixes,e.kind,
                      count(*) OVER part AS count,
                      row_number() OVER (part ORDER BY i.entity_id) AS place,
                      e.id,e.title,e.year,i.record_title,i.record_artist,i.record_year,i.result,i.why,
                      CASE e.kind WHEN 'album' THEN e.parent_id
                          WHEN 'track' THEN (SELECT parent_id FROM entities a WHERE a.id=e.parent_id)
                      END AS artist_id
               FROM review_fix_items i JOIN entities e ON e.id=i.entity_id
               WHERE i.fix_id=$1 AND (i.rule IS NOT NULL OR i.reason IS NOT NULL)
               WINDOW part AS (PARTITION BY coalesce(i.rule,i.reason),i.rule IS NOT NULL,e.kind)) x
         LEFT JOIN entities p ON p.id=x.artist_id
         WHERE x.place<=CASE WHEN x.code LIKE 'model%' THEN $3 ELSE $2 END ORDER BY x.count DESC,x.kind,x.code,x.place",
    )
    .bind(run.id)
    .bind(EXAMPLES)
    .bind(SUGGESTIONS)
    .fetch_all(pool)
    .await?;
    let (mut rules, mut left) = (Vec::<Part>::new(), Vec::<Part>::new());
    for row in rows {
        let parts = if row.fixes { &mut rules } else { &mut left };
        match parts
            .iter_mut()
            .find(|part| part.code == row.code && part.kind == row.kind)
        {
            Some(part) => part.examples.push(row),
            None => parts.push(Part {
                code: row.code.clone(),
                kind: row.kind.clone(),
                count: row.count,
                examples: vec![row],
            }),
        }
    }
    rules.sort_by_key(|part| RULES.iter().position(|rule| *rule == part.code));
    Ok(Fixes {
        fix: Some(Fix {
            run: run.id,
            kind: run.kind,
            state: run.state,
            paused: run.paused,
            created_at: run.created_at,
            finished_at: run.finished_at,
            total,
            examined,
            fixable,
            fixed,
            undone,
            asking: run.asking,
            asked,
            to_ask,
            ai_trouble: run.ai_trouble,
            rules,
            left,
        }),
    })
}

async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Fixes>> {
    library_there(&pool, id).await?;
    Ok(Json(newest(&pool, id).await?))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "MatchFixStart")]
struct Start {
    /// Only look, and change nothing.
    dry_run: bool,
    /// movie, series, artist, album, track, book or audiobook. With `dry_run`.
    kind: Option<String>,
    /// The run whose findings are carried out. Without `dry_run`.
    run: Option<Uuid>,
    /// Codes of the groups to carry out, and single titles. With neither,
    /// everything is carried out but what a model suggested.
    rules: Option<Vec<String>>,
    items: Option<Vec<Uuid>>,
}

async fn start(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Start>,
) -> Result<(StatusCode, Json<Fixes>)> {
    if input.kind.as_deref().is_some_and(|v| !KINDS.contains(&v))
        || input.dry_run == input.run.is_some()
        || (input.kind.is_some() && !input.dry_run)
        || (input.dry_run && (input.rules.is_some() || input.items.is_some()))
        || (input.rules.iter().flatten()).any(|rule| !RULES.contains(&rule.as_str()))
        || input
            .items
            .as_ref()
            .is_some_and(|items| items.len() > CHOSEN)
    {
        return Err(invalid());
    }
    review::library_takes_choices(&pool, id).await?;
    let mut tx = pool.begin().await?;
    if let Some(run) = input.run {
        // Who starts it can take it back.
        let begun = sqlx::query(
            "UPDATE review_fixes f SET state='fixing',paused=false,asking=false,account_id=$3
             WHERE f.id=$1 AND f.library_id=$2 AND f.state='found'
               AND NOT EXISTS (SELECT FROM review_fixes o
                   WHERE o.library_id=$2 AND o.created_at>f.created_at)",
        )
        .bind(run)
        .bind(id)
        .bind(actor.0.user)
        .execute(&mut *tx)
        .await?;
        if begun.rows_affected() == 0 {
            return Err(conflict("dry_run_first"));
        }
        sqlx::query(
            "UPDATE review_fix_items SET chosen=CASE WHEN $2::text[] IS NULL AND $3::uuid[] IS NULL
                 THEN rule NOT LIKE 'model%'
                 ELSE coalesce(rule=ANY($2),false) OR coalesce(entity_id=ANY($3),false) END
             WHERE fix_id=$1 AND rule IS NOT NULL AND result IS NULL",
        )
        .bind(run)
        .bind(&input.rules)
        .bind(&input.items)
        .execute(&mut *tx)
        .await?;
        audit(&mut tx, &actor, "metadata.fix_started", id).await?;
    } else {
        look(&mut tx, &actor, id, input.kind.as_deref()).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::ACCEPTED, Json(newest(&pool, id).await?)))
}

/// Write down every title that waits for a person, without looking at it yet.
async fn look(
    conn: &mut PgConnection,
    actor: &Admin,
    library: Uuid,
    kind: Option<&str>,
) -> Result<()> {
    // What nobody carried out says nothing any more, and the undo ends after
    // 30 days as well.
    sqlx::query(
        "DELETE FROM review_fixes WHERE library_id=$1
           AND (state='found' OR created_at<now()-interval '30 days'
                AND state IN ('done','cancelled'))",
    )
    .bind(library)
    .execute(&mut *conn)
    .await?;
    let run = Uuid::now_v7();
    let made = sqlx::query(
        "INSERT INTO review_fixes(id,library_id,kind,account_id,state)
         VALUES ($1,$2,$3,$4,'looking')
         ON CONFLICT (library_id) WHERE state IN ('looking','fixing') DO NOTHING",
    )
    .bind(run)
    .bind(library)
    .bind(kind)
    .bind(actor.0.user)
    .execute(&mut *conn)
    .await?;
    if made.rows_affected() == 0 {
        return Err(conflict("fix_running"));
    }
    // The approval starts from the same titles. A file that a person placed,
    // and a title that a person took back, stay as they are.
    let sql = format!(
        "INSERT INTO review_fix_items(fix_id,entity_id,lookup_request_key)
         SELECT $1,e.id,m.lookup_request_key
         FROM (SELECT entity_id,lookup_request_key FROM entity_metadata
               WHERE match_state='needs_review' AND dismissed_fingerprint IS NULL
                 AND review_choice_key IS NULL AND lookup_request_key IS NOT NULL OFFSET 0) m
         CROSS JOIN LATERAL (SELECT id,parent_id,kind FROM entities
             WHERE id=m.entity_id AND library_id=$2 AND available OFFSET 0) e
         WHERE ($3::text IS NULL OR e.kind=$3) AND ({}) IS NULL
           AND NOT EXISTS (SELECT FROM entity_files f JOIN library_files_details d
                   ON d.file_id=f.file_id AND d.key='assigned'
               WHERE f.entity_id=e.id)
           AND NOT EXISTS (SELECT FROM entities c JOIN entity_files f ON f.entity_id=c.id
               JOIN library_files_details d ON d.file_id=f.file_id AND d.key='assigned'
               WHERE c.parent_id=e.id)
         UNION ALL
         SELECT $1,e.id,NULL FROM album_editions x
         JOIN entities e ON e.id=x.album_id AND e.library_id=$2 AND e.available
         JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
         WHERE {} AND ($3::text IS NULL OR $3='album')
           AND NOT EXISTS (SELECT FROM metadata_undo u WHERE u.root_id=e.id
               AND u.entity_id=e.id AND u.choice_key='keep' AND u.undone_at IS NOT NULL)",
        settles("e.id", "e.parent_id", "e.kind", "true"),
        edition_asks!("e.title")
    );
    sqlx::query("SET LOCAL jit=off").execute(&mut *conn).await?;
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(run)
        .bind(library)
        .bind(kind)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "MatchFixAction")]
enum Action {
    Pause,
    Resume,
    /// What is fixed already stays, and the undo still works.
    Cancel,
    /// Let a model look at the titles that the rules left. It only suggests.
    Ask,
    StopAsking,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "MatchFixSteer")]
struct Steer {
    run: Uuid,
    action: Action,
}

async fn steer(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Steer>,
) -> Result<Json<Fixes>> {
    library_there(&pool, id).await?;
    if let Action::Ask | Action::StopAsking = input.action {
        let ask = matches!(input.action, Action::Ask);
        if ask {
            may_ask(&pool, &actor).await?;
        }
        let changed = sqlx::query(
            "UPDATE review_fixes f SET asking=$3,ai_trouble=NULL,
                 account_id=CASE WHEN $3 THEN $4 ELSE account_id END
             WHERE id=$1 AND library_id=$2 AND state='found' AND NOT EXISTS (
                 SELECT FROM review_fixes o WHERE o.library_id=$2 AND o.created_at>f.created_at)",
        )
        .bind(input.run)
        .bind(id)
        .bind(ask)
        .bind(actor.0.user)
        .execute(&pool)
        .await?;
        if changed.rows_affected() == 0 {
            return Err(conflict("fix_over"));
        }
        return Ok(Json(newest(&pool, id).await?));
    }
    let changed = sqlx::query(
        "UPDATE review_fixes SET paused=($3='pause'),
             state=CASE WHEN $3='cancel' THEN 'cancelled' ELSE state END,
             finished_at=CASE WHEN $3='cancel' THEN now() ELSE finished_at END
         WHERE id=$1 AND library_id=$2 AND state IN ('looking','fixing')",
    )
    .bind(input.run)
    .bind(id)
    .bind(match input.action {
        Action::Pause => "pause",
        Action::Resume => "resume",
        Action::Cancel | Action::Ask | Action::StopAsking => "cancel",
    })
    .execute(&pool)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(conflict("fix_over"));
    }
    Ok(Json(newest(&pool, id).await?))
}

/// Whether the model can be asked now, and this administrator has not turned AI
/// off for itself.
async fn may_ask(pool: &PgPool, actor: &Admin) -> Result<()> {
    if let Some(trouble) = ask::closed(pool, Some(actor.0.user)).await? {
        return Err(conflict(trouble.code()));
    }
    let settings = ai::Settings::read(pool).await?;
    match settings.trouble(pool, ai::Task::Tidy).await? {
        Some(trouble) => Err(conflict(trouble.code())),
        None => Ok(()),
    }
}

/// Carry on with the runs, a few titles at a time. Never ends.
pub(super) async fn run(pool: &PgPool) {
    let mut later = Later::default();
    let mut broken = ask::Broken::default();
    loop {
        let pause = match pass(pool, &mut later, &mut broken).await {
            Ok(true) => PAUSE,
            Ok(false) => IDLE,
            Err(error) => {
                tracing::warn!(target: "heya::http::admin::metadata::fix", %error, "could not go on with fixing matches");
                Duration::from_secs(30)
            }
        };
        tokio::time::sleep(pause).await;
    }
}

/// Titles that could not be read yet: how often, and when last.
type Later = HashMap<(Uuid, Uuid), (u32, Instant)>;

fn api(error: ApiError) -> anyhow::Error {
    anyhow::anyhow!(error.into_problem().1.code)
}

/// False when there is nothing to do now.
async fn pass(pool: &PgPool, later: &mut Later, broken: &mut ask::Broken) -> anyhow::Result<bool> {
    let open: Option<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT f.id,f.state,f.account_id FROM review_fixes f
         JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL
         WHERE f.state IN ('looking','fixing') AND NOT f.paused OR f.state='found' AND f.asking
         ORDER BY f.state='found',f.created_at LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    let Some((run, state, account)) = open else {
        later.clear();
        return Ok(false);
    };
    let Some(client) = unattended_client() else {
        return Ok(false);
    };
    // A silent or full service is asked later.
    if client.lookup_places().await == 0 {
        return Ok(false);
    }
    let lock = PgAdvisoryLock::new("heya:metadata:review_fix");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok(false);
    };
    if state == "found" {
        ask::round(pool, run, account, later, broken).await?;
        return Ok(true);
    }
    let (more, over) = if state == "looking" {
        (examine(pool, run, later).await?, "found")
    } else {
        (carry_out(pool, run, account).await?, "done")
    };
    if !more {
        sqlx::query(
            // What nobody has chosen yet can still be.
            "UPDATE review_fixes SET state=CASE WHEN x.open THEN 'found' ELSE $2 END,
                 finished_at=CASE WHEN $2='done' AND NOT x.open THEN now() END
             FROM (SELECT $2='done' AND EXISTS (SELECT FROM review_fix_items
                 WHERE fix_id=$1 AND rule IS NOT NULL AND result IS NULL) AS open) x
             WHERE id=$1 AND state=$3",
        )
        .bind(run)
        .bind(over)
        .bind(&state)
        .execute(pool)
        .await?;
    }
    Ok(true)
}

/// What a run takes for a title.
struct Pick {
    rule: &'static str,
    record: Uuid,
    title: String,
    artist: Option<String>,
    year: Option<i32>,
}

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    kind: String,
    title: String,
    own_title: String,
    receipt: Option<Uuid>,
    /// It waits for no choice any more: a person or another lookup was first.
    changed: bool,
    /// Of an album that has a record.
    record_id: Option<Uuid>,
    record_title: Option<String>,
}

/// Look at the next titles. False when all are done.
async fn examine(pool: &PgPool, run: Uuid, later: &mut Later) -> anyhow::Result<bool> {
    let waiting: Vec<Uuid> = later
        .iter()
        .filter(|((of, _), (_, at))| *of == run && at.elapsed() < WAIT)
        .map(|((_, id), _)| *id)
        .collect();
    let due: Vec<Due> = sqlx::query_as(
        "SELECT e.id,e.kind,e.display_title AS title,e.title AS own_title,
                i.lookup_request_key AS receipt,m.provider_entity_key AS record_id,x.record_title,
                i.lookup_request_key IS NOT NULL AND (m.match_state='needs_review'
                    AND m.lookup_request_key IS NOT NULL AND m.review_choice_key IS NULL
                    AND m.dismissed_fingerprint IS NULL) IS NOT TRUE AS changed
         FROM review_fix_items i JOIN entities e ON e.id=i.entity_id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN album_editions x ON x.album_id=e.id
         WHERE i.fix_id=$1 AND i.result IS NULL AND i.reason IS NULL AND i.rule IS NULL
           AND i.entity_id NOT IN (SELECT unnest($2::uuid[]))
         ORDER BY i.entity_id LIMIT $3",
    )
    .bind(run)
    .bind(&waiting)
    .bind(ROUND)
    .fetch_all(pool)
    .await?;
    if due.is_empty() {
        return Ok(!waiting.is_empty());
    }
    for item in due.iter().filter(|item| item.receipt.is_none()) {
        // It has its record. Only the lengths of the songs fit no edition, as
        // with another master or a file that was cut. An equal title is enough
        // to leave it at that.
        let found = match (item.record_id, item.record_title.as_deref()) {
            (Some(record), Some(title)) if same_title(&item.own_title, title) => Ok(Pick {
                rule: "edition",
                record,
                title: title.to_owned(),
                artist: None,
                year: None,
            }),
            _ => Err("title_differs"),
        };
        note(pool, run, item.id, found).await?;
    }
    for item in due.iter().filter(|item| item.changed) {
        note(pool, run, item.id, Err("changed")).await?;
    }
    // The matcher searches again at times. The newest suggestions count.
    let open: Vec<Uuid> = due
        .iter()
        .filter(|item| item.receipt.is_some() && !item.changed)
        .map(|item| item.id)
        .collect();
    sqlx::query(
        "UPDATE review_fix_items i SET lookup_request_key=m.lookup_request_key
         FROM entity_metadata m WHERE i.fix_id=$1 AND i.entity_id=ANY($2)
           AND m.entity_id=i.entity_id AND m.lookup_request_key IS NOT NULL
           AND m.lookup_request_key IS DISTINCT FROM i.lookup_request_key",
    )
    .bind(run)
    .bind(&open)
    .execute(pool)
    .await?;
    let items = due
        .iter()
        .filter(|item| item.receipt.is_some() && !item.changed)
        .map(|item| (item.id, item.kind.clone(), item.title.clone()))
        .collect();
    let wanted = review::wanted_all(pool, items).await.map_err(api)?;
    let until = Instant::now() + WAIT;
    cache::unattended(async {
        let found = review::gather(pool, &wanted, until).await.map_err(api)?;
        // The songs of each album that could be it.
        let mut keys = Vec::new();
        for ((id, wanted), found) in wanted.iter().zip(&found) {
            if let (true, Some(Ok(hits))) = (wanted.kind == "album", found) {
                for (hit, _) in agreeing(wanted, hits) {
                    keys.extend(hit.id.map(|record| Key::Songs(*id, record)));
                }
            }
        }
        for key in &keys {
            cache::want(pool, key.clone());
        }
        cache::wait(&keys, until).await;
        for ((id, wanted), found) in wanted.iter().zip(&found) {
            let songs: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM entities WHERE parent_id=$1 AND kind='track' AND available",
            )
            .bind(id)
            .fetch_one(pool)
            .await?;
            let mut picked = pick(*id, wanted, songs as usize, found);
            if let (Ok(best), "album") = (&picked, wanted.kind.as_str())
                && let Some(client) = unattended_client()
            {
                // Two artists of one name.
                match sure::namesake(pool, client, *id, best.record).await {
                    Ok(None) => {}
                    Ok(Some(_)) => picked = Err("namesake"),
                    Err(_) => picked = Err("unread"),
                }
            }
            if matches!(picked, Err("unread" | "candidates_unavailable")) {
                let tries = later.entry((run, *id)).or_insert((0, Instant::now()));
                *tries = (tries.0 + 1, Instant::now());
                if tries.0 < TRIES {
                    continue;
                }
                picked = Err("unread");
            }
            later.remove(&(run, *id));
            note(pool, run, *id, picked).await?;
        }
        anyhow::Ok(())
    })
    .await?;
    Ok(true)
}

async fn note(
    pool: &PgPool,
    run: Uuid,
    id: Uuid,
    found: std::result::Result<Pick, &'static str>,
) -> sqlx::Result<()> {
    let (pick, reason) = match found {
        Ok(pick) => (Some(pick), None),
        Err(reason) => (None, Some(reason)),
    };
    sqlx::query(
        "UPDATE review_fix_items SET rule=$3,reason=$4,record_id=$5,record_title=$6,
             record_artist=$7,record_year=$8 WHERE fix_id=$1 AND entity_id=$2",
    )
    .bind(run)
    .bind(id)
    .bind(pick.as_ref().map(|p| p.rule))
    .bind(reason)
    .bind(pick.as_ref().map(|p| p.record))
    .bind(pick.as_ref().map(|p| &p.title))
    .bind(pick.as_ref().and_then(|p| p.artist.as_ref()))
    .bind(pick.as_ref().and_then(|p| p.year))
    .execute(pool)
    .await?;
    Ok(())
}

/// The candidates with a record, of the right kind, whose title and artist are
/// those of the item.
fn agreeing<'a>(wanted: &Wanted, hits: &'a [Hit]) -> Vec<(&'a Hit, Judged)> {
    hits.iter()
        .filter(|hit| hit.id.is_some() && review::kind_fits(&wanted.kind, &hit.kind))
        .map(|hit| (hit, review::judge(wanted, hit, &mut Vec::new()).0))
        .filter(|(_, judged)| judged.title && judged.artist == Some(true))
        .collect()
}

/// An album that could be ours, by the songs of its nearest edition.
#[derive(Clone, Copy)]
struct Album {
    /// Songs of ours that it has, by title and by length.
    held: usize,
    songs: usize,
    same_year: bool,
}

/// The one that is the best, and what speaks for it.
fn best_album(
    ours: usize,
    albums: &[Album],
) -> std::result::Result<(usize, &'static str), &'static str> {
    let rule = |album: &Album| {
        if ours > 0 && album.held == ours {
            Some((3, "songs"))
        } else if album.held * 2 > ours {
            // More than half can only be on one side.
            Some((2, "most_songs"))
        } else if ours > 1 && album.songs == ours {
            // Every single has one song, so its number says nothing.
            Some((1, "song_count"))
        } else {
            None
        }
    };
    let mut ranked: Vec<_> = albums
        .iter()
        .enumerate()
        .filter_map(|(at, album)| {
            let (rank, rule) = rule(album)?;
            Some(((rank, album.held, album.same_year), at, rule))
        })
        .collect();
    ranked.sort_by_key(|(worth, at, _)| (Reverse(*worth), *at));
    match ranked.as_slice() {
        [] => Err("songs_differ"),
        [(first, ..), (second, ..), ..] if first == second => Err("same_name"),
        [(_, at, rule), ..] => Ok((*at, rule)),
    }
}

/// The song whose length is nearest, when it can be the same cut.
fn best_song(ours: i64, songs: &[Option<i64>]) -> Option<usize> {
    songs
        .iter()
        .enumerate()
        .filter_map(|(at, theirs)| Some((at, (*theirs)?)))
        .filter(|(_, theirs)| same_cut(ours, *theirs))
        .min_by_key(|(at, theirs)| (theirs.abs_diff(ours), *at))
        .map(|(at, _)| at)
}

fn taken(rule: &'static str, hit: &Hit, judged: &Judged) -> Option<Pick> {
    let record = hit.id?;
    let (title, mut artists) = named(hit);
    if artists.is_empty() {
        artists = cache::record(record)
            .flatten()
            .map_or_else(Vec::new, |d| d.artists.clone());
    }
    Some(Pick {
        rule,
        record,
        title,
        artist: (!artists.is_empty()).then(|| artists.join(", ")),
        year: judged.year,
    })
}

fn pick(
    id: Uuid,
    wanted: &Wanted,
    songs: usize,
    found: &review::Found,
) -> std::result::Result<Pick, &'static str> {
    let Some(Ok(hits)) = found else {
        return Err("unread");
    };
    let agree = agreeing(wanted, hits);
    // A candidate that is not read yet could be the better one.
    let unread = hits
        .iter()
        .filter(|hit| review::kind_fits(&wanted.kind, &hit.kind))
        .any(|hit| review::judge(wanted, hit, &mut Vec::new()).0.open());
    if unread {
        return Err("unread");
    }
    let mut differs = None;
    if wanted.kind == "album" && !agree.is_empty() {
        let mut albums = Vec::new();
        for (hit, judged) in &agree {
            let record = hit.id.ok_or("unread")?;
            let nearest = cache::songs(id, record).ok_or("unread")?;
            albums.push(Album {
                held: nearest.as_ref().map_or(0, |n| n.held.len()),
                songs: nearest.as_ref().map_or(0, |n| n.edition.songs.len()),
                same_year: wanted.year.is_some() && wanted.year == judged.year,
            });
        }
        match best_album(songs, &albums) {
            Ok((at, rule)) => {
                let (hit, judged) = &agree[at];
                return taken(rule, hit, judged).ok_or("unread");
            }
            Err(reason) => differs = Some(reason),
        }
    }
    if let ("track", Some(ours), false) = (wanted.kind.as_str(), wanted.song_ms, agree.is_empty()) {
        let lengths: Vec<_> = agree
            .iter()
            .map(|(hit, _)| review::song_length(hit))
            .collect();
        if let Some(at) = best_song(ours, &lengths) {
            let (hit, judged) = &agree[at];
            return taken("length", hit, judged).ok_or("unread");
        }
        // A length that is known and differs is another recording.
        if lengths.iter().any(Option::is_some) {
            return Err("length_differs");
        }
    }
    // What the approval of clear ones accepts.
    match review::only(wanted, found) {
        Ok((hit, judged)) => taken("only", hit, &judged).ok_or("no_candidates"),
        Err("several_candidates") if differs.is_some() => Err(differs.unwrap_or_default()),
        Err("several_candidates") => Err(match wanted.kind.as_str() {
            "album" | "track" if agree.is_empty() => {
                let title = hits
                    .iter()
                    .any(|hit| review::judge(wanted, hit, &mut Vec::new()).0.title);
                if title {
                    "artist_differs"
                } else {
                    "title_differs"
                }
            }
            _ => "several_candidates",
        }),
        Err(reason) => Err(reason),
    }
}

#[derive(sqlx::FromRow)]
struct Todo {
    id: Uuid,
    receipt: Option<Uuid>,
    record: Uuid,
}

/// Take the next records that were written down. False when all are done.
async fn carry_out(pool: &PgPool, run: Uuid, account: Option<Uuid>) -> anyhow::Result<bool> {
    let due: Vec<Todo> = sqlx::query_as(
        "SELECT entity_id AS id,lookup_request_key AS receipt,record_id AS record
         FROM review_fix_items
         WHERE fix_id=$1 AND result IS NULL AND reason IS NULL AND rule IS NOT NULL AND chosen
         ORDER BY entity_id LIMIT $2",
    )
    .bind(run)
    .bind(ROUND)
    .fetch_all(pool)
    .await?;
    for item in &due {
        let done = match item.receipt {
            None => keep(pool, run, account, item).await,
            Some(receipt) => take(pool, run, account, item, receipt).await,
        };
        let result = match done {
            Ok(true) => "fixed",
            Ok(false) => "changed",
            Err(error) => {
                let error = api(error);
                tracing::warn!(target: "heya::http::admin::metadata::fix", %error, item = %item.id, "could not fix a match");
                "failed"
            }
        };
        sqlx::query("UPDATE review_fix_items SET result=$3 WHERE fix_id=$1 AND entity_id=$2")
            .bind(run)
            .bind(item.id)
            .bind(result)
            .execute(pool)
            .await?;
    }
    Ok(!due.is_empty())
}

/// The choice, made the way a person's is, unless the title changed meanwhile.
async fn take(
    pool: &PgPool,
    run: Uuid,
    account: Option<Uuid>,
    item: &Todo,
    receipt: Uuid,
) -> Result<bool> {
    // The way to choose a candidate can be a new one by now.
    let hits = review_candidates(pool, item.id)
        .await
        .map_err(ApiError::unavailable)?;
    let Some(choice) = hits
        .iter()
        .find(|hit| hit.id == Some(item.record))
        .and_then(|hit| hit.candidate.or(hit.id))
    else {
        return Ok(false);
    };
    let mut tx = pool.begin().await?;
    let open: Option<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM entity_metadata
         WHERE entity_id=$1 AND match_state='needs_review' AND lookup_request_key=$2
           AND dismissed_fingerprint IS NULL AND review_choice_key IS NULL FOR UPDATE",
    )
    .bind(item.id)
    .bind(receipt)
    .fetch_optional(&mut *tx)
    .await?;
    if open.is_none() {
        return Ok(false);
    }
    undo::remember(&mut tx, run, account, item.id, choice).await?;
    if !select_in(&mut tx, &item.id.to_string(), choice).await? {
        return Ok(false);
    }
    crate::db::audit(&mut tx, account, "metadata.selected", item.id).await?;
    tx.commit().await?;
    Ok(true)
}

/// An album keeps the record that it has, and asks no more.
async fn keep(pool: &PgPool, run: Uuid, account: Option<Uuid>, item: &Todo) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let open: Option<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM entity_metadata
         WHERE entity_id=$1 AND match_state='ready' AND provider_entity_key=$2
           AND dismissed_fingerprint IS NULL AND review_choice_key IS NULL FOR UPDATE",
    )
    .bind(item.id)
    .bind(item.record)
    .fetch_optional(&mut *tx)
    .await?;
    if open.is_none() || !undo::keep_edition(&mut tx, run, account, item.id).await? {
        return Ok(false);
    }
    crate::db::audit(&mut tx, account, "metadata.kept", item.id).await?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(held: usize, songs: usize, same_year: bool) -> Album {
        Album {
            held,
            songs,
            same_year,
        }
    }

    #[test]
    fn the_songs_decide_between_albums_and_the_year_only_between_equals() {
        // All songs beat a better year.
        let two = [album(4, 10, true), album(10, 12, false)];
        assert_eq!(best_album(10, &two), Ok((1, "songs")));
        let year = [album(10, 10, false), album(10, 10, true)];
        assert_eq!(best_album(10, &year), Ok((1, "songs")));
        let equal = [album(10, 10, true), album(10, 10, true)];
        assert_eq!(best_album(10, &equal), Err("same_name"));
        assert_eq!(
            best_album(10, &[album(6, 20, false)]),
            Ok((0, "most_songs"))
        );
        assert_eq!(
            best_album(10, &[album(5, 10, false)]),
            Ok((0, "song_count"))
        );
        assert_eq!(best_album(10, &[album(5, 11, true)]), Err("songs_differ"));
        // The one song of a single has another length.
        assert_eq!(best_album(1, &[album(0, 1, true)]), Err("songs_differ"));
        assert_eq!(best_album(0, &[album(0, 0, true)]), Err("songs_differ"));
    }

    #[test]
    fn the_nearest_length_decides_between_songs() {
        let songs = [None, Some(204_000), Some(200_500), Some(400_000)];
        assert_eq!(best_song(200_000, &songs), Some(2));
        assert_eq!(best_song(300_000, &songs), None);
        assert_eq!(best_song(200_000, &[None]), None);
    }
}
