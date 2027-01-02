//! Which of the cast is on screen, for the title that somebody plays. The
//! pictures of the seek bar give a rough list first. Then the key frames are
//! read once, from the position of the player on, and the times are kept for as
//! long as the file stays the same. While an episode plays, the next one is
//! looked at ahead.
use std::{collections::HashMap, time::Duration};

use aide::axum::{
    ApiRouter,
    routing::{get_with, put_with},
};
use anyhow::{Context, ensure};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{
    ApiError, Identity, Problem, Profile, Session, hidden, plan, prepared, protected, render,
    tracks,
};
use crate::{
    faces::{self, Models, Person, Said, Seen},
    http::client::{self, PictureFormat},
    library::{
        inventory::{Source, facts},
        probe,
        trickplay::Sheets,
        volume::{MediaInput, Purpose},
    },
};

/// The file is read in parts of this length, the one being watched first.
const PART_MS: i64 = 300_000;
/// The least time between two pictures. Key frames are often further apart.
const APART: u32 = 2;
/// The longest that one picture stands for the time after it.
const HOLDS_MS: i64 = 10_000;
/// Somebody who is gone for less is still in the scene.
const SCENE_MS: i64 = 30_000;
const WIDTH: u32 = 960;
const CAST: i64 = 80;

/// The items of file $1 with the season and the show above them.
macro_rules! titles {
    () => {
        "WITH own AS (
             SELECT e.id,e.parent_id FROM entity_files x JOIN entities e ON e.id=x.entity_id
             WHERE x.file_id=$1 AND e.kind IN ('movie','episode','music_video')
         ), titles AS (
             SELECT id,0 AS far FROM own
             UNION SELECT parent_id,1 FROM own WHERE parent_id IS NOT NULL
             UNION SELECT s.parent_id,2 FROM own JOIN entities s ON s.id=own.parent_id
                 WHERE s.parent_id IS NOT NULL
         ) "
    };
}

/// Whether the library of file `f` wants it.
macro_rules! switched_on {
    () => {
        " NOT EXISTS (SELECT FROM libraries_config c WHERE c.library_id=f.library_id
             AND c.library_path_id IS NULL AND c.key='on_screen' AND c.value='false') "
    };
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/items/{id}/on-screen",
            get_with(read, |op| {
                protected(op)
                    .id("onScreen")
                    .tag("Playback")
                    .summary("Say when the cast of a film or an episode is on screen")
                    .description(
                        "One answer for the whole file. Faces are compared with the photos of the \
                     title's own cast. Somebody who is not sure enough is left out.",
                    )
                    .response::<200, Json<OnScreen>>()
                    .response::<422, Json<Problem>>()
            }),
        )
        .api_route(
            "/v1/items/{id}/on-screen/name",
            put_with(correct, |op| {
                protected(op)
                    .id("nameOnScreen")
                    .tag("Playback")
                    .summary("Say who somebody on screen really is")
                    .description(
                        "Needs the right to edit. It goes for that face in the whole film or show, \
                     and stays when a file is replaced. The answer `409` with `not_ready` says \
                     that the file is still being looked at.",
                    )
                    .response::<204, ()>()
                    .response::<403, Json<Problem>>()
                    .response::<409, Json<Problem>>()
                    .response::<422, Json<Problem>>()
            }),
        )
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "OnScreenFile")]
struct Version {
    /// The file that plays. Without it: the saved version, else the first part
    /// in its highest resolution.
    file_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "OnScreenState")]
pub enum Progress {
    /// The whole file was looked at. `people` can still be empty.
    Ready,
    /// Somebody started the title and it is being looked at. `people` holds
    /// what was found so far.
    Working,
    /// Not looked at: nobody started it yet, its library does not want it, it
    /// is drawn, or it cannot be read.
    None,
}

#[derive(Serialize, JsonSchema)]
struct OnScreen {
    file_id: Uuid,
    state: Progress,
    /// In the order of the cast.
    people: Vec<Shown>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "OnScreenPerson")]
struct Shown {
    person_id: Uuid,
    name: String,
    character: Option<String>,
    photo: Option<String>,
    /// When the person is in the picture, as `[from, to, x]`. Times are in
    /// milliseconds and can be off by some seconds. `x` is the middle of the
    /// face from 0 at the left edge to 1000.
    seen: Vec<[i64; 3]>,
    /// The same as `[from, to]`, joined where the person is gone for up to 30
    /// seconds.
    scenes: Vec<[i64; 2]>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "OnScreenName")]
