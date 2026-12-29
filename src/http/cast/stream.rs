//! One unbroken stream of songs for a device. FFmpeg reads each song, the mixer
//! of the app lays them together by the same rules, and FFmpeg packs the
//! result. The work stays a little ahead of what the device plays: a change
//! takes effect soon, nothing piles up, and a pause costs nothing.
use std::{
    collections::{HashMap, VecDeque},
    io,
    process::Stdio,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use axum::{
    body::{Body, Bytes},
    extract::Path,
    http::header,
    response::{IntoResponse, Response},
};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};
use heya_audio::{
    callback::{AudioCallbackState, SharedAtomics},
    crossfade::CrossfadeSettings,
    loudness, spectrum,
    types::{AudioCommand, DeckId, EngineState, SampleBatch, SeekRequest, TrackMeta},
};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdout, Command},
    sync::{mpsc, watch},
};
use tokio_util::sync::CancellationToken;

use crate::{
    http::{ApiError, client::hidden, files},
    library::{probe, volume::MediaInput},
    sonic::ends::Ends,
};

/// How much is made before the device plays it, in milliseconds. A weak network
/// may be away that long.
const AHEAD: u64 = 20_000;
/// As long as nobody knows what follows.
const UNDECIDED: u64 = 6_000;
/// The same near the end of a song, where the next one may begin under it.
const UNDECIDED_AT_END: u64 = 2_000;
const END: u64 = 60_000;
/// Frames that the mixer makes at once.
const BLOCK: usize = 1024;
/// Seconds of a song that wait decoded.
const DECODED: u64 = 10;
/// What stays in memory for a device that asks again.
const KEPT: usize = 12 << 20;
/// The chosen seconds of an overlap that stand for none, as in the app.
const NO_OVERLAP: f64 = 0.01;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A song as the mixer needs it.
#[derive(Clone)]
pub(super) struct Song {
    pub(super) file: files::LocalFile,
    /// Its key is new with each load.
    pub(super) meta: TrackMeta,
    pub(super) sample_rate: u32,
    pub(super) mono: bool,
    /// The seconds of the account's setting. 0 is MixRamp.
    pub(super) crossfade: f64,
}

/// The packed stream, which the device reads.
struct Flow {
    kept: Mutex<Kept>,
    news: watch::Sender<()>,
}

#[derive(Default)]
struct Kept {
    /// The place of the first part.
    from: u64,
    parts: VecDeque<Bytes>,
    size: usize,
    /// Whether it came to its own end.
    end: Option<bool>,
}

impl Flow {
    fn add(&self, bytes: Bytes) {
        let mut kept = lock(&self.kept);
        kept.size += bytes.len();
        kept.parts.push_back(bytes);
        while kept.size > KEPT
            && let Some(old) = kept.parts.pop_front()
        {
            kept.size -= old.len();
            kept.from += old.len() as u64;
        }
        drop(kept);
        self.news.send_replace(());
    }

    fn close(&self, whole: bool) {
        lock(&self.kept).end.get_or_insert(whole);
        self.news.send_replace(());
    }

    /// The bytes from this place on. The outer None: they are not there yet. The
    /// inner one: the stream has ended.
    fn at(&self, place: u64) -> Option<io::Result<Option<Bytes>>> {
        let kept = lock(&self.kept);
        let gone = || io::Error::other("this part of the stream is gone");
        let mut left = match place.checked_sub(kept.from) {
            Some(left) => left as usize,
            None => return Some(Err(gone())),
        };
        for part in &kept.parts {
            if left < part.len() {
                return Some(Ok(Some(part.slice(left..))));
            }
            left -= part.len();
        }
        kept.end
            .map(|whole| if whole { Ok(None) } else { Err(gone()) })
    }
}

/// The streams by the key in their address, which nobody can guess.
static FLOWS: LazyLock<Mutex<HashMap<String, Arc<Flow>>>> = LazyLock::new(Mutex::default);

pub(super) const PATH: &str = "/v1/players/streams/";

