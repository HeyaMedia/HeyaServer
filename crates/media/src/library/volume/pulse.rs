//! Whether the disks below each library folder still answer.
//!
//! A read from local disks that hang does not fail: it never comes back, and
//! nothing can end it. A share gives an error instead, each time anew. So one
//! small look goes to a folder that is in use, never a second one while the
//! first has no answer, and everybody else asks here before reading. A folder
//! that nobody uses is left alone, so that its disks can sleep.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Error, Purpose, Root, Storage};

/// Without an answer for this long, the disks of a folder do not answer.
/// Disks that slept need up to twenty seconds.
const PATIENCE: Duration = Duration::from_secs(30);
/// A folder that answered is not looked at again for this long.
const FRESH: Duration = Duration::from_secs(30);
/// The next look at a folder that does not answer.
const AGAIN: Duration = Duration::from_secs(60);
/// How often work that already reads asks about its folders.
const ASK: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Folder {
    /// The number of the look that has no answer yet.
    asked: Option<u64>,
    /// When the first look began that got no good answer.
    since: Option<(Instant, crate::Timestamp)>,
    answered: Option<Instant>,
}

#[derive(Default)]
struct Folders {
    last: u64,
    known: HashMap<Uuid, Folder>,
}

#[derive(Clone, Default)]
struct Pulse(Arc<Mutex<Folders>>);

static PULSE: LazyLock<Pulse> = LazyLock::new(Pulse::default);

impl Pulse {
    fn folders(&self) -> MutexGuard<'_, Folders> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The right to look at a folder now. None while a look has no answer yet,
    /// and shortly after a good one.
    fn begin(&self, id: Uuid) -> Option<Look> {
        let mut folders = self.folders();
        folders.last += 1;
        let number = folders.last;
        let folder = folders.known.entry(id).or_default();
        if folder.asked.is_some()
            || folder.since.is_none() && folder.answered.is_some_and(|at| at.elapsed() < FRESH)
        {
            return None;
        }
        folder.asked = Some(number);
        folder
            .since
            .get_or_insert_with(|| (Instant::now(), chrono::Utc::now()));
        Some(Look {
            pulse: self.clone(),
            id,
            number,
        })
    }

    fn silent(&self, id: Uuid, patience: Duration) -> Option<crate::Timestamp> {
        let (began, at) = self.folders().known.get(&id)?.since?;
        (began.elapsed() >= patience).then_some(at)
    }
}

/// One look at a folder. Dropped without `failed`, it was answered: a disk that
/// says no does answer.
struct Look {
    pulse: Pulse,
    id: Uuid,
    number: u64,
}

impl Look {
    /// The storage could not be reached. The folder stays without an answer.
    fn failed(self) {
        let mut folders = self.pulse.folders();
        if let Some(folder) = folders.known.get_mut(&self.id)
            && folder.asked == Some(self.number)
        {
            folder.asked = None;
        }
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        let mut folders = self.pulse.folders();
        if let Some(folder) = folders.known.get_mut(&self.id)
            && folder.asked == Some(self.number)
        {
            *folder = Folder {
                answered: Some(Instant::now()),
                ..Folder::default()
            };
        }
    }
}

/// Since when the disks of this library folder do not answer.
pub fn silent(id: Uuid) -> Option<crate::Timestamp> {
    PULSE.silent(id, PATIENCE)
}

fn no_answer() -> Error {
    Error::Unreachable(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the disks of this library folder do not answer",
    ))
}

/// Before a folder is read: refuse while its disks do not answer, and see from
/// time to time that they do. Costs the caller nothing but a glance.
pub(super) fn check(pool: Option<&PgPool>, root: &Root) -> Result<(), Error> {
    let _ = OPENED.try_with(|opened| {
        opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(root.id)
    });
    if silent(root.id).is_some() {
        return Err(no_answer());
    }
    if let Some(pool) = pool
        && let Some(look) = PULSE.begin(root.id)
    {
        tokio::spawn(follow(pool.clone(), root.clone(), look));
    }
    Ok(())
}

