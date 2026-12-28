//! What was done to each song. The table `file_steps` has one row for a file and
//! a step, and it alone says what a song still needs. A new model or measurement
//! is one more entry in [`ALL`], and code that finds its result.
//!
//! The results lie in tables of their own. Who writes one notes its step in the
//! same transaction.
pub(crate) mod counts;
mod fill;

use anyhow::Result;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub(crate) use fill::{filled_to, learn, old_columns, ready, run as fill};

/// The sound that a step reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Sound {
    /// It works from the result of another step.
    None,
    /// The first and the last minute and a little more.
    Ends,
    /// The whole song, or its first ten minutes.
    Whole,
}

/// Where a step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "MusicStepPlace")]
pub(crate) enum Place {
    Processor,
    /// The graphics chip where there is one that is faster.
    Graphics,
    /// Another server is asked.
    Network,
}

/// The number or the name of the rule or the model that a step follows.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Version {
    Number(i16),
    Name(&'static str),
}

#[derive(Debug)]
pub(crate) struct Step {
    pub name: &'static str,
    /// Its name for people, in English.
    pub title: &'static str,
    /// Another version is done again for every song.
    pub version: Version,
    pub sound: Sound,
    pub place: Place,
    /// A song needs these before this step.
    pub after: &'static [&'static str],
    /// The results of two songs are compared with each other. Those of two
    /// versions cannot be, so a new one is taken into use for all songs at once.
    /// Its results need a place beside those of the version in use.
    pub compared: bool,
    /// Every song needs it. The others are for some songs only.
    pub every: bool,
}

pub(crate) const LOUDNESS: Step = Step {
    name: "loudness",
    title: "Loudness",
    version: Version::Number(1),
    sound: Sound::Whole,
    place: Place::Processor,
    after: &[],
    compared: false,
    every: true,
};
pub(crate) const LEVELS: Step = Step {
    name: "levels",
    title: "Key, tempo and waveform",
    ..LOUDNESS
};
pub(crate) const FINGERPRINT: Step = Step {
    name: "fingerprint",
    title: "Fingerprint",
    ..LOUDNESS
};
pub(crate) const STYLES: Step = Step {
    name: "styles",
    title: "Genres and moods",
    version: Version::Name(super::VERSION),
    place: Place::Graphics,
    compared: true,
    ..LOUDNESS
};
pub(crate) const CLAP: Step = Step {
    name: "clap",
    title: "Search by description",
    version: Version::Name(super::CLAP_VERSION),
    place: Place::Graphics,
    compared: true,
    ..LOUDNESS
};
pub(crate) const EDGES: Step = Step {
    name: "edges",
    title: "Beginning and end",
    version: Version::Number(super::edges::VERSION),
    sound: Sound::Ends,
    after: &["loudness"],
    ..LOUDNESS
};
pub(crate) const BEATS: Step = Step {
    name: "beats",
    title: "Beats",
    version: Version::Number(super::beats::VERSION),
    place: Place::Graphics,
    ..EDGES
};
/// Only songs that found no match are looked up.
pub(crate) const ACOUSTID: Step = Step {
    name: "acoustid",
    title: "AcoustID",
    sound: Sound::None,
    place: Place::Network,
    after: &["fingerprint"],
    every: false,
    ..LOUDNESS
};

/// Every step, in the order of the page.
pub(crate) const ALL: [&Step; 8] = [
    &LOUDNESS,
    &LEVELS,
    &FINGERPRINT,
    &STYLES,
    &CLAP,
    &EDGES,
    &BEATS,
    &ACOUSTID,
];
/// What the models find in a whole song. A music library asks for these.
pub(crate) const ANALYSIS: [&Step; 2] = [&STYLES, &CLAP];

impl Step {
    pub fn version(&self) -> String {
        match self.version {
            Version::Number(number) => number.to_string(),
            Version::Name(name) => name.to_owned(),
        }
    }