struct Correction {
    file_id: Uuid,
    /// The person that the list names, and a time at which it does.
    person_id: Uuid,
    at_ms: i64,
    /// Who it is: somebody of the cast. Null for nobody of the cast.
    is: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct Row {
    person_id: Uuid,
    name: String,
    character: Option<String>,
    photo: Option<String>,
    from_ms: i32,
    to_ms: i32,
    x: i16,
}

async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(version): Query<Version>,
) -> super::Result<Json<OnScreen>> {
    let file_id = tracks::item::file(&pool, session.user, id, version.file_id).await?;
    let state = progress(&pool, file_id).await?;
    let rows: Vec<Row> = if state == Progress::None {
        Vec::new()
    } else {
        sqlx::query_as(concat!(
            titles!(),
            ", roles AS (
                 SELECT DISTINCT ON (c.person_id) c.person_id,c.character,t.far,c.ordinal
                 FROM titles t JOIN item_credits c ON c.credit_type='person' AND c.entity_id=t.id AND c.role='cast'
                 ORDER BY c.person_id,t.far,c.ordinal
             )
             SELECT s.person_id,p.name,r.character,p.photo,s.from_ms,s.to_ms,s.x
             FROM on_screen_files o JOIN library_files f ON f.id=o.file_id AND f.content_stamp=o.stamp
             JOIN face_intervals s ON s.interval_type='display' AND s.file_id=o.file_id
             JOIN roles r ON r.person_id=s.person_id JOIN people p ON p.id=s.person_id
             WHERE o.file_id=$1 ORDER BY r.far,r.ordinal,s.person_id,s.from_ms"
        ))
        .bind(file_id)
        .fetch_all(&pool)
        .await?
    };
    Ok(Json(OnScreen {
        file_id,
        state,
        people: people(rows),
    }))
}

pub async fn progress(pool: &PgPool, file_id: Uuid) -> sqlx::Result<Progress> {
    // What was found stays when the library is switched off, for when it is
    // switched on again.
    let (on, ready, working): (bool, bool, bool) = sqlx::query_as(concat!(
        "SELECT",
        switched_on!(),
        ",EXISTS (SELECT FROM on_screen_files o WHERE o.file_id=f.id
                    AND o.stamp=f.content_stamp AND o.state='ready'),
                EXISTS (SELECT FROM river_job j WHERE j.kind='on_screen'
                    AND j.state IN ('available','scheduled','running','retryable','pending')
                    AND j.args @> jsonb_build_object('item_id',f.id,'stamp',f.content_stamp))
         FROM library_files f WHERE f.id=$1"
    ))
    .bind(file_id)
    .fetch_one(pool)
    .await?;
    Ok(match (ready, working) {
        _ if !on => Progress::None,
        (true, _) => Progress::Ready,
        (_, true) => Progress::Working,
        _ => Progress::None,
    })
}

async fn correct(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Correction>,
) -> super::Result<StatusCode> {
    if !session.rights.permissions.may_edit_metadata {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "edit_not_allowed"));
    }
    if !crate::rights::may_edit(&pool, &session.rights, id).await? {
        return Err(hidden());
    }
    let file = tracks::item::file(&pool, session.user, id, Some(input.file_id)).await?;
    if let Some(person) = input.is {
        let cast: bool = sqlx::query_scalar(concat!(
            titles!(),
            "SELECT EXISTS (SELECT FROM titles t JOIN item_credits c ON c.credit_type='person' AND c.entity_id=t.id
                 WHERE c.role='cast' AND c.person_id=$2)"
        ))
        .bind(file)
        .bind(person)
        .fetch_one(&pool)
        .await?;
        if !cast {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "not_in_the_cast",
            ));
        }
    }
    let face: Option<Vec<f32>> = sqlx::query_scalar(
        "SELECT g.face FROM on_screen_files o JOIN face_intervals s ON s.interval_type='display' AND s.file_id=o.file_id
         JOIN on_screen_groups g ON g.file_id=s.file_id AND g.face_group=s.face_group
         WHERE o.file_id=$1 AND o.state='ready' AND s.person_id=$2 AND s.from_ms<=$3 AND s.to_ms>$3",
    )
    .bind(file)
    .bind(input.person_id)
    .bind(input.at_ms.clamp(0, i64::from(i32::MAX)) as i32)
    .fetch_optional(&pool)
    .await?;
    let Some(face) = face.as_deref().and_then(faces::stored) else {
        return Err(ApiError::new(StatusCode::CONFLICT, "not_ready"));
    };
    let mut tx = pool.begin().await?;
    say(&mut tx, file, face, input.is).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Keep who a face is for the film or the show, and name the groups like it in
