//! The page "Clean up": what upkeep would free, when it last ran, and one
//! action for each part. What Heya cannot decide alone is a question here.
use riverqueue::{Client, database::begin_postgres};

use super::*;
use crate::{
    library::missing::{self, Answer, Answered, Question, Unanswered},
    scheduler::clean_up,
};

/// The days after which the row of a missing file goes.
const MOST_DAYS: i32 = 3650;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/clean-up",
            get_with(overview, |op| {
                admin(op, "adminCleanUp")
                    .summary("Show the parts of the clean-up and what each did last")
                    .response::<200, Json<CleanUp>>()
            })
            .post_with(start, |op| {
                let op = admin(op, "adminStartCleanUp")
                    .summary("Run one part of the clean-up, or all as at night")
                    .description(
                        "`all` removes the rows of files that are missing for longer than the \
                         setting, counts unused data and optimizes the database. `missing_files` \
                         alone also takes the younger ones, and `unused_data` alone deletes what \
                         was counted. No part touches a media file or the trash.",
                    );
                errors::<409>(
                    op,
                    &[
                        "clean_up_running",
                        "not_counted",
                        "scan_active",
                        "playback_active",
                    ],
                )
                .response::<202, Json<CleanUpQueued>>()
            })
            .patch_with(configure, |op| {
                admin(op, "adminConfigureCleanUp")
                    .summary("Set after how many days the row of a missing file goes")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/clean-up/questions",
            get_with(questions, |op| {
                admin(op, "adminCleanUpQuestions")
                    .summary("List what may be a disk that is away")
                    .description(
                        "Nothing of it is hidden or removed until somebody answers, or the files \
                         are there again.",
                    )
                    .response::<200, Json<Vec<Question>>>()
            }),
        )
        .api_route(
            "/v1/admin/clean-up/questions/{id}",
            post_with(answer, |op| {
                let op = errors::<404>(admin(op, "adminAnswerCleanUp"), &["not_found"])
                    .summary("Answer a question about files that were not found")
                    .description(
                        "`look_again` queues a scan. `gone` hides the titles after one more look \
                         at the storage. It needs the number of titles that was shown.",
                    );
                errors::<409>(
                    op,
                    &["list_changed", "scan_active", "library_folder_unavailable"],
                )
                .response::<200, Json<Answered>>()
            }),
        )
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CleanUpPartId")]
enum PartId {
    MissingFiles,
    UnusedData,
    OptimizeDatabase,
    Trash,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "CleanUpChoice")]
enum Choice {
    All,
    MissingFiles,
    UnusedData,
    OptimizeDatabase,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "CleanUpResult")]
struct Last {
    /// Null where the part does not count it.
    titles: Option<i64>,
    files: Option<i64>,
    bytes_freed: Option<i64>,
    failed: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "UnusedDataKind")]
struct Kind {
    #[schemars(extend("enum" = ["seek_previews","loudness_curves","converted_subtitles","scan_reports","beside_media"]))]
    kind: String,
    files: i64,
    bytes: i64,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "CleanUpPart")]
struct Part {
    id: PartId,
    /// Null while it is not known, and where the part has none.
    titles: Option<i64>,
    files: Option<i64>,
    bytes: Option<i64>,
    last_run_at: Option<crate::Timestamp>,
    last_result: Option<Last>,
    running: bool,
    /// The size of the database before and after its last run.
    size_before: Option<i64>,
    size_after: Option<i64>,
    /// Only of the unused data. What lies `beside_media` is not deleted and not
    /// part of the sum.
    kinds: Vec<Kind>,
}

#[derive(Serialize, JsonSchema)]
struct CleanUp {
    parts: Vec<Part>,
    /// When all of it last ran, at night or by an administrator.
    last_run_at: Option<crate::Timestamp>,
    /// What that run freed.
    bytes_freed: i64,
    running: bool,
    next_run_at: Option<crate::Timestamp>,
    /// Days until the row of a missing file goes. 0 is never.
    missing_days: i32,
}