/// The stream with this name from its start, as it is made.
pub(super) fn read(
    name: &str,
) -> Option<impl futures_util::Stream<Item = io::Result<Bytes>> + Send + use<>> {
    let key = name.strip_suffix(".flac").unwrap_or(name);
    let flow = lock(&FLOWS).get(key).cloned()?;
    let news = flow.news.subscribe();
    Some(futures_util::stream::unfold(
        Some((flow, news, 0)),
        |state| async {
            let (flow, mut news, place) = state?;
            loop {
                news.borrow_and_update();
                match flow.at(place) {
                    Some(Ok(Some(bytes))) => {
                        let next = place + bytes.len() as u64;
                        return Some((Ok(bytes), Some((flow, news, next))));
                    }
                    Some(Ok(None)) => return None,
                    Some(Err(error)) => return Some((Err(error), None)),
                    None => news.changed().await.ok()?,
                }
            }
        },
    ))
}

pub async fn send(Path(name): Path<String>) -> Result<Response, ApiError> {
    let parts = read(&name).ok_or_else(hidden)?;
    let headers = [
        (header::CONTENT_TYPE, "audio/flac"),
        (header::CACHE_CONTROL, "private, no-store"),
    ];
    Ok((headers, Body::from_stream(parts)).into_response())
}

/// From here in the stream on, this song sounds from this place on.
#[derive(Clone, Copy)]
struct Mark {
    at: u64,
    key: u64,
    ms: u64,
}

/// The song at a place in the stream, and the place in the song.
fn song_at(line: &VecDeque<Mark>, place: u64) -> Option<(u64, u64)> {
    if let Some(mark) = line.iter().rev().find(|mark| mark.at <= place) {
        return Some((mark.key, mark.ms + place - mark.at));
    }
    let first = line.front()?;
    Some((first.key, first.ms.saturating_sub(first.at - place)))
}

/// Where the device is in the stream.
struct Heard {
    ms: u64,
    at: Instant,
    sounds: bool,
}

struct Mixer {
    atomics: Arc<SharedAtomics>,
    commands: Sender<AudioCommand>,
    rate: u32,
    line: Mutex<VecDeque<Mark>>,
    heard: Mutex<Heard>,
    /// The song that nothing follows.
    settled: AtomicU64,
    /// The seconds of an overlap, and whether to mix like a DJ.
    wish: Mutex<(f64, bool)>,
    stop: CancellationToken,
}

/// Dropped, it ends.
pub(super) struct Stream {
    key: String,
    flow: Arc<Flow>,
    mixer: Arc<Mixer>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.mixer.stop.cancel();
        self.flow.close(false);
        lock(&FLOWS).remove(&self.key);
    }
}