/// all files that were looked at.
async fn say(
    conn: &mut PgConnection,
    file: Uuid,
    face: faces::Face,
    person: Option<Uuid>,
) -> sqlx::Result<()> {
    let word = [Said { face, person }];
    // A second word about the same face takes the place of the first.
    let before: Vec<(Uuid, Vec<f32>)> = sqlx::query_as(concat!(
        titles!(),
        "SELECT n.id,n.face FROM titles t JOIN face_examples n ON n.example_type='manual' AND n.entity_id=t.id
         WHERE n.model=$2"
    ))
    .bind(file)
    .bind(faces::VERSION)
    .fetch_all(&mut *conn)
    .await?;
    let like = |stored: &[f32]| {
        faces::stored(stored).is_some_and(|stored| faces::said(&stored, &word).is_some())
    };
    let old: Vec<Uuid> = before
        .iter()
        .filter(|(_, face)| like(face))
        .map(|(id, _)| *id)
        .collect();
    sqlx::query("DELETE FROM face_examples WHERE example_type='manual' AND id=ANY($1)")
        .bind(old)
        .execute(&mut *conn)
        .await?;
    sqlx::query(concat!(
        titles!(),
        "INSERT INTO face_examples(example_type,named_at,entity_id,person_id,model,face)
         SELECT 'manual',now(),e.id,$2,$3,$4 FROM titles t JOIN entities e ON e.id=t.id
         WHERE e.kind IN ('movie','series','music_video') ORDER BY t.far DESC LIMIT 1"
    ))
    .bind(file)
    .bind(person)
    .bind(faces::VERSION)
    .bind(face.as_slice())
    .execute(&mut *conn)
    .await?;
    // What the wrong name taught must not teach on.
    let taught: Vec<(Uuid, Vec<f32>)> = sqlx::query_as(concat!(
        titles!(),
        "SELECT k.id,k.face FROM titles t JOIN face_examples k ON k.example_type='automatic' AND k.series_id=t.id
         WHERE k.person_id IS DISTINCT FROM $2"
    ))
    .bind(file)
    .bind(person)
    .fetch_all(&mut *conn)
    .await?;
    let wrong: Vec<Uuid> = taught
        .iter()
        .filter(|(_, face)| like(face))
        .map(|(id, _)| *id)
        .collect();
    sqlx::query("DELETE FROM face_examples WHERE example_type='automatic' AND id=ANY($1)")
        .bind(wrong)
        .execute(&mut *conn)
        .await?;

    let groups: Vec<(Uuid, i32, Vec<f32>)> = sqlx::query_as(concat!(
        titles!(),
        ", files AS (
             SELECT x.file_id FROM titles t JOIN entity_files x ON x.entity_id=t.id
             UNION SELECT x.file_id FROM titles t JOIN entities s ON s.parent_id=t.id AND s.kind='season'
                 JOIN entities e ON e.parent_id=s.id JOIN entity_files x ON x.entity_id=e.id
         ) SELECT g.file_id,g.face_group,g.face FROM files JOIN on_screen_groups g USING (file_id)"
    ))
    .bind(file)
    .fetch_all(&mut *conn)
    .await?;
    let (files, numbers): (Vec<Uuid>, Vec<i32>) = groups
        .iter()
        .filter(|(_, _, face)| like(face))
        .map(|(file, number, _)| (*file, *number))
        .unzip();
    sqlx::query(
        "WITH g AS (SELECT * FROM unnest($1::uuid[],$2::integer[]) g(file_id,face_group))
         UPDATE on_screen_groups o SET person_id=$3 FROM g
         WHERE o.file_id=g.file_id AND o.face_group=g.face_group",
    )
    .bind(&files)
    .bind(&numbers)
    .bind(person)
    .execute(&mut *conn)
    .await?;
    // The word goes before a name that Heya gave somebody else at that moment.
    sqlx::query(
        "DELETE FROM face_intervals s USING unnest($1::uuid[],$2::integer[]) g(file_id,face_group)
         WHERE s.interval_type='display' AND s.file_id=g.file_id AND (s.face_group=g.face_group
             OR s.person_id=$3 AND EXISTS (SELECT FROM face_intervals f
                 WHERE f.interval_type='observation' AND f.file_id=g.file_id AND f.observed_group=g.face_group AND f.from_ms=s.from_ms))",
    )
    .bind(&files)
    .bind(&numbers)
    .bind(person)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO face_intervals(interval_type,file_id,person_id,from_ms,to_ms,x,face_group)
         SELECT 'display',f.file_id,$3,f.from_ms,f.to_ms,f.x,f.observed_group
         FROM unnest($1::uuid[],$2::integer[]) g(file_id,face_group)
         JOIN face_intervals f ON f.interval_type='observation' AND f.file_id=g.file_id AND f.observed_group=g.face_group
         WHERE $3::uuid IS NOT NULL ON CONFLICT DO NOTHING",
    )
    .bind(&files)
    .bind(&numbers)
    .bind(person)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn people(rows: Vec<Row>) -> Vec<Shown> {
    let mut people: Vec<Shown> = Vec::new();
    for row in rows {
        if people
            .last()
            .is_none_or(|last| last.person_id != row.person_id)
        {
            people.push(Shown {
                person_id: row.person_id,
                name: row.name,
                character: row.character,
                photo: row
                    .photo
                    .and_then(|source| client::person_portrait(row.person_id, &source)),
                seen: Vec::new(),
                scenes: Vec::new(),
            });
        }
        let Some(person) = people.last_mut() else {
            continue;
        };
        let (from, to) = (i64::from(row.from_ms), i64::from(row.to_ms));
        person.seen.push([from, to, i64::from(row.x)]);
        match person.scenes.last_mut() {
            Some(scene) if from - scene[1] <= SCENE_MS => scene[1] = scene[1].max(to),
            _ => person.scenes.push([from, to]),
        }
    }
    people
}