/// Look until the folder answers.
async fn follow(pool: PgPool, root: Root, first: Look) {
    let (id, mut next) = (root.id, Some(first));
    let mut told = false;
    loop {
        if let Some(look) = next.take() {
            begin(&pool, &root, look).await;
        }
        if !told && let Some(since) = silent(id) {
            told = true;
            tracing::warn!(target: "heya::library::volume::pulse", folder = %id, %since, "the disks of a library folder do not answer. Work on it waits");
            // It needs the database only, which answers.
            if let Err(error) = note(&pool, &root, Some(since)).await {
                tracing::warn!(target: "heya::library::volume::pulse", %error, "could not note that the disks of a folder do not answer");
            }
        }
        let open = {
            let folders = PULSE.folders();
            let folder = folders.known.get(&id);
            folder.is_some_and(|folder| folder.since.is_some())
        };
        if !open {
            // Also when an earlier start of the server noted it.
            match note(&pool, &root, None).await {
                Ok(true) => {
                    tracing::info!(target: "heya::library::volume::pulse", folder = %id, "the disks of a library folder answer again");
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(target: "heya::library::volume::pulse", %error, "could not note that the disks of a folder answer again");
                }
            }
            return;
        }
        tokio::time::sleep(if told { AGAIN } else { ASK }).await;
        next = PULSE.begin(id);
    }
}

/// Keep for the administration since when a folder does not answer, or that it
/// answers again now. Says whether that is new.
async fn note(pool: &PgPool, root: &Root, since: Option<crate::Timestamp>) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let new = match since {
        Some(since) => {
            sqlx::query(
                "DELETE FROM libraries_config
                 WHERE library_path_id=$1 AND key='disks_silent_until'",
            )
            .bind(root.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO libraries_config(library_id,library_path_id,key,value)
                 VALUES($1,$2,'disks_silent_since',$3)
                 ON CONFLICT(library_id,library_path_id,key)
                 DO UPDATE SET value=excluded.value,updated_at=now()",
            )
            .bind(root.library_id)
            .bind(root.id)
            .bind(since.to_rfc3339())
        }
        None => sqlx::query(
            "INSERT INTO libraries_config(library_id,library_path_id,key,value)
             SELECT library_id,library_path_id,'disks_silent_until',$2 FROM libraries_config
             WHERE library_path_id=$1 AND key='disks_silent_since' ON CONFLICT DO NOTHING",
        )
        .bind(root.id)
        .bind(chrono::Utc::now().to_rfc3339()),
    }
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if new {
        crate::http::note_change(&mut tx, None, "/v1/admin/disks").await?;
    }
    tx.commit().await?;
    Ok(new)
}

async fn begin(pool: &PgPool, root: &Root, look: Look) {
    // A name alone can come from memory while the disks hang, so a piece of a
    // file is read, each time another one.
    let sample: sqlx::Result<Option<(String, String, i64)>> = sqlx::query_as(
        "SELECT path,content_stamp,size_bytes FROM (
             SELECT path,content_stamp,size_bytes FROM library_files
             WHERE library_path_id=$1 AND class='primary' AND status='ok'
               AND NOT inspection_pending AND NOT rescan_needed AND NOT verification_needed
             ORDER BY id LIMIT 1000) f ORDER BY random() LIMIT 1",
    )
    .bind(root.id)
    .fetch_optional(pool)
    .await;
    let sample = sample.ok().flatten();
    let place =
        |size: i64| rand_core::RngCore::next_u64(&mut rand_core::OsRng) % size.max(1) as u64;
    if root.storage == Storage::Local {
        let folder = PathBuf::from(&root.root_path);
        // A thread of its own: those of the server are few, and its end waits
        // for them. Without a thread the look counts as answered.
        let _ = std::thread::Builder::new()
            .name("folder-look".into())
            .stack_size(256 << 10)
            .spawn(move || {
                let read = || -> std::io::Result<()> {
                    use std::io::{Read, Seek, SeekFrom};
                    let _ = std::fs::read_dir(&folder)?.next();
                    if let Some((path, _, size)) = sample {
                        let mut file = std::fs::File::open(folder.join(path))?;
                        file.seek(SeekFrom::Start(place(size)))?;
                        let _ = file.read(&mut [0; 4096])?;
                    }
                    Ok(())
                };
                match read().map_err(Error::from) {
                    Err(Error::Unreachable(_)) => look.failed(),
                    _ => drop(look),
                }
            });
        return;
    }
    let (pool, root) = (pool.clone(), root.clone());
    tokio::spawn(async move {
        let read = async {
            let volume = super::direct((&pool).into(), &root, Purpose::Scan).await?;
            let Some((path, stamp, size)) = sample else {
                return volume.list("".as_ref()).await.map(drop);
            };
            let file = volume.checked(path.as_ref(), &stamp).await?;
            let mut bytes = file.stream(place(size - 4096), 4096).await?;
            futures_util::StreamExt::next(&mut bytes)
                .await
                .transpose()?;
            Ok(())
        };
        match tokio::time::timeout(PATIENCE, read).await {
            Ok(Err(Error::Unreachable(_))) | Err(_) => look.failed(),
            _ => drop(look),
        }
    });
}