impl Stream {
    /// A stream that waits for its first song. It keeps the rate of that one,
    /// where the device takes it.
    pub(super) fn start(rate: u32, dj: bool) -> Result<Self> {
        let rate = if rate > 0 && rate.is_multiple_of(44_100) {
            44_100
        } else {
            48_000
        };
        let mut encoder = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-probesize", "32"])
            .args(["-f", "f32le", "-ar", &rate.to_string(), "-ac", "2"])
            .args(["-i", "pipe:0", "-map", "0:a", "-threads", "1", "-af"])
            .arg("aresample=osf=s16:dither_method=triangular")
            .args(["-c:a", "flac", "-compression_level", "5"])
            .args(["-flush_packets", "1", "-f", "flac", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut into = encoder.stdin.take().context("no way in")?;
        let mut out = encoder.stdout.take().context("no way out")?;
        let (commands, waiting) = unbounded();
        // Nobody reads these two: the atomics say all that counts here.
        let (events, _) = bounded(1);
        let (picture, _) = spectrum::channel();
        let atomics = Arc::new(SharedAtomics::new());
        let state = AudioCallbackState::new(waiting, events, picture, atomics.clone(), rate);
        let mixer = Arc::new(Mixer {
            atomics,
            commands,
            rate,
            line: Mutex::default(),
            heard: Mutex::new(Heard {
                ms: 0,
                at: Instant::now(),
                sounds: false,
            }),
            settled: AtomicU64::new(0),
            wish: Mutex::new((0.0, dj)),
            stop: CancellationToken::new(),
        });
        let (blocks, mut made) = mpsc::channel::<Vec<u8>>(8);
        let own = mixer.clone();
        std::thread::Builder::new()
            .name("heya-cast-mix".into())
            .spawn(move || own.run(state, &blocks))?;
        tokio::spawn(async move {
            while let Some(block) = made.recv().await {
                if into.write_all(&block).await.is_err() {
                    return;
                }
            }
        });
        let flow = Arc::new(Flow {
            kept: Mutex::default(),
            news: watch::channel(()).0,
        });
        let (own, stop) = (flow.clone(), mixer.stop.clone());
        tokio::spawn(async move {
            loop {
                let mut bytes = Vec::with_capacity(32 << 10);
                let read = tokio::select! {
                    () = stop.cancelled() => return,
                    read = out.read_buf(&mut bytes) => read,
                };
                if read.unwrap_or(0) == 0 {
                    let done = encoder.wait().await;
                    return own.close(done.is_ok_and(|status| status.success()));
                }
                own.add(bytes.into());
            }
        });
        let key = crate::account::token();
        lock(&FLOWS).insert(key.clone(), flow.clone());
        Ok(Self { key, flow, mixer })
    }

    /// Its address for the device, without the server.
    pub(super) fn path(&self) -> String {
        format!("{PATH}{}.flac", self.key)
    }

    /// Whether it came to its own end.
    pub(super) fn whole(&self) -> bool {
        lock(&self.flow.kept).end == Some(true)
    }

    /// The first song, from this place on. Its key in this stream.
    pub(super) async fn play(&self, pool: &PgPool, song: &Song, at: u64) -> Result<u64> {
        let _ = self.mixer.commands.send(AudioCommand::BeginPlay);
        self.mixer.load(pool, song, at, None).await
    }

    /// Load the song that follows, which gives its key in this stream.
    pub(super) fn queue(&self) -> Queue {
        let revision = self.mixer.atomics.preload_revision.load(Ordering::SeqCst);
        Queue(self.mixer.clone(), revision)
    }

    /// Whether the last song that was loaded sounds in the mix, and nobody has
    /// said what follows.
    pub(super) fn wants_more(&self, last: u64) -> bool {
        self.sounds(last)
            && self.mixer.atomics.pending_key.load(Ordering::SeqCst) == 0
            && self.mixer.settled.load(Ordering::SeqCst) != last
    }

    fn sounds(&self, key: u64) -> bool {
        self.mixer.atomics.active_key.load(Ordering::SeqCst) == key
    }

    /// Whether the mix has come to this song, or is past it. The device may be
    /// behind.
    pub(super) fn has(&self, key: u64) -> bool {
        self.sounds(key) || lock(&self.mixer.line).iter().any(|mark| mark.key == key)
    }

    /// Nothing follows this song, or that is open again.
    pub(super) fn settle(&self, last: Option<u64>) {
        let last = last.unwrap_or_default();
        self.mixer.settled.store(last, Ordering::SeqCst);
    }

    /// Forget the song that waits.
    pub(super) fn drop_next(&self) {
        let revision = &self.mixer.atomics.preload_revision;
        revision.fetch_add(1, Ordering::SeqCst);
        let _ = self.mixer.commands.send(AudioCommand::ClearPreload);
    }

    pub(super) fn mix_like_a_dj(&self, dj: bool) {
        lock(&self.mixer.wish).1 = dj;
        self.mixer.tell_wish();
    }

    /// Whether the mix is so near to the end of a song that what was measured
    /// meanwhile is needed now.
    pub(super) fn near_change(&self) -> bool {
        let clock = self.mixer.atomics.clock();
        clock.is_some_and(|(key, at, end)| key != 0 && end.saturating_sub(at) < 75_000)
    }

    /// What was measured after the song was loaded.
    pub(super) fn learn(&self, key: u64, ends: &Ends) {
        if let Some(ramp) = ends.ramp() {
            let ramp = AudioCommand::SetTrackRamp { key, ramp };
            let _ = self.mixer.commands.send(ramp);
        }
        if let Some(beats) = ends.mixing_beats() {
            let beats = AudioCommand::SetTrackBeats { key, beats };
            let _ = self.mixer.commands.send(beats);
        }
    }

    /// The device said where it is.
    pub(super) fn heard(&self, ms: u64, sounds: bool) {
        *lock(&self.mixer.heard) = Heard {
            ms,
            at: Instant::now(),
            sounds,
        };
    }

    /// The song that the device plays now, the place in it, and where in the
    /// stream it began.
    pub(super) fn now(&self) -> Option<(u64, u64, i64)> {
        let place = self.mixer.place();
        let (key, ms) = song_at(&lock(&self.mixer.line), place)?;
        Some((key, ms, place as i64 - ms as i64))
    }
}

/// The place after the song that sounds.
pub(super) struct Queue(Arc<Mixer>, u64);

impl Queue {
    pub(super) async fn load(self, pool: &PgPool, song: &Song) -> Result<u64> {
        self.0.load(pool, song, 0, Some(self.1)).await
    }
}

impl Mixer {
    /// Where the device is in the stream now.
    fn place(&self) -> u64 {
        let heard = lock(&self.heard);
        let moved = if heard.sounds {
            heard.at.elapsed().as_millis() as u64
        } else {
            0
        };
        heard.ms + moved
    }

    fn tell_wish(&self) {
        let (seconds, dj) = *lock(&self.wish);
        let fixed = if seconds > NO_OVERLAP { seconds } else { 0.0 };
        let settings = CrossfadeSettings {
            window_ms: (fixed.clamp(0.0, 12.0) * 1000.0) as u32,
            ramp: seconds == 0.0,
            dj,
            same_album: false,
        };
        let _ = self.commands.send(AudioCommand::UpdateCrossfade(settings));
    }

    /// Bring a song to the deck that is free. Without a revision it plays.
    async fn load(
        self: &Arc<Self>,
        pool: &PgPool,
        song: &Song,
        at: u64,
        revision: Option<u64>,
    ) -> Result<u64> {
        static KEYS: AtomicU64 = AtomicU64::new(1);
        let input = files::input(pool, &song.file).await;
        let input = input.map_err(|_| anyhow::anyhow!("the file cannot be read"))?;
        // The song before sounds on that deck until the overlap ends.
        while self.atomics.crossfading.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let deck = self.atomics.active_deck().other();
        let mut pipe = Pipe::open(&input, at, self.rate, song.mono)?;
        let mut first = pipe.read(self.rate).await?;
        input.reached()?;
        ensure!(!first.is_empty(), "no sound");
        heya_audio::deck::prepare_pcm_ring(&mut first, self.rate, DECODED);
        lock(&self.wish).0 = song.crossfade;
        self.tell_wish();
        let key = KEYS.fetch_add(1, Ordering::Relaxed);
        let load_id = self.atomics.load_id(deck).fetch_add(1, Ordering::SeqCst) + 1;
        let generation = self.atomics.generation(deck).fetch_add(1, Ordering::SeqCst) + 1;
        let (batches, ready) = bounded(8);
        let (seek, seeks) = bounded(4);
        let held = Arc::new(());
        let begins = at * u64::from(self.rate) / 1000;
        let feed = Feed {
            mixer: self.clone(),
            input,
            mono: song.mono,
            pipe,
            key,
            deck,
            load_id,
            generation,
            batches,
            seeks,
            held: Arc::downgrade(&held),
            made: begins + first.len() as u64 / 2,
        };
        tokio::spawn(feed.run());
        let _ = self.commands.send(AudioCommand::LoadDeck {
            deck,
            sample_rate: self.rate,
            channels: 2,
            norm_gain: loudness::replay_gain(song.meta.gain_db),
            load_id,
            generation,
            initial_samples: first,
            batches: ready,
            fully_decoded: false,
            seek_tx: Some(seek),
            held,
            offset_frames: begins,
            meta: TrackMeta {
                key,
                preload_revision: revision,
                ..song.meta.clone()
            },
        });
        if revision.is_none() {
            let begin = AudioCommand::TransitionToActive { user_skip: false };
            let _ = self.commands.send(begin);
        }
        Ok(key)
    }

    /// The thread of the mixer. It ends with the last song.
    fn run(&self, mut state: AudioCallbackState, out: &mpsc::Sender<Vec<u8>>) {
        let rest = |ms| std::thread::sleep(Duration::from_millis(ms));
        let mut block = [0.0; BLOCK * 2];
        let (mut frames, mut begun) = (0, false);
        while !self.stop.is_cancelled() {
            // Read before the commands, so that a song that came is not missed.
            let key = self.atomics.active_key.load(Ordering::SeqCst);
            let last = key != 0 && self.settled.load(Ordering::SeqCst) == key;
            state.poll_without_output();
            let waits = self.atomics.pending_key.load(Ordering::SeqCst) != 0;
            if begun && state.state() == EngineState::Stopped {
                if last && !waits {
                    return;
                }
                rest(10);
                continue;
            }
            let clock = self.atomics.clock().unwrap_or_default();
            let ahead = match clock.2.saturating_sub(clock.1) {
                _ if last || waits => AHEAD,
                left if left < END => UNDECIDED_AT_END,
                _ => UNDECIDED,
            };
            let at = frames * 1000 / u64::from(self.rate);
            if at >= self.place() + ahead {
                rest(50);
                continue;
            }
            if !ready(&state) {
                rest(3);
                continue;
            }
            state.process_callback(&mut block);
            begun = true;
            frames += BLOCK as u64;
            self.mark(frames * 1000 / u64::from(self.rate));
            let bytes = block.iter().flat_map(|sample| sample.to_le_bytes());
            if out.blocking_send(bytes.collect()).is_err() {
                return;
            }
        }
    }

    fn mark(&self, at: u64) {
        let Some((key, ms, _)) = self.atomics.clock().filter(|clock| clock.0 != 0) else {
            return;
        };
        let heard = self.place();
        let mut line = lock(&self.line);
        if line
            .back()
            .is_none_or(|last| last.key != key || at >= last.at + 500)
        {
            line.push_back(Mark { at, key, ms });
        }
        while line.get(1).is_some_and(|next| next.at + 60_000 < heard) {
            line.pop_front();
        }
    }
}

/// Whether both decks have what the next block may need. The mixer would fill
/// a hole with silence.
fn ready(state: &AudioCallbackState) -> bool {
    let decks = &state.deck_mgr;
    decks.active_deck().loaded
        && [decks.active_deck(), decks.pending_deck()]
            .into_iter()
            .filter(|deck| deck.loaded)
            .all(|deck| deck.fully_decoded || deck.renderable(1.0) >= BLOCK * 2)
}

/// A song as FFmpeg reads it: two channels at the rate of the stream.
struct Pipe {
    _reader: Child,
    out: ChildStdout,
}

impl Pipe {
    fn open(input: &MediaInput, at: u64, rate: u32, mono: bool) -> Result<Self> {
        // FFmpeg would make a mono song 3 dB quieter than the app does.
        let both = if mono {
            "pan=stereo|c0=c0|c1=c0"
        } else {
            "anull"
        };
        let mut reader = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-threads", "1"])
            .args(["-protocol_whitelist", input.protocols()])
            .args(["-format_whitelist", probe::FORMATS])
            .args(["-ss", &format!("{:.3}", at as f64 / 1000.0), "-i"])
            .arg(input)
            .args(["-map", "0:a:0", "-vn", "-af", both, "-ac", "2"])
            .args(["-ar", &rate.to_string(), "-f", "f32le", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let out = reader.stdout.take().context("no way out")?;
        Ok(Self {
            _reader: reader,
            out,
        })
    }

    /// About a quarter of a second. Nothing at the end.
    async fn read(&mut self, rate: u32) -> io::Result<Vec<f32>> {
        let mut bytes = vec![0; rate as usize / 4 * 8];
        let mut length = 0;
        while length < bytes.len() {
            match self.out.read(&mut bytes[length..]).await? {
                0 => break,
                more => length += more,
            }
        }
        // Whole frames only.
        let samples = bytes[..length / 8 * 8].as_chunks::<4>().0;
        Ok(samples.iter().map(|&s| f32::from_le_bytes(s)).collect())
    }
}

/// Fills a deck with its song, as far ahead as it needs.
struct Feed {
    mixer: Arc<Mixer>,
    input: MediaInput,
    mono: bool,
    pipe: Pipe,
    key: u64,
    deck: DeckId,
    load_id: u64,
    generation: u64,
    batches: Sender<SampleBatch>,
    seeks: Receiver<SeekRequest>,
    held: Weak<()>,
    /// Frames of the song up to here.
    made: u64,
}

impl Feed {
    async fn run(mut self) {
        let atomics = self.mixer.atomics.clone();
        let rate = u64::from(self.mixer.rate);
        let (mut done, mut waiting) = (false, None);
        loop {
            let current = atomics.load_id(self.deck).load(Ordering::SeqCst) == self.load_id;
            if !current || self.held.strong_count() == 0 || self.mixer.stop.is_cancelled() {
                return;
            }
            if let Some(seek) = self.seeks.try_iter().last() {
                self.generation = seek.generation;
                self.made = seek.position_ms * rate / 1000;
                (done, waiting) = (false, None);
                match Pipe::open(&self.input, seek.position_ms, self.mixer.rate, self.mono) {
                    Ok(pipe) => self.pipe = pipe,
                    Err(_) => done = true,
                }
            }
            if let Some(batch) = waiting.take() {
                match self.batches.try_send(batch) {
                    Ok(()) => {}
                    Err(TrySendError::Full(batch)) => {
                        waiting = Some(batch);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(TrySendError::Disconnected(_)) => return,
                }
                continue;
            }
            let playhead = atomics.playhead(self.deck).load(Ordering::Acquire);
            if done || self.made > playhead + rate * DECODED {
                tokio::time::sleep(Duration::from_millis(30)).await;
                continue;
            }
            // A file that breaks off ends there, and the next song follows.
            let samples = self.pipe.read(self.mixer.rate).await.unwrap_or_default();
            self.made += samples.len() as u64 / 2;
            done = samples.is_empty();
            waiting = Some(SampleBatch {
                key: self.key,
                generation: self.generation,
                samples,
                fully_decoded: done,
                error: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_in_the_stream_names_the_song() {
        let mark = |at, key, ms| Mark { at, key, ms };
        // A song from its tenth second on, then one that begins under it.
        let line = VecDeque::from([mark(20, 1, 10_020), mark(520, 1, 10_520), mark(900, 2, 40)]);
        assert_eq!(song_at(&line, 0), Some((1, 10_000)));
        assert_eq!(song_at(&line, 600), Some((1, 10_600)));
        assert_eq!(song_at(&line, 1_000), Some((2, 140)));
        assert_eq!(song_at(&VecDeque::new(), 5), None);
    }

    #[test]
    fn a_device_reads_what_is_kept_up_to_the_end() {
        let flow = Flow {
            kept: Mutex::default(),
            news: watch::channel(()).0,
        };
        flow.add(Bytes::from_static(b"abc"));
        flow.add(Bytes::from_static(b"def"));
        assert_eq!(flow.at(4).unwrap().unwrap().unwrap(), "ef");
        assert!(flow.at(6).is_none());
        flow.close(true);
        assert!(flow.at(6).unwrap().unwrap().is_none());
        // Whoever comes too late does not get a piece from the middle.
        flow.add(Bytes::from(vec![0; KEPT]));
        assert!(flow.at(0).unwrap().is_err());
    }
}