/// Whether the file that somebody started has yet to be looked at. Drawn
/// titles are left out: the models know real faces only. A look that failed is
/// tried again after some days, when the cast can have other photos. Times
/// without groups are from before there were any, so nobody could correct them.
pub(crate) async fn wanted(pool: &PgPool, file: Uuid, stamp: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(concat!(
        titles!(),
        "SELECT EXISTS (
             SELECT FROM library_files f JOIN libraries l ON l.id=f.library_id
             WHERE f.id=$1 AND f.content_stamp=$2 AND f.status='ok' AND f.class='primary'
               AND f.duration_ms>0 AND l.removed_at IS NULL AND l.kind IN ('movies','tv')
               AND",
        switched_on!(),
        "AND NOT EXISTS (SELECT FROM on_screen_files o WHERE o.file_id=f.id AND o.stamp=$2
                   AND (o.state='ready' AND NOT EXISTS (SELECT FROM face_intervals s
                            WHERE s.interval_type='display' AND s.file_id=o.file_id AND s.face_group IS NULL)
                        OR o.state='failed' AND o.at>now()-interval '3 days')))
         AND EXISTS (SELECT FROM titles)
         AND NOT EXISTS (SELECT FROM titles t JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=t.id
             WHERE d.key='genre' AND lower(d.value) IN ('animation','anime'))"
    ))
    .bind(file)
    .bind(stamp)
    .fetch_one(pool)
    .await
}

/// The file of the episode after this one, for while somebody watches this one.
/// Specials stand by themselves. Of several files, the one most like this.
pub(crate) async fn following(
    pool: &PgPool,
    file: Uuid,
) -> sqlx::Result<Option<(Uuid, Uuid, String)>> {
    sqlx::query_as(
        "WITH here AS (
             SELECT s.parent_id AS show,n.season_number AS season,t.episode_number AS number,
                 f.size_bytes
             FROM entity_files x JOIN library_files f ON f.id=x.file_id
             JOIN entities e ON e.id=x.entity_id JOIN entity_specs t ON t.kind='episode' AND t.id=e.id
             JOIN entities s ON s.id=e.parent_id JOIN entity_specs n ON n.kind='season' AND n.id=s.id
             WHERE x.file_id=$1 AND n.season_number>0 AND EXISTS (SELECT FROM playbacks p
                 WHERE p.file_id=$1 AND p.expires_at>now())
             ORDER BY season DESC,number DESC LIMIT 1
         ) SELECT f.library_id,f.id,f.content_stamp
         FROM here h JOIN entities s ON s.parent_id=h.show AND s.kind='season'
         JOIN entity_specs n ON n.kind='season' AND n.id=s.id
         JOIN entities e ON e.parent_id=s.id AND e.kind='episode' AND e.available
         JOIN entity_specs t ON t.kind='episode' AND t.id=e.id JOIN entity_files x ON x.entity_id=e.id
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
         WHERE (n.season_number,t.episode_number)>(h.season,h.number) AND f.id<>$1
         ORDER BY n.season_number,t.episode_number,abs(f.size_bytes-h.size_bytes),f.id LIMIT 1",
    )
    .bind(file)
    .fetch_optional(pool)
    .await
}

/// One picture and the faces in it.
struct Moment {
    at_ms: i64,
    seen: Vec<Seen>,
}

/// Somebody in the picture, from one time to another.
#[derive(Debug, PartialEq)]
struct Span {
    person: Option<Uuid>,
    from_ms: i64,
    to_ms: i64,
    x: i16,
    group: usize,
}

/// Look at the file and keep who is on screen when. A cast without photos is
/// seen at once, so nothing is kept of that.
pub(crate) async fn look(pool: &PgPool, file: Uuid, stamp: &str) -> anyhow::Result<()> {
    if !wanted(pool, file, stamp).await? {
        return Ok(());
    }
    let result = run(pool, file, stamp).await;
    let Err(error) = result else {
        return Ok(());
    };
    // The next start of a file with broken data would not go better.
    let broken = error.is::<prepared::Unfit>();
    sqlx::query(
        "WITH broken AS (
             UPDATE on_screen_files SET state='failed',at=now()
             WHERE $2 AND file_id=$1 AND state='working'
         ) DELETE FROM on_screen_files WHERE NOT $2 AND file_id=$1 AND state='working'",
    )
    .bind(file)
    .bind(broken)
    .execute(pool)
    .await?;
    if broken {
        tracing::info!(file_id=%file, "cannot see who is on screen: the file cannot be read");
        return Ok(());
    }
    Err(error)
}