    pub fn is(&self, other: &Step) -> bool {
        self.name == other.name
    }
}

pub(crate) fn find(name: &str) -> Option<&'static Step> {
    ALL.into_iter().find(|step| step.name == name)
}

fn names(steps: &[&Step]) -> (Vec<&'static str>, Vec<String>) {
    steps.iter().map(|step| (step.name, step.version())).unzip()
}

/// How a step ended for a song.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Done,
    /// It looked, and there is none, such as no steady beat.
    Nothing,
    /// The song is too short, silent or damaged for it.
    Unfit,
    /// It is tried again later.
    Failed,
    /// Another server was asked and has not answered yet.
    Waiting,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Nothing => "nothing",
            Self::Unfit => "unfit",
            Self::Failed => "failed",
            Self::Waiting => "waiting",
        }
    }
}

/// Holds when the file `$id` with the content `$stamp` lacks one of the steps
/// `$steps`, whose wanted versions are in `$versions`. A failed step counts when
/// its time has come, or always with `at once`.
macro_rules! lacks {
    ($id:literal, $stamp:literal, $steps:literal, $versions:literal, at once) => {
        $crate::sonic::steps::lacks!($id, $stamp, $steps, $versions, "had.state<>'failed'")
    };
    ($id:literal, $stamp:literal, $steps:literal, $versions:literal) => {
        $crate::sonic::steps::lacks!(
            $id,
            $stamp,
            $steps,
            $versions,
            "(had.state<>'failed' OR had.retry_at>now())"
        )
    };
    ($id:literal, $stamp:literal, $steps:literal, $versions:literal, $good:literal) => {
        concat!(
            "EXISTS (SELECT FROM unnest(",
            $steps,
            "::text[],",
            $versions,
            "::text[]) need(step,version)
                 WHERE NOT EXISTS (SELECT FROM file_steps had WHERE had.file_id=",
            $id,
            "
                     AND had.step=need.step AND had.version=need.version AND had.stamp=",
            $stamp,
            "
                     AND ",
            $good,
            "))"
        )
    };
}
pub(crate) use lacks;

/// The parameters of [`lacks`] for these steps.
pub(crate) fn wanted(steps: &[&Step]) -> (Vec<&'static str>, Vec<String>) {
    names(steps)
}

/// Which of `steps` the file lacks now, whether they failed before or not.
pub(crate) async fn missing(
    pool: &PgPool,
    file: Uuid,
    steps: &[&'static Step],
) -> Result<Vec<&'static Step>> {
    learn(pool, &[file]).await?;
    let (names, versions) = names(steps);
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT w.step FROM library_files f,unnest($2::text[],$3::text[]) w(step,version)
         WHERE f.id=$1 AND NOT EXISTS (SELECT FROM file_steps d WHERE d.file_id=f.id
             AND d.step=w.step AND d.version=w.version AND d.stamp=f.content_stamp
             AND d.state<>'failed')",
    )
    .bind(file)
    .bind(names)
    .bind(versions)
    .fetch_all(pool)
    .await?;
    Ok(steps
        .iter()
        .copied()
        .filter(|step| missing.iter().any(|name| name == step.name))
        .collect())
}

/// Whether the sound of the file is known to give nothing for the step.
pub(crate) async fn is_unfit(pool: &PgPool, file: Uuid, step: &Step) -> Result<bool> {
    learn(pool, &[file]).await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM file_steps d JOIN library_files f ON f.id=d.file_id
             WHERE d.file_id=$1 AND d.step=$2 AND d.version=$3 AND d.stamp=f.content_stamp
               AND d.state='unfit')",
    )
    .bind(file)
    .bind(step.name)
    .bind(step.version())
    .fetch_one(pool)
    .await?)
}

/// A song that a step can be done for.
#[derive(sqlx::FromRow)]
pub(crate) struct Due {
    pub file: Uuid,
    pub stamp: String,
    pub library: Uuid,
}