#[derive(sqlx::FromRow)]
struct Run {
    task: String,
    running: bool,
    finished_at: Option<crate::Timestamp>,
    started_at: Option<crate::Timestamp>,
    failed: Option<bool>,
    titles: Option<i64>,
    files: Option<i64>,
    bytes_freed: Option<i64>,
    size_before: Option<i64>,
    size_after: Option<i64>,
}

async fn overview(_: Admin, State(pool): State<PgPool>) -> Result<Json<CleanUp>> {
    // The last finished run of each, and whether another one is on its way.
    let mut runs: Vec<Run> = sqlx::query_as(
        "SELECT n.task,EXISTS(SELECT FROM task_runs o WHERE o.record_type='task' AND o.task=n.task AND o.finished_at IS NULL
                AND (o.job_key IS NULL OR EXISTS(SELECT FROM river_job j WHERE j.id=o.job_key
                    AND j.state IN ('available','pending','scheduled','retryable','running')))) AS running,
             r.finished_at,r.started_at,r.outcome<>'completed' AS failed,r.titles,r.files,r.bytes_freed,
             r.size_before,r.size_after
         FROM unnest($1::text[]) n(task) LEFT JOIN LATERAL (
             SELECT * FROM task_runs t WHERE t.record_type='task' AND t.task=n.task AND t.outcome IN ('completed','failed')
             ORDER BY t.started_at DESC LIMIT 1) r ON true",
    )
    .bind([
        clean_up::ALL,
        clean_up::MISSING,
        clean_up::UNUSED,
        clean_up::DATABASE,
    ].as_slice())
    .fetch_all(&pool)
    .await?;
    let mut take = |task: &str| {
        let at = runs.iter().position(|run| run.task == task);
        runs.swap_remove(at.expect("one row for each name"))
    };
    let all = take(clean_up::ALL);
    let (missing_files, missing_titles) = missing::count(&pool).await?;
    let kinds: Vec<(String, i64, i64)> =
        sqlx::query_as("SELECT kind,files,bytes FROM unused_data ORDER BY bytes DESC,kind")
            .fetch_all(&pool)
            .await?;
    let own = || kinds.iter().filter(|kind| kind.0 != "beside_media");
    let unused = (!kinds.is_empty()).then(|| {
        (
            own().map(|kind| kind.1).sum::<i64>(),
            own().map(|kind| kind.2).sum::<i64>(),
        )
    });
    let trash: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT m.entity_id),count(DISTINCT t.id),
                coalesce((SELECT sum(size_bytes) FROM file_operations WHERE operation='trash' AND moved_at IS NOT NULL),0)::bigint
         FROM file_operations t LEFT JOIN entity_files m ON m.file_id=t.file_id
         WHERE t.operation='trash' AND t.moved_at IS NOT NULL",
    )
    .fetch_one(&pool)
    .await?;
    let part = |id, run: Option<Run>, counts: [Option<i64>; 3], kinds| {
        let [titles, files, bytes] = counts;
        let run = run.as_ref();
        Part {
            id,
            titles,
            files,
            bytes,
            last_run_at: run.and_then(|run| run.finished_at),
            last_result: run.and_then(|run| {
                Some(Last {
                    titles: run.titles,
                    files: run.files,
                    bytes_freed: run.bytes_freed,
                    failed: run.failed?,
                })
            }),
            running: run.is_some_and(|run| run.running),
            size_before: run.and_then(|run| run.size_before),
            size_after: run.and_then(|run| run.size_after),
            kinds,
        }
    };
    let runs_of_all = [
        take(clean_up::MISSING),
        take(clean_up::UNUSED),
        take(clean_up::DATABASE),
    ];
    let bytes_freed = runs_of_all
        .iter()
        .filter(|run| run.started_at >= all.started_at)
        .filter_map(|run| run.bytes_freed)
        .sum();
    let [of_missing, of_unused, of_database] = runs_of_all;
    let size = clean_up::database_size(&pool).await?;
    let kinds = kinds
        .into_iter()
        .map(|(kind, files, bytes)| Kind { kind, files, bytes })
        .collect();
    let parts = vec![
        part(
            PartId::MissingFiles,
            Some(of_missing),
            [Some(missing_titles), Some(missing_files), None],
            Vec::new(),
        ),
        part(
            PartId::UnusedData,
            Some(of_unused),
            [None, unused.map(|sum| sum.0), unused.map(|sum| sum.1)],
            kinds,
        ),
        part(
            PartId::OptimizeDatabase,
            Some(of_database),
            [None, None, Some(size)],
            Vec::new(),
        ),
        part(
            PartId::Trash,
            None,
            [Some(trash.0), Some(trash.1), Some(trash.2)],
            Vec::new(),
        ),
    ];
    let missing_days = clean_up::days(&pool).await.map_err(ApiError::unavailable)?;
    let next_run_at = crate::scheduler::schedules(&pool)
        .await?
        .into_iter()
        .find(|schedule| schedule.name == clean_up::ALL)
        .and_then(|schedule| schedule.next_run);
    Ok(Json(CleanUp {
        parts,
        last_run_at: all.finished_at,
        bytes_freed,
        running: all.running,
        next_run_at,
        missing_days,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StartCleanUp {
    part: Choice,
}

#[derive(Serialize, JsonSchema)]
struct CleanUpQueued {
    job_id: i64,
}

async fn start(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(StartCleanUp { part }): Json<StartCleanUp>,
) -> Result<(StatusCode, Json<CleanUpQueued>)> {
    let name = match part {
        Choice::All => clean_up::ALL,
        Choice::MissingFiles => clean_up::MISSING,
        Choice::UnusedData => clean_up::UNUSED,
        Choice::OptimizeDatabase => clean_up::DATABASE,
    };
    match part {
        // All waits for a quiet time by itself.
        Choice::OptimizeDatabase => {
            if let Some(code) = clean_up::busy(&pool).await? {
                return Err(conflict(code));
            }
        }
        Choice::UnusedData => {
            let counted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM unused_data)")
                .fetch_one(&pool)
                .await?;
            if !counted {
                return Err(conflict("not_counted"));
            }
        }
        Choice::All | Choice::MissingFiles => {}
    }
    let jobs = Client::builder(pool.clone())
        .build()
        .map_err(ApiError::unavailable)?;
    let mut tx = begin_postgres(&pool).await.map_err(ApiError::unavailable)?;
    let job_id = clean_up::request(&mut tx, &jobs, name)
        .await
        .map_err(ApiError::unavailable)?
        .ok_or_else(|| conflict("clean_up_running"))?;
    audit(&mut tx, &actor, "clean_up.requested", name).await?;
    tx.commit().await.map_err(ApiError::unavailable)?;
    Ok((StatusCode::ACCEPTED, Json(CleanUpQueued { job_id })))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CleanUpSettings {
    /// 0 keeps the rows for ever.
    #[schemars(range(min = 0, max = 3650))]
    missing_days: i32,
}

async fn configure(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(CleanUpSettings { missing_days }): Json<CleanUpSettings>,
) -> Result<StatusCode> {
    if !(0..=MOST_DAYS).contains(&missing_days) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE config SET value=$2,updated_at=now() WHERE account_id IS NULL AND key=$1")
        .bind(clean_up::DAYS)
        .bind(missing_days.to_string())
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "clean_up.configured", missing_days).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn questions(_: Admin, State(pool): State<PgPool>) -> Result<Json<Vec<Question>>> {
    let found = missing::questions(&pool).await;
    found.map(Json).map_err(ApiError::unavailable)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CleanUpAnswer {
    answer: Answer,
    /// The number of titles that the question named.
    titles: i64,
}

#[derive(Deserialize, JsonSchema)]
struct QuestionId {
    id: String,
}

async fn answer(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(QuestionId { id }): Path<QuestionId>,
    Json(CleanUpAnswer { answer, titles }): Json<CleanUpAnswer>,
) -> Result<Json<Answered>> {
    let by = crate::db::By::Account(actor.0.user);
    missing::answer(&pool, by, &id, answer, titles)
        .await
        .map_err(ApiError::unavailable)?
        .map(Json)
        .map_err(|refused| match refused {
            Unanswered::Unknown => ApiError::new(StatusCode::NOT_FOUND, "not_found"),
            Unanswered::Changed => conflict("list_changed"),
            Unanswered::Busy => conflict("scan_active"),
            Unanswered::Unreadable => conflict("library_folder_unavailable"),
        })
}