async fn run(pool: &PgPool, id: Uuid, stamp: &str) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let cast: Vec<(Uuid, String)> = sqlx::query_as(concat!(
        titles!(),
        "SELECT p.id,p.photo FROM titles t JOIN item_credits c ON c.credit_type='person' AND c.entity_id=t.id AND c.role='cast'
         JOIN people p ON p.id=c.person_id WHERE p.photo IS NOT NULL
         GROUP BY p.id ORDER BY min(t.far),min(c.ordinal),p.id LIMIT $2"
    ))
    .bind(id)
    .bind(CAST)
    .fetch_all(pool)
    .await?;
    if cast.is_empty() {
        return Ok(());
    }
    let (source, probe) = {
        let mut conn = pool.acquire().await?;
        let Some(source) = Source::load(&mut conn, id)
            .await?
            .filter(|source| source.stamp == stamp)
        else {
            return Ok(());
        };
        let probe = facts::load(&mut conn, &[id])
            .await?
            .remove(&id)
            .context("no probe")?
            .probe;
        (source, probe)
    };
    let models = faces::prepare().await?;
    let mut models = crate::background::compute(move || Models::load(&models)).await??;
    let series: Option<Uuid> = sqlx::query_scalar(concat!(
        titles!(),
        "SELECT t.id FROM titles t JOIN entities e ON e.id=t.id AND e.kind='series'
         ORDER BY t.id LIMIT 1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let (mut people, loaded);
    (models, people, loaded) = photos(models, cast).await?;
    if people.is_empty() {
        // Photos without a face stay so for a while. When none could be
        // loaded, their source may be back at the next start.
        if loaded {
            begin(pool, id, stamp, "failed").await?;
        }
        return Ok(());
    }
    if let Some(series) = series {
        recall(pool, series, &mut people).await?;
    }
    let words = words(pool, id).await?;

    let file = source.checked(pool, Purpose::Scan).await?;
    let extension = file
        .target()
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or("")
        .to_owned();
    crate::accelerator::find_reshaper().await;
    let plan = plan::decide(
        &probe,
        &Profile::default(),
        &extension,
        &crate::rights::Limits::NONE,
    )
    .map_err(|code| anyhow::anyhow!(code).context(prepared::Unfit))?;
    let stream = plan.video.context("no video").context(prepared::Unfit)?;
    let input = file.input().await?;
    begin(pool, id, stamp, "working").await?;
    let video = prepared::Video::new(id, stamp, stream, plan.duration_ms);
    let sheets = match Sheets::find(pool, id).await {
        Ok(Some(sheets)) => Some(sheets),
        // Without them the list only comes later.
        _ => video.sheets().await,
    };
    if let Some(sheets) = sheets {
        let found;
        (models, found) = roughly(pool, models, &sheets).await?;
        let (spans, _) = spans(&found, &people, &words);
        keep(pool, id, stamp, &spans, Part::Rough).await?;
        tracing::info!(
            file_id=%id,
            pictures = found.len(),
            ms = started.elapsed().as_millis() as u64,
            "a rough list of who is on screen"
        );
    }

    let parts = (plan.duration_ms as u64).div_ceil(PART_MS as u64).max(1) as usize;
    let mut done = vec![false; parts];
    let mut moments: Vec<Moment> = Vec::new();
    let (mut reading, mut looking) = (Duration::ZERO, Duration::ZERO);
    while let Some(part) = next(&done, position(pool, id).await?) {
        let from_ms = part as i64 * PART_MS;
        let begun = std::time::Instant::now();
        let folder = match frames(&input, stream, &plan.workload, from_ms).await {
            Ok(folder) => folder,
            Err(error) => {
                // What a tool says of a file that it could not read counts for
                // nothing.
                input.reached()?;
                return Err(if input.unbroken() && prepared::data_fault(&error) {
                    error.context(prepared::Unfit)
                } else {
                    error
                });
            }
        };
        reading += begun.elapsed();
        let begun = std::time::Instant::now();
        let mut found;
        (models, found) = crate::background::compute(move || {
            let found = faces_in(&mut models, folder.path(), from_ms);
            found.map(|found| (models, found))
        })
        .await??;
        looking += begun.elapsed();
        let (spans, _) = spans(&found, &people, &words);
        keep(pool, id, stamp, &spans, Part::From(from_ms)).await?;
        moments.append(&mut found);
        done[part] = true;
    }
    faces::keep(models);
    let current = source.checked(pool, Purpose::Scan).await?;
    ensure!(current.target() == file.target(), "source changed");

    // The surest faces of this title help to name the others in it, and those
    // of a show help its other episodes.
    moments.sort_by_key(|moment| moment.at_ms);
    let lessons: Vec<(usize, faces::Face)> = moments
        .iter()
        .flat_map(|moment| faces::lessons(&moment.seen, &people))
        .collect();
    if let Some(series) = series {
        teach(pool, series, &people, &lessons).await?;
    }
    let mut own: Vec<Vec<faces::Face>> = vec![Vec::new(); people.len()];
    for (person, face) in lessons {
        faces::learn(&mut own[person], face);
    }
    for (person, own) in people.iter_mut().zip(own) {
        person.known.extend(own);
    }
    let (moments, spans, groups) = crate::background::compute(move || {
        let (spans, groups) = spans(&moments, &people, &words);
        (moments, spans, groups)
    })
    .await?;
    keep(pool, id, stamp, &spans, Part::All(&groups)).await?;
    tracing::info!(
        file_id=%id,
        pictures = moments.len(),
        faces = moments.iter().map(|moment| moment.seen.len()).sum::<usize>(),
        named = spans.iter().filter(|span| span.person.is_some()).count(),
        groups = groups.len(),
        reading_ms = reading.as_millis() as u64,
        looking_ms = looking.as_millis() as u64,
        seconds = started.elapsed().as_secs(),
        "looked who is on screen"
    );
    Ok(())
}

/// The faces in the pictures of the seek bar.
async fn roughly(
    pool: &PgPool,
    mut models: Models,
    sheets: &Sheets,
) -> anyhow::Result<(Models, Vec<Moment>)> {
    let mut moments = Vec::new();
    for number in 0..sheets.count() {
        let pictures = match sheets.sheet(pool, number).await {
            Ok(pictures) => pictures,
            Err(error) => {
                tracing::debug!("cannot read a sheet of seek-bar pictures: {error:#}");
                break;
            }
        };
        let mut found;
        (models, found) = crate::background::compute(move || {
            let found = pictures
                .into_iter()
                .map(|(at_ms, picture)| {
                    let seen = models.read_from(&picture, faces::SMALLEST_ROUGH)?;
                    Ok(Moment { at_ms, seen })
                })
                .collect::<anyhow::Result<Vec<_>>>();
            found.map(|found| (models, found))
        })
        .await??;
        moments.append(&mut found);
    }
    Ok((models, moments))
}

/// What people said about faces of this film or show.
async fn words(pool: &PgPool, file: Uuid) -> sqlx::Result<Vec<Said>> {
    let rows: Vec<(Option<Uuid>, Vec<f32>)> = sqlx::query_as(concat!(
        titles!(),
        "SELECT n.person_id,n.face FROM titles t JOIN face_examples n ON n.example_type='manual' AND n.entity_id=t.id
         WHERE n.model=$2 ORDER BY n.id"
    ))
    .bind(file)
    .bind(faces::VERSION)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(person, face)| {
            Some(Said {
                face: faces::stored(&face)?,
                person,
            })
        })
        .collect())
}