/// Those of `files` that a step can be done for now, in their order: it is
/// missing, old or due again, and what it needs first is there.
pub(crate) async fn due(pool: &PgPool, files: &[Uuid], steps: &[&Step]) -> Result<Vec<Due>> {
    learn(pool, files).await?;
    let (names, versions) = names(steps);
    let mut before: Vec<_> = steps
        .iter()
        .flat_map(|step| step.after)
        .filter(|name| !names.contains(name))
        .collect();
    before.sort_unstable();
    before.dedup();
    Ok(sqlx::query_as(concat!(
        "SELECT f.id AS file,f.content_stamp AS stamp,f.library_id AS library
         FROM unnest($1::uuid[]) WITH ORDINALITY q(id,n)
         JOIN library_files f ON f.id=q.id
         JOIN libraries l ON l.id=f.library_id AND l.removed_at IS NULL AND l.kind='music'
         WHERE f.class='primary' AND f.status='ok' AND NOT f.rescan_needed
           AND ",
        lacks!("f.id", "f.content_stamp", "$2", "$3"),
        " AND NOT EXISTS (SELECT FROM unnest($4::text[]) b(step)
               WHERE NOT EXISTS (SELECT FROM file_steps d WHERE d.file_id=f.id
                   AND d.step=b.step AND d.stamp=f.content_stamp AND d.state='done'))
         ORDER BY q.n"
    ))
    .bind(files)
    .bind(names)
    .bind(versions)
    .bind(before)
    .fetch_all(pool)
    .await?)
}

/// Note what became of steps, in the transaction that writes their results and
/// holds the row of the file.
pub(crate) async fn note(
    conn: &mut PgConnection,
    file: Uuid,
    ended: &[(&Step, State)],
) -> sqlx::Result<()> {
    let (steps, states): (Vec<&Step>, Vec<_>) = ended
        .iter()
        .map(|(step, state)| (*step, state.name()))
        .unzip();
    let (names, versions) = names(&steps);
    sqlx::query(
        "INSERT INTO file_steps(file_id,step,version,stamp,state,done_at)
         SELECT f.id,w.step,w.version,f.content_stamp,w.state,now()
         FROM library_files f,unnest($2::text[],$3::text[],$4::text[]) w(step,version,state)
         WHERE f.id=$1
         ON CONFLICT(file_id,step) DO UPDATE SET version=excluded.version,stamp=excluded.stamp,
             state=excluded.state,done_at=excluded.done_at,tries=0,retry_at=NULL,reason=NULL,
             request_key=NULL",
    )
    .bind(file)
    .bind(names)
    .bind(versions)
    .bind(states)
    .execute(conn)
    .await?;
    Ok(())
}

/// Note that steps got nothing from the sound of a file and never will. What is
/// done stays.
pub(crate) async fn unfit(
    conn: &mut PgConnection,
    file: Uuid,
    stamp: &str,
    steps: &[&Step],
) -> sqlx::Result<()> {
    let (names, versions) = names(steps);
    sqlx::query(
        "INSERT INTO file_steps AS s(file_id,step,version,stamp,state,done_at)
         SELECT f.id,w.step,w.version,f.content_stamp,'unfit',now()
         FROM library_files f,unnest($3::text[],$4::text[]) w(step,version)
         WHERE f.id=$1 AND f.content_stamp=$2
         ON CONFLICT(file_id,step) DO UPDATE SET version=excluded.version,stamp=excluded.stamp,
             state=excluded.state,done_at=excluded.done_at,tries=0,retry_at=NULL,reason=NULL
         WHERE s.stamp<>excluded.stamp OR s.state NOT IN ('done','nothing')",
    )
    .bind(file)
    .bind(stamp)
    .bind(names)
    .bind(versions)
    .execute(conn)
    .await?;
    Ok(())
}

