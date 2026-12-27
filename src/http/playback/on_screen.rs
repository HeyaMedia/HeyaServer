//! Which of the cast is on screen, for the title that somebody plays. Its key
//! frames are read once, a little after the start and from the position of the
//! player on, and the times are kept for as long as the file stays the same.
//! Nothing is looked at ahead.
use std::{collections::HashMap, time::Duration};

use aide::axum::{ApiRouter, routing::get_with};
use anyhow::{Context, ensure};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{Identity, Problem, Profile, Session, plan, prepared, protected, render, tracks};
use crate::{
    faces::{self, Models, Person, Seen},
    http::client::{self, PictureFormat},
    library::{
        inventory::{Source, facts},
        probe,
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
             WHERE x.file_id=$1 AND e.kind IN ('movie','episode')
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

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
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
enum Progress {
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
    .fetch_one(&pool)
    .await?;
    let state = match (ready, working) {
        _ if !on => Progress::None,
        (true, _) => Progress::Ready,
        (_, true) => Progress::Working,
        _ => Progress::None,
    };
    let rows: Vec<Row> = if state == Progress::None {
        Vec::new()
    } else {
        sqlx::query_as(concat!(
            titles!(),
            ", roles AS (
                 SELECT DISTINCT ON (c.person_id) c.person_id,c.character,t.far,c.ordinal
                 FROM titles t JOIN credits c ON c.entity_id=t.id AND c.role='cast'
                 ORDER BY c.person_id,t.far,c.ordinal
             )
             SELECT s.person_id,p.name,r.character,p.photo,s.from_ms,s.to_ms,s.x
             FROM on_screen_files o JOIN library_files f ON f.id=o.file_id AND f.content_stamp=o.stamp
             JOIN on_screen_times s ON s.file_id=o.file_id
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
/// tried again after some days, when the cast can have other photos.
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
                   AND (o.state='ready' OR o.state='failed' AND o.at>now()-interval '3 days')))
         AND EXISTS (SELECT FROM titles)
         AND NOT EXISTS (SELECT FROM titles t JOIN entities_details d ON d.entity_id=t.id
             WHERE d.key='genre' AND lower(d.value) IN ('animation','anime'))"
    ))
    .bind(file)
    .bind(stamp)
    .fetch_one(pool)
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
    person: Uuid,
    from_ms: i64,
    to_ms: i64,
    x: i16,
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
        "SELECT p.id,p.photo FROM titles t JOIN credits c ON c.entity_id=t.id AND c.role='cast'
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

    let parts = (plan.duration_ms as u64).div_ceil(PART_MS as u64).max(1) as usize;
    let mut done = vec![false; parts];
    let mut moments: Vec<Moment> = Vec::new();
    while let Some(part) = next(&done, position(pool, id).await?) {
        let from_ms = part as i64 * PART_MS;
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
        let mut found;
        (models, found) = crate::background::compute(move || {
            let found = faces_in(&mut models, folder.path(), from_ms);
            found.map(|found| (models, found))
        })
        .await??;
        keep(pool, id, stamp, &spans(&found, &people), false).await?;
        moments.append(&mut found);
        done[part] = true;
    }
    drop(models);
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
    let spans = spans(&moments, &people);
    keep(pool, id, stamp, &spans, true).await?;
    tracing::info!(
        file_id=%id,
        pictures = moments.len(),
        faces = moments.iter().map(|moment| moment.seen.len()).sum::<usize>(),
        named = spans.len(),
        seconds = started.elapsed().as_secs(),
        "looked who is on screen"
    );
    Ok(())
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
        "SELECT p.position+coalesce(s.part_start_ms,0) FROM playback_sessions s
         JOIN entity_progress p ON p.account_id=s.account_id AND p.entity_id=s.entity_id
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

/// Each picture stands for the time until the next one.
fn spans(moments: &[Moment], people: &[Person]) -> Vec<Span> {
    let mut spans = Vec::new();
    for (at, moment) in moments.iter().enumerate() {
        let end = moments
            .get(at + 1)
            .map_or(i64::MAX, |next| next.at_ms)
            .min(moment.at_ms + HOLDS_MS);
        if end <= moment.at_ms {
            continue;
        }
        for (name, seen) in faces::names(&moment.seen, people)
            .into_iter()
            .zip(&moment.seen)
        {
            if let Some(person) = name {
                spans.push(Span {
                    person: people[person].id,
                    from_ms: moment.at_ms,
                    to_ms: end,
                    x: (seen.x * 1000.).round() as i16,
                });
            }
        }
    }
    spans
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

/// Add what a part showed, or put the final times in the place of all parts.
async fn keep(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    spans: &[Span],
    last: bool,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let current = sqlx::query(
        "UPDATE on_screen_files o SET state=CASE WHEN $3 THEN 'ready' ELSE state END,at=now()
         FROM library_files f WHERE o.file_id=$1 AND o.stamp=$2 AND f.id=$1 AND f.content_stamp=$2",
    )
    .bind(file)
    .bind(stamp)
    .bind(last)
    .execute(&mut *tx)
    .await?;
    ensure!(current.rows_affected() == 1, "source changed");
    if last {
        sqlx::query("DELETE FROM on_screen_times WHERE file_id=$1")
            .bind(file)
            .execute(&mut *tx)
            .await?;
    }
    let column = |value: fn(&Span) -> i64| spans.iter().map(value).collect::<Vec<_>>();
    // Somebody can have been joined with another record meanwhile.
    sqlx::query(
        "INSERT INTO on_screen_times(file_id,person_id,from_ms,to_ms,x)
         SELECT $1,s.person,s.from_ms,s.to_ms,s.x
         FROM unnest($2::uuid[],$3::bigint[],$4::bigint[],$5::bigint[]) s(person,from_ms,to_ms,x)
         JOIN people p ON p.id=s.person ON CONFLICT DO NOTHING",
    )
    .bind(file)
    .bind(spans.iter().map(|span| span.person).collect::<Vec<_>>())
    .bind(column(|span| span.from_ms))
    .bind(column(|span| span.to_ms))
    .bind(column(|span| i64::from(span.x)))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What other episodes taught about the cast.
async fn recall(pool: &PgPool, series: Uuid, people: &mut [Person]) -> sqlx::Result<()> {
    let rows: Vec<(Uuid, Vec<f32>)> = sqlx::query_as(
        "SELECT person_id,face FROM known_faces WHERE series_id=$1 AND model=$2 ORDER BY id",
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
            "INSERT INTO known_faces(series_id,person_id,model,face)
             SELECT e.id,p.id,$3,$4 FROM entities e,people p WHERE e.id=$1 AND p.id=$2",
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
}