/// The photos of the cast as faces. Somebody whose photo cannot be read or
/// shows no face is left out. Also says whether any photo could be read.
async fn photos(
    mut models: Models,
    cast: Vec<(Uuid, String)>,
) -> anyhow::Result<(Models, Vec<Person>, bool)> {
    let mut people = Vec::new();
    let mut loaded = false;
    for (id, source) in cast {
        let Some(photo) =
            client::portrait_picture(id, &source, Some(480), PictureFormat::Older).await
        else {
            continue;
        };
        loaded = true;
        let face;
        (models, face) = crate::background::compute(move || {
            let face = image::load_from_memory(&photo.data)
                .ok()
                .and_then(|photo| models.portrait(&photo.into_rgb8()).ok().flatten());
            (models, face)
        })
        .await?;
        if face.is_some() {
            people.push(Person {
                id,
                photo: face,
                known: Vec::new(),
            });
        }
    }
    Ok((models, people, loaded))
}

/// Where somebody watches the file now.
async fn position(pool: &PgPool, file: Uuid) -> sqlx::Result<i64> {
    let position: Option<i64> = sqlx::query_scalar(
        "SELECT p.position+coalesce(s.part_start_ms,0) FROM playbacks s
         JOIN account_items p ON p.position_unit IS NOT NULL AND p.account_id=s.account_id AND p.entity_id=s.entity_id
         WHERE s.file_id=$1 AND s.expires_at>now() AND p.position_unit='ms'
         ORDER BY s.last_observed_at DESC NULLS LAST,s.created_at DESC LIMIT 1",
    )
    .bind(file)
    .fetch_optional(pool)
    .await?;
    Ok(position.unwrap_or(0))
}

/// The part to read next: the one being watched, then those after it, then
/// those before.
fn next(done: &[bool], position: i64) -> Option<usize> {
    let here = ((position.max(0) / PART_MS) as usize).min(done.len().saturating_sub(1));
    (here..done.len()).chain(0..here).find(|part| !done[*part])
}

/// The key frames of one part, each named after its time in the part.
async fn frames(
    input: &MediaInput,
    stream: u32,
    workload: &str,
    from_ms: i64,
) -> anyhow::Result<tempfile::TempDir> {
    let (program, reshape) = render::stills(workload);
    let made = spawn_blocking(prepared::workplace).await??;
    let mut cmd = crate::background::tool(program);
    cmd.args(["-nostdin", "-v", "error", "-threads", "2"])
        .args(["-filter_threads", "1"])
        .args(["-protocol_whitelist", input.protocols()])
        .args(["-format_whitelist", probe::FORMATS])
        .args(["-skip_frame", "nokey"])
        .args(["-ss", &format!("{:.3}", from_ms as f64 / 1000.)])
        .args(["-t", &(PART_MS / 1000).to_string()])
        .arg("-i")
        .arg(input)
        .args(["-map", &format!("0:{stream}"), "-map_metadata", "-1"])
        .args(["-an", "-sn", "-vf"])
        .arg(format!(
            "select='isnan(prev_selected_t)+gte(t-prev_selected_t,{APART})',\
             scale='trunc(min({WIDTH},iw)/2)*2':-2{reshape}"
        ))
        .args(["-fps_mode", "passthrough", "-enc_time_base", "1/1000"])
        .args(["-c:v", "mjpeg", "-q:v", "3", "-pix_fmt", "yuvj420p"])
        .args(["-threads", "1", "-f", "image2", "-frame_pts", "1", "%d.jpg"])
        .current_dir(made.path());
    probe::output_or_reason(cmd, 1 << 10, Duration::from_secs(600))
        .await
        .context("no pictures")?;
    Ok(made)
}