/// Note a failure that is of this song, and when to try again: after an hour,
/// and then twice as long each time, up to a week. What is done stays.
pub(crate) async fn failed(
    pool: &PgPool,
    file: Uuid,
    stamp: &str,
    steps: &[&Step],
    error: &anyhow::Error,
) -> sqlx::Result<()> {
    if !of_this_song(error) {
        return Ok(());
    }
    let (names, versions) = names(steps);
    let reason: String = crate::jobs::media::cause(error).chars().take(200).collect();
    sqlx::query(
        "INSERT INTO file_steps AS s(file_id,step,version,stamp,state,done_at,tries,retry_at,reason)
         SELECT f.id,w.step,w.version,f.content_stamp,'failed',now(),1,now()+interval '1 hour',$5
         FROM library_files f,unnest($3::text[],$4::text[]) w(step,version)
         WHERE f.id=$1 AND f.content_stamp=$2
         ON CONFLICT(file_id,step) DO UPDATE SET version=excluded.version,stamp=excluded.stamp,
             state=excluded.state,done_at=excluded.done_at,reason=excluded.reason,
             tries=CASE WHEN s.stamp=excluded.stamp AND s.version=excluded.version
                 THEN s.tries+1 ELSE 1 END,
             retry_at=now()+least(interval '7 days',interval '1 hour'
                 *CASE WHEN s.stamp=excluded.stamp AND s.version=excluded.version
                     THEN 2^least(s.tries,10) ELSE 1 END)
         WHERE s.stamp<>excluded.stamp OR s.version<>excluded.version
             OR s.state NOT IN ('done','nothing','unfit')",
    )
    .bind(file)
    .bind(stamp)
    .bind(names)
    .bind(versions)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// Storage that is away, a stopped program and a missing model say nothing about
/// the song.
fn of_this_song(error: &anyhow::Error) -> bool {
    const OTHERS: [&str; 3] = ["model_setup_failed", "source_unavailable", "source changed"];
    if error.is::<crate::library::probe::Stopped>() || crate::library::volume::unreachable(error) {
        return false;
    }
    let said = format!("{error:#}");
    !OTHERS.iter().any(|other| said.contains(other))
}

/// The version whose results are in use. It is the wanted one, unless that is
/// still on its way through the songs.
pub(crate) async fn in_use(pool: &PgPool, step: &Step) -> sqlx::Result<String> {
    let wanted = step.version();
    if !step.compared {
        return Ok(wanted);
    }
    let kept: Option<String> =
        sqlx::query_scalar("SELECT version FROM file_step_versions WHERE step=$1")
            .bind(step.name)
            .fetch_optional(pool)
            .await?;
    if let Some(kept) = kept {
        return Ok(kept);
    }
    // The first version of a step has nothing beside it.
    sqlx::query_scalar(
        "INSERT INTO file_step_versions AS v(step,version) VALUES($1,$2)
         ON CONFLICT(step) DO UPDATE SET version=v.version RETURNING version",
    )
    .bind(step.name)
    .bind(wanted)
    .fetch_one(pool)
    .await
}

/// Take the wanted version into use when 98 of 100 songs have it. `songs` are
/// those that can have it, `done` those that do. Returns the version in use.
pub(crate) async fn take_over(
    pool: &PgPool,
    step: &Step,
    songs: i64,
    done: i64,
) -> sqlx::Result<String> {
    let (used, wanted) = (in_use(pool, step).await?, step.version());
    if used == wanted || done == 0 || done * 100 < songs * 98 {
        return Ok(used);
    }
    sqlx::query(
        "UPDATE file_step_versions SET version=$2,since=now() WHERE step=$1 AND version=$3",
    )
    .bind(step.name)
    .bind(&wanted)
    .bind(&used)
    .execute(pool)
    .await?;
    tracing::info!(
        step = step.name,
        from = used,
        to = wanted,
        "a new version is in use"
    );
    Ok(wanted)
}

#[cfg(test)]
mod tests;
