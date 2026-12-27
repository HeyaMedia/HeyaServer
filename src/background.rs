//! Work that nobody waits for: scans, analyses, skip marks and previews. It
//! runs at low priority, so that a song or film that plays comes first.
use std::{
    ffi::OsStr,
    future::Future,
    pin::pin,
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use sqlx::PgPool;
use tokio::{process::Command, sync::Notify};

/// Enough to let playback go first, and not so much that the work stands still.
const NICE: &str = "10";

tokio::task_local! {
    static LOW: bool;
}

/// Run `work` as background work, or not. Tasks that it spawns are on their own.
pub(crate) async fn when<F: Future>(low: bool, work: F) -> F::Output {
    LOW.scope(low, work).await
}

/// Run the job of a worker as background work.
pub(crate) async fn job<F: Future>(work: F) -> F::Output {
    when(true, work).await
}

/// Whether nobody waits for what runs now.
pub(crate) fn is_low() -> bool {
    LOW.try_with(|low| *low).unwrap_or(false)
}

/// A program such as FFmpeg, at the priority of what runs now.
pub(crate) fn tool(program: impl AsRef<OsStr>) -> Command {
    let before = if is_low() { LOWERED.as_slice() } else { &[] };
    let Some((first, rest)) = before.split_first() else {
        return Command::new(program);
    };
    let mut command = Command::new(first);
    command.args(rest).arg(program);
    command
}

/// What stands before a program to lower its priority. Empty where the computer
/// has no such tool: the work then runs at normal priority.
static LOWERED: LazyLock<Vec<&str>> = LazyLock::new(|| {
    let mut before = Vec::new();
    if cfg!(unix) && starts(&["nice", "-n", NICE]) {
        before.extend(["nice", "-n", NICE]);
    } else {
        tracing::warn!("cannot lower the priority of background programs");
    }
    // The kernel orders the reads of a plain disk by this. ZFS and network
    // shares ignore it.
    let disk = ["ionice", "-c", "2", "-n", "7"];
    if cfg!(target_os = "linux") && starts(&disk) {
        before.extend(disk);
    }
    before
});

fn starts(command: &[&str]) -> bool {
    std::process::Command::new(command[0])
        .args(&command[1..])
        .arg("true")
        .output()
        .is_ok_and(|done| done.status.success())
}

/// Compute off the async threads, at the priority of what runs now.
pub(crate) async fn compute<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    if !is_low() {
        return Ok(tokio::task::spawn_blocking(work).await?);
    }
    // A thread of its own: without rights, a thread cannot go back to the
    // normal priority, and the blocking threads of the runtime serve everybody.
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("background".into())
        .spawn(move || {
            lower();
            let _ = done.send(work());
        })
        .context("start a background thread")?;
    result.await.context("background work failed")
}

/// Lower the priority of this thread, and of threads that it starts. Elsewhere
/// than on Linux the call would change the whole server.
fn lower() {
    #[cfg(target_os = "linux")]
    // SAFETY: the call takes numbers only. Zero is the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

/// How many programs of background work run together at the least. Two, so that
/// a long one does not hold up everything else.
const LEAST: usize = 2;
/// Tools with a longer limit than this may take half of the turns.
const LONG: Duration = Duration::from_secs(300);

static GATE: LazyLock<Gate> = LazyLock::new(Gate::new);

/// Wait until a program of background work may run. Playback never waits.
/// `limit` is how long the program may take.
pub(crate) async fn turn(limit: Duration) -> Option<Turn<'static>> {
    if !is_low() {
        return None;
    }
    Some(GATE.enter(limit > LONG).await)
}

#[derive(Default, Debug, PartialEq)]
struct Inside {
    all: usize,
    long: usize,
}

struct Gate {
    width: AtomicUsize,
    inside: Mutex<Inside>,
    changed: Notify,
    /// Those that wait stand in these, so that they go in as they came.
    lines: [tokio::sync::Mutex<()>; 2],
}

pub(crate) struct Turn<'a> {
    gate: &'a Gate,
    long: bool,
}

impl Gate {
    fn new() -> Self {
        Self {
            width: AtomicUsize::new(most()),
            inside: Mutex::default(),
            changed: Notify::new(),
            lines: Default::default(),
        }
    }

    async fn enter(&self, long: bool) -> Turn<'_> {
        let _place = self.lines[usize::from(long)].lock().await;
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            {
                let mut inside = self.inside.lock().unwrap_or_else(PoisonError::into_inner);
                let width = self.width.load(Ordering::Relaxed);
                if inside.all < width && !(long && inside.long >= (width / 2).max(1)) {
                    inside.all += 1;
                    inside.long += usize::from(long);
                    return Turn { gate: self, long };
                }
            }
            changed.await;
        }
    }

    fn widen(&self, width: usize) {
        if self.width.swap(width, Ordering::Relaxed) != width {
            self.changed.notify_waiters();
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut inside = self
            .gate
            .inside
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        inside.all -= 1;
        inside.long -= usize::from(self.long);
        drop(inside);
        self.gate.changed.notify_waiters();
    }
}

fn most() -> usize {
    std::thread::available_parallelism().map_or(LEAST, usize::from)
}