fn faces_in(
    models: &mut Models,
    folder: &std::path::Path,
    from_ms: i64,
) -> anyhow::Result<Vec<Moment>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        let Some(at) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<i64>().ok())
        else {
            continue;
        };
        // One damaged picture does not spoil the others.
        let Ok(picture) = image::open(&path) else {
            continue;
        };
        found.push(Moment {
            at_ms: from_ms + at.max(0),
            seen: models.read(&picture.into_rgb8())?,
        });
    }
    found.sort_by_key(|moment| moment.at_ms);
    Ok(found)
}

/// Each picture stands for the time until the next one. Also gives the middle
/// and the name of each group of faces.
fn spans(moments: &[Moment], people: &[Person], words: &[Said]) -> (Vec<Span>, Vec<Group>) {
    let pictures: Vec<&[Seen]> = moments.iter().map(|m| m.seen.as_slice()).collect();
    let named = faces::name(&pictures, people, words);
    let mut spans = Vec::new();
    for (at, (moment, names)) in moments.iter().zip(named.faces).enumerate() {
        let end = moments
            .get(at + 1)
            .map_or(i64::MAX, |next| next.at_ms)
            .min(moment.at_ms + HOLDS_MS);
        if end <= moment.at_ms {
            continue;
        }
        for ((person, group), seen) in names.into_iter().zip(&moment.seen) {
            spans.push(Span {
                person,
                from_ms: moment.at_ms,
                to_ms: end,
                x: (seen.x * 1000.).round() as i16,
                group,
            });
        }
    }
    (spans, named.groups)
}

type Group = (faces::Face, Option<Uuid>);

/// What a look has seen of the file.
enum Part<'a> {
    /// All of it, in the pictures of the seek bar.
    Rough,
    /// The key frames of the part from this time on.
    From(i64),
    /// All key frames.
    All(&'a [Group]),
}

async fn begin(pool: &PgPool, file: Uuid, stamp: &str, state: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM on_screen_files WHERE file_id=$1")
        .bind(file)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO on_screen_files(file_id,stamp,state) VALUES ($1,$2,$3)")
        .bind(file)
        .bind(stamp)
        .bind(state)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Put what a part showed in the place of what was known of it, and tell those
/// who watch the file.
async fn keep(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    spans: &[Span],
    part: Part<'_>,
) -> anyhow::Result<()> {
    let (from, to) = match part {
        Part::From(from) => (from, from + PART_MS),
        _ => (0, i64::MAX),
    };
    let mut tx = pool.begin().await?;
    let current = sqlx::query(
        "UPDATE on_screen_files o SET state=CASE WHEN $3 THEN 'ready' ELSE state END,at=now()
         FROM library_files f WHERE o.file_id=$1 AND o.stamp=$2 AND f.id=$1 AND f.content_stamp=$2",
    )
    .bind(file)
    .bind(stamp)
    .bind(matches!(part, Part::All(_)))
    .execute(&mut *tx)
    .await?;
    ensure!(current.rows_affected() == 1, "source changed");
    sqlx::query("DELETE FROM face_intervals WHERE interval_type='display' AND file_id=$1 AND from_ms>=$2 AND from_ms<$3")
        .bind(file)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await?;
    let last = if let Part::All(groups) = part {
        // Somebody can have been joined with another record meanwhile.
        for (number, (face, person)) in groups.iter().enumerate() {
            sqlx::query(
                "INSERT INTO on_screen_groups(file_id,face_group,person_id,face)
                 VALUES ($1,$2,(SELECT id FROM people WHERE id=$3),$4)",
            )
            .bind(file)
            .bind(number as i32)
            .bind(person)
            .bind(face.as_slice())
            .execute(&mut *tx)
            .await?;
        }
        true
    } else {
        false
    };
    let column = |value: fn(&Span) -> i64| spans.iter().map(value).collect::<Vec<_>>();
    sqlx::query(
        "WITH s AS MATERIALIZED (
             SELECT * FROM unnest($2::uuid[],$3::bigint[],$4::bigint[],$5::bigint[],$6::bigint[])
                 s(person,from_ms,to_ms,x,face_group)
         ), faces AS (
             INSERT INTO face_intervals(interval_type,file_id,observed_group,from_ms,to_ms,x)
             SELECT 'observation',$1,face_group,from_ms,to_ms,x FROM s WHERE $7 ON CONFLICT DO NOTHING
         ) INSERT INTO face_intervals(interval_type,file_id,person_id,from_ms,to_ms,x,face_group)
         SELECT 'display',$1,s.person,s.from_ms,s.to_ms,s.x,CASE WHEN $7 THEN s.face_group END
         FROM s JOIN people p ON p.id=s.person ON CONFLICT DO NOTHING",
    )
    .bind(file)
    .bind(spans.iter().map(|span| span.person).collect::<Vec<_>>())
    .bind(column(|span| span.from_ms))
    .bind(column(|span| span.to_ms))
    .bind(column(|span| i64::from(span.x)))
    .bind(column(|span| span.group as i64))
    .bind(last)
    .execute(&mut *tx)
    .await?;
    tell(&mut tx, file).await?;
    tx.commit().await?;
    Ok(())
}