type Opened = Arc<Mutex<HashSet<Uuid>>>;

tokio::task_local! {
    static OPENED: Opened;
}

/// Run work that reads library folders. When one of them stops answering, the
/// work ends as with storage that went away, instead of waiting for ever.
pub async fn guarded<T>(work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    let opened = Opened::default();
    tokio::select! {
        done = OPENED.scope(opened.clone(), work) => done,
        () = one_silent(&opened) => Err(no_answer().into()),
    }
}

/// The same for work that has an end of its own: it is asked to `stop`. Also
/// says whether that was so.
pub async fn stopping<T>(stop: &CancellationToken, work: impl Future<Output = T>) -> (T, bool) {
    let opened = Opened::default();
    let mut work = std::pin::pin!(OPENED.scope(opened.clone(), work));
    tokio::select! {
        done = &mut work => (done, false),
        () = one_silent(&opened) => {
            stop.cancel();
            (work.await, true)
        }
    }
}

/// Ends when one of these folders does not answer.
async fn one_silent(opened: &Opened) {
    loop {
        tokio::time::sleep(ASK).await;
        let opened = opened.lock().unwrap_or_else(PoisonError::into_inner);
        if opened.iter().any(|id| silent(*id).is_some()) {
            return;
        }
    }
}

/// The same for one read of one folder, which a person waits for.
pub async fn answered<T>(
    id: Uuid,
    read: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let ends = async {
        while silent(id).is_none() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    tokio::select! {
        biased;
        () = ends => Err(no_answer()),
        done = read => done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::volume::unreachable;

    const SHORT: Duration = Duration::from_millis(50);

    #[test]
    fn a_folder_that_hangs_gets_one_look_and_is_well_again_by_itself() {
        let pulse = Pulse::default();
        let (hangs, works) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let look = pulse.begin(hangs).unwrap();
        // Not at once: a disk may only sleep.
        assert!(pulse.silent(hangs, PATIENCE).is_none());
        std::thread::sleep(SHORT);
        let since = pulse.silent(hangs, SHORT).expect("it does not answer");
        // No pile of looks while the first one waits.
        assert!((0..100).all(|_| pulse.begin(hangs).is_none()));
        // A share says after a while that it cannot be reached. The time stays
        // that of the first look, and the next one may begin.
        look.failed();
        let look = pulse.begin(hangs).unwrap();
        assert_eq!(pulse.silent(hangs, SHORT), Some(since));
        // Another folder is not concerned, and rests after a good answer.
        drop(pulse.begin(works).unwrap());
        assert!(pulse.silent(works, Duration::ZERO).is_none());
        assert!(pulse.begin(works).is_none());

        drop(look);
        assert!(pulse.silent(hangs, Duration::ZERO).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn work_ends_when_its_folder_stops_answering() {
        let id = Uuid::from_u128(0x7e57);
        let hangs = async {
            OPENED.with(|opened| opened.lock().unwrap().insert(id));
            std::future::pending::<anyhow::Result<()>>().await
        };
        let look = PULSE.begin(id).unwrap();
        // As if it had begun a while ago.
        if let Some(folder) = PULSE.folders().known.get_mut(&id) {
            let (began, at) = folder.since.unwrap();
            folder.since = Some((began.checked_sub(PATIENCE).unwrap(), at));
        }
        assert!(unreachable(&guarded(hangs).await.unwrap_err()));
        let read = std::future::pending::<Result<(), Error>>();
        assert!(matches!(
            answered(id, read).await,
            Err(Error::Unreachable(_))
        ));
        drop(look);
        assert!(answered(id, async { Ok(()) }).await.is_ok());
        assert!(guarded(async { Ok(()) }).await.is_ok());
    }
}