/// The share of the last ten seconds in which something waited, in percent.
#[derive(Clone, Copy, Default)]
struct Load {
    disk: f32,
    processor: f32,
}

fn some(text: &str) -> Option<f32> {
    text.strip_prefix("some avg10=")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Of the whole machine. Only Linux tells it.
async fn load() -> Load {
    let read = async |of: &str| {
        let text = tokio::fs::read_to_string(format!("/proc/pressure/{of}")).await;
        text.ok().and_then(|text| some(&text)).unwrap_or_default()
    };
    Load {
        disk: read("io").await,
        processor: read("cpu").await,
    }
}

/// One step at a time, so that Heya finds how much the machine carries. The
/// processor counts little: low priority gives way there by itself.
fn next(width: usize, most: usize, playing: bool, load: Load) -> usize {
    let least = LEAST.min(most);
    if playing {
        least
    } else if load.disk > 50.0 || load.processor > 85.0 {
        width.saturating_sub(1).max(least)
    } else if load.disk < 40.0 && load.processor < 75.0 {
        (width + 1).min(most)
    } else {
        width
    }
}

/// Whether a player reported within 30 seconds. Players report about every ten.
/// A session that somebody only left open does not count.
async fn playing(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM playback_sessions WHERE expires_at>now()
             AND last_observed_at>now()-interval '30 seconds')",
    )
    .fetch_one(pool)
    .await
}

/// Give way to playback and to a busy machine, and take the room back later.
/// Another program that plays shows only in the load.
pub(crate) async fn adapt(pool: &PgPool) -> Result<()> {
    let mut timer = tokio::time::interval(Duration::from_secs(3));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut before = false;
    loop {
        timer.tick().await;
        // Without an answer it stays as it was.
        let playing = playing(pool).await.unwrap_or(before);
        let width = GATE.width.load(Ordering::Relaxed);
        GATE.widen(next(width, most(), playing, load().await));
        if playing != before {
            tracing::info!(playing, "background work gives way to playback");
            before = playing;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    const SOON: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn long_work_leaves_a_turn_for_the_rest() {
        let gate = Gate::new();
        gate.width.store(LEAST, Ordering::Relaxed);
        let long = gate.enter(true).await;
        assert!(timeout(SOON, gate.enter(true)).await.is_err());
        let short = gate.enter(false).await;
        assert!(timeout(SOON, gate.enter(false)).await.is_err());
        drop(short);
        let short = timeout(SOON, gate.enter(false)).await.unwrap();
        // A wider gate lets those in that wait already.
        let (next, ()) = tokio::join!(timeout(SOON, gate.enter(false)), async {
            gate.widen(LEAST + 2);
        });
        drop((next.unwrap(), short, long));
        assert_eq!(*gate.inside.lock().unwrap(), Inside::default());
    }

    #[test]
    fn the_width_follows_playback_and_the_disks() {
        let calm = Load {
            disk: 5.0,
            processor: 20.0,
        };
        let busy = Load {
            disk: 70.0,
            processor: 20.0,
        };
        assert_eq!(next(12, 12, true, calm), LEAST);
        assert_eq!(next(12, 12, false, busy), 11);
        assert_eq!(next(LEAST, 12, false, busy), LEAST);
        assert_eq!(next(4, 12, false, calm), 5);
        assert_eq!(next(12, 12, false, calm), 12);
        // Between the two limits it stays, so that it does not swing.
        let between = Load {
            disk: 45.0,
            processor: 20.0,
        };
        assert_eq!(next(7, 12, false, between), 7);
        assert_eq!(next(1, 1, true, calm), 1);
    }

    #[test]
    fn reads_the_pressure() {
        let text = "some avg10=31.93 avg60=35.63 avg300=41.82 total=5\nfull avg10=5.07 avg60=4.81 avg300=5.56 total=2\n";
        assert_eq!(some(text), Some(31.93));
        assert_eq!(some(""), None);
    }

    /// The priority that a program started here says it has.
    async fn nice() -> i32 {
        let mut command = tool("sh");
        let done = command.args(["-c", "ps -o ni= -p $$"]).output().await;
        let said = String::from_utf8(done.unwrap().stdout).unwrap();
        said.trim().parse().unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_background_work_has_low_priority() {
        let normal = nice().await;
        // Where it ends differs: Linux stops at 19, macOS at 20.
        let low = job(nice()).await;
        assert!(low > normal, "{low} is not above {normal}");
        assert_eq!(job(when(false, nice())).await, normal);
    }

    #[tokio::test]
    async fn computes_at_either_priority() {
        assert_eq!(compute(|| 1).await.unwrap(), 1);
        assert_eq!(job(compute(|| 2)).await.unwrap(), 2);
        let broken = job(compute(|| -> u8 { panic!("on purpose") })).await;
        assert!(broken.is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_background_thread_does_not_lower_the_server() {
        // SAFETY: reads a number.
        let read = || unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let before = compute(read).await.unwrap();
        assert_eq!(job(compute(read)).await.unwrap(), (before + 10).min(19));
        assert_eq!(compute(read).await.unwrap(), before);
    }
}