/// Tell the apps that play the file now. A file can play without a title, such
/// as one whose title was taken away meanwhile.
async fn tell(conn: &mut PgConnection, file: Uuid) -> sqlx::Result<()> {
    let watching: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT account_id,entity_id FROM playbacks
         WHERE file_id=$1 AND expires_at>now() AND entity_id IS NOT NULL",
    )
    .bind(file)
    .fetch_all(&mut *conn)
    .await?;
    for (account, item) in watching {
        let of = format!("/v1/items/{item}/on-screen");
        crate::http::note_change(&mut *conn, Some(account), &of).await?;
    }
    Ok(())
}

/// What other episodes taught about the cast.
async fn recall(pool: &PgPool, series: Uuid, people: &mut [Person]) -> sqlx::Result<()> {
    let rows: Vec<(Uuid, Vec<f32>)> = sqlx::query_as(
        "SELECT person_id,face FROM face_examples WHERE example_type='automatic' AND series_id=$1 AND model=$2 ORDER BY id",
    )
    .bind(series)
    .bind(faces::VERSION)
    .fetch_all(pool)
    .await?;
    let mut known: HashMap<Uuid, Vec<faces::Face>> = HashMap::new();
    for (person, face) in rows {
        known
            .entry(person)
            .or_default()
            .extend(faces::stored(&face));
    }
    for person in people {
        person.known = known.remove(&person.id).unwrap_or_default();
    }
    Ok(())
}

async fn teach(
    pool: &PgPool,
    series: Uuid,
    people: &[Person],
    lessons: &[(usize, faces::Face)],
) -> sqlx::Result<()> {
    let mut known: Vec<_> = people.iter().map(|person| person.known.clone()).collect();
    for (person, face) in lessons {
        if !faces::learn(&mut known[*person], *face) {
            continue;
        }
        sqlx::query(
            "INSERT INTO face_examples(example_type,series_id,person_id,model,face)
             SELECT 'automatic',e.id,p.id,$3,$4 FROM entities e,people p WHERE e.id=$1 AND p.id=$2",
        )
        .bind(series)
        .bind(people[*person].id)
        .bind(faces::VERSION)
        .bind(face.as_slice())
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_part_being_watched_comes_first() {
        let mut done = vec![false; 4];
        let mut order = Vec::new();
        while let Some(part) = next(&done, 2 * PART_MS + 1) {
            done[part] = true;
            order.push(part);
        }
        assert_eq!(order, [2, 3, 0, 1]);
        assert_eq!(next(&[false, false], 99 * PART_MS), Some(1));
        assert_eq!(next(&[true], 0), None);
    }

    #[test]
    fn somebody_who_turns_away_stays_in_the_scene() {
        let person_id = Uuid::now_v7();
        let row = |from_ms, to_ms| Row {
            person_id,
            name: "Name".into(),
            character: None,
            photo: None,
            from_ms,
            to_ms,
            x: 500,
        };
        let people = people(vec![row(0, 4000), row(30_000, 35_000), row(90_000, 95_000)]);
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].seen.len(), 3);
        assert_eq!(people[0].scenes, [[0, 35_000], [90_000, 95_000]]);
    }

    /// A session keeps its file when the title is taken away.
    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_file_that_plays_without_a_title_does_not_stop_the_look() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("on_screen_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO accounts(id,username,password_hash) VALUES (md5('me')::uuid,'me','x');
             INSERT INTO account_sessions(id,account_id,token_hash)
               VALUES (md5('s')::uuid,md5('me')::uuid,sha256('s'));
             INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','tv');
             INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/m');
             INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status)
               VALUES (md5('f')::uuid,md5('l')::uuid,md5('p')::uuid,'a',1,now(),'primary','s','ok');
             INSERT INTO playbacks(account_id,account_session_id,file_id,ticket_hash,file_stamp,mode)
               VALUES (md5('me')::uuid,md5('s')::uuid,md5('f')::uuid,sha256('t'),'s','direct');",
        )
        .execute(&pool)
        .await?;
        let file: Uuid = sqlx::query_scalar("SELECT id FROM library_files")
            .fetch_one(&pool)
            .await?;
        tell(&mut *pool.acquire().await?, file).await?;
        Ok(())
    }
}
