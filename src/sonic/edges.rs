//! How a song begins and ends, so that a player can let the next one begin while
//! it fades (MixRamp). The client works out the overlap from the two curves and
//! measures songs without a value in the same way.
use ebur128::EbuR128;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

/// A new measurement gets a new number, and then every song is measured again.
pub(crate) const VERSION: i16 = 1;
/// Points of a curve in a second, and the length of one.
pub(super) const RATE: usize = 10;
const STEP_MS: usize = 1000 / RATE;
/// Points at each end: a minute.
const SPAN: usize = 60 * RATE;
/// The loudness that a byte of zero stands for, in LUFS, and bytes for each LU.
const FLOOR: f32 = -70.0;
const PARTS: f32 = 2.0;
/// Samples below -60 dBFS are silence.
const SILENT: f32 = 0.001;

/// Follows the sound of a song from its first sample.
#[derive(Default)]
pub(super) struct Follower {
    levels: Vec<u8>,
    frames: usize,
    /// The first frame with sound, and the one after the last.
    sound: Option<(usize, usize)>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Edges {
    pub(super) length_ms: i32,
    pub(crate) sound_ms: Option<(i32, i32)>,
    fade_in_end_ms: Option<i32>,
    fade_out_start_ms: Option<i32>,
    opening: Vec<u8>,
    ending: Vec<u8>,
    ending_start_ms: i32,
}

fn byte(level: f64) -> u8 {
    // Silence has the level minus infinity.
    ((level as f32 - FLOOR) * PARTS).round().clamp(0.0, 255.0) as u8
}

impl Follower {
    /// The frames from here to the end of the present tenth of a second.
    pub(super) fn left(&self, rate: u32) -> usize {
        let step = (rate as usize / RATE).max(1);
        step - self.frames % step
    }

    /// Frames that `meter` has just taken: at most [`Self::left`] of them.
    pub(super) fn add(&mut self, samples: &[f32], channels: usize, rate: u32, meter: &EbuR128) {
        let step = (rate as usize / RATE).max(1);
        let loud = |sample: &f32| sample.abs() > SILENT;
        if let Some(first) = samples.iter().position(loud) {
            let last = samples.iter().rposition(loud).unwrap_or(first);
            let start = self.sound.map_or(self.frames + first / channels, |s| s.0);
            self.sound = Some((start, self.frames + last / channels + 1));
        }
        self.frames += samples.len() / channels;
        if self.frames.is_multiple_of(step) {
            let level = meter.loudness_window(STEP_MS as u32);
            self.levels.push(byte(level.unwrap_or(f64::NEG_INFINITY)));
        }
    }

    pub(super) fn edges(&self, rate: u32) -> Edges {
        let ms = |frame: usize| (frame as u64 * 1000 / u64::from(rate.max(1))) as i32;
        let of = |point: usize| (point * STEP_MS) as i32;
        let sound_ms = self.sound.map(|(start, end)| (ms(start), ms(end)));
        let points = self.levels.len();
        let from = points.saturating_sub(SPAN);
        let (mut fade_in_end_ms, mut fade_out_start_ms) = (None, None);
        if let Some((start, end)) = sound_ms {
            // Silence around the sound is no part of a fade.
            let first = (start as usize / STEP_MS).min(points);
            let last = (end as usize).div_ceil(STEP_MS).min(points);
            let mut opening = self.levels[first..last.min(first + SPAN)].to_vec();
            opening.reverse();
            fade_in_end_ms = fade(&opening).map(|n| of(first + n).clamp(start, end));
            let begin = last.saturating_sub(SPAN).max(first);
            fade_out_start_ms =
                fade(&self.levels[begin..last]).map(|n| of(last - n).clamp(start, end));
        }
        Edges {
            length_ms: ms(self.frames),
            sound_ms,
            fade_in_end_ms,
            fade_out_start_ms,
            opening: self.levels[..points.min(SPAN)].to_vec(),
            ending: self.levels[from..].to_vec(),
            ending_start_ms: of(from),
        }
    }
}

/// The points of a fade at the end of a curve, if it has one: at least two
/// seconds that fall evenly by 15 LU or more. A last chord that dies away does
/// so too. A quiet last part does not, because it falls once and stays there.
fn fade(levels: &[u8]) -> Option<usize> {
    const SHORTEST: usize = 2 * RATE;
    let mut heard: Vec<u8> = levels.iter().copied().filter(|l| *l > 0).collect();
    if heard.len() < SHORTEST {
        return None;
    }
    heard.sort_unstable();
    let body = f32::from(heard[(heard.len() - 1) * 4 / 5]) / PARTS;
    // Over about a second, so that single beats do not count.
    let smooth: Vec<f32> = (0..levels.len())
        .map(|i| {
            let near = &levels[i.saturating_sub(5)..(i + 6).min(levels.len())];
            let power = near
                .iter()
                .map(|l| 10_f32.powf(f32::from(*l) / PARTS / 10.0))
                .sum::<f32>();
            10.0 * (power / near.len() as f32).log10()
        })
        .collect();
    let start = smooth.iter().rposition(|level| *level >= body - 3.0)?;
    let tail = &smooth[start..];
    if tail.len() < SHORTEST || tail[tail.len() - 1] > body - 15.0 {
        return None;
    }
    // How well one straight line describes it.
    let n = tail.len() as f32;
    let (x, y) = ((n - 1.0) / 2.0, tail.iter().sum::<f32>() / n);
    let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
    for (i, level) in tail.iter().enumerate() {
        let (dx, dy) = (i as f32 - x, level - y);
        xy += dx * dy;
        xx += dx * dx;
        yy += dy * dy;
    }
    (xy < 0.0 && xy * xy >= 0.85 * xx * yy).then_some(tail.len())
}

impl Edges {
    /// The first part of a song and its last one, which begins at `from_ms`. None
    /// when they do not show both ends.
    pub(super) fn joined(self, last: Self, from_ms: i32) -> Option<Self> {
        // The filter and the decoder settle after the jump into the file.
        const SETTLE: usize = 2;
        let (start, _) = self.sound_ms?;
        let (_, end) = last.sound_ms?;
        if self.opening.len() < SPAN || last.length_ms < ((SPAN + SETTLE) * STEP_MS) as i32 {
            return None;
        }
        Some(Self {
            length_ms: from_ms + last.length_ms,
            sound_ms: Some((start, from_ms + end)),
            fade_in_end_ms: self.fade_in_end_ms,
            fade_out_start_ms: last.fade_out_start_ms.map(|at| from_ms + at),
            opening: self.opening,
            ending: last.ending,
            ending_start_ms: from_ms + last.ending_start_ms,
        })
    }

    /// The first and the last moment that is loud enough for a mix.
    pub(super) fn loud(&self) -> Option<(i32, i32)> {
        super::beats::loud(&self.opening, &self.ending, self.ending_start_ms)
    }

    pub(super) async fn save(&self, conn: &mut PgConnection, file_id: Uuid) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO song_edges(file_id,version,length_ms,sound_start_ms,sound_end_ms,
                 fade_in_end_ms,fade_out_start_ms,opening,ending,ending_start_ms)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(file_id) DO UPDATE SET
                 version=excluded.version,length_ms=excluded.length_ms,
                 sound_start_ms=excluded.sound_start_ms,sound_end_ms=excluded.sound_end_ms,
                 fade_in_end_ms=excluded.fade_in_end_ms,
                 fade_out_start_ms=excluded.fade_out_start_ms,
                 opening=excluded.opening,ending=excluded.ending,
                 ending_start_ms=excluded.ending_start_ms",
        )
        .bind(file_id)
        .bind(VERSION)
        .bind(self.length_ms)
        .bind(self.sound_ms.map(|sound| sound.0))
        .bind(self.sound_ms.map(|sound| sound.1))
        .bind(self.fade_in_end_ms)
        .bind(self.fade_out_start_ms)
        .bind(&self.opening)
        .bind(&self.ending)
        .bind(self.ending_start_ms)
        .execute(conn)
        .await?;
        Ok(())
    }
}

/// How a song begins and ends, to mix it into the next one. All times are
/// milliseconds from its first sample.
#[derive(Clone, Debug, Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "SongEdges")]
pub(crate) struct Known {
    #[serde(skip)]
    file_id: Uuid,
    /// The length of the sound itself.
    length_ms: i32,
    /// The first and the last sound above -60 dBFS. NULL for silence.
    sound_start_ms: Option<i32>,
    sound_end_ms: Option<i32>,
    /// Where the recording has faded in, and where it begins to fade out. NULL
    /// when it does not fade.
    fade_in_end_ms: Option<i32>,
    fade_out_start_ms: Option<i32>,
    /// The loudness of each tenth of a second of the first minute, 0 to 255:
    /// half of it, less 70, is the level in LUFS. 0 is silence.
    opening: Vec<u8>,
    /// The same for the last minute.
    ending: Vec<u8>,
    /// Where `ending` begins.
    ending_start_ms: i32,
}

impl Known {
    pub(super) fn for_mixing(&self) -> heya_audio::ramp::Edges {
        let time = |ms: i32| u32::try_from(ms).unwrap_or_default();
        let levels = |curve: &[u8]| {
            let curve: Vec<u32> = curve.iter().map(|&level| level.into()).collect();
            heya_audio::ramp::Edges::levels(&curve)
        };
        heya_audio::ramp::Edges {
            opening: levels(&self.opening),
            ending: levels(&self.ending),
            ending_start_ms: time(self.ending_start_ms),
            sound_start_ms: self.sound_start_ms.map(time),
            sound_end_ms: self.sound_end_ms.map(time),
            fade_out_start_ms: self.fade_out_start_ms.map(time),
        }
    }
}

/// What is known of these files. The caller has checked who may play them.
pub(crate) async fn known(pool: &PgPool, files: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Known>> {
    let rows: Vec<Known> = sqlx::query_as(
        "SELECT file_id,length_ms,sound_start_ms,sound_end_ms,fade_in_end_ms,fade_out_start_ms,
                opening,ending,ending_start_ms
         FROM song_edges WHERE file_id=ANY($1)",
    )
    .bind(files)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.file_id, row)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ebur128::Mode;

    const HZ: u32 = 8000;

    /// A tone whose strength follows `gain`, by the second.
    fn follow(seconds: usize, gain: impl Fn(f32) -> f32) -> Edges {
        let mut meter = EbuR128::new(1, HZ, Mode::M).unwrap();
        let mut follower = Follower::default();
        let sound: Vec<f32> = (0..seconds * HZ as usize + 37)
            .map(|i| gain(i as f32 / HZ as f32) * (i as f32 * 0.785).sin() * 0.5)
            .collect();
        let mut rest = &sound[..];
        while !rest.is_empty() {
            let (now, later) = rest.split_at(follower.left(HZ).min(rest.len()));
            meter.add_frames_f32(now).unwrap();
            follower.add(now, 1, HZ, &meter);
            rest = later;
        }
        follower.edges(HZ)
    }

    fn near(value: Option<i32>, wanted: i32, by: i32) -> bool {
        value.is_some_and(|value| (value - wanted).abs() <= by)
    }

    #[test]
    fn a_fade_and_the_silence_around_it_are_found() {
        // Two seconds of silence, then a fade out from 80 to 90 and silence.
        let found = follow(100, |at| match at {
            ..2.0 => 0.0,
            2.0..80.0 => 1.0,
            80.0..90.0 => 10_f32.powf(-(at - 80.0) * 2.5 / 10.0),
            _ => 0.0,
        });
        assert_eq!(found.length_ms, 100_004);
        let (start, end) = found.sound_ms.unwrap();
        assert!(
            (start - 2000).abs() < 5 && (end - 90_000).abs() < 5,
            "{found:?}"
        );
        assert!(near(found.fade_out_start_ms, 80_600, 900), "{found:?}");
        assert_eq!(found.fade_in_end_ms, None);
        assert_eq!((found.opening.len(), found.ending.len()), (600, 600));
        assert_eq!(found.ending_start_ms, 40_000);
        assert_eq!((found.opening[10], found.ending[590]), (0, 0));
    }

    #[test]
    fn a_hard_end_and_a_quiet_last_part_are_no_fade() {
        let hard = follow(30, |_| 1.0);
        assert_eq!((hard.fade_in_end_ms, hard.fade_out_start_ms), (None, None));
        assert_eq!(hard.opening, hard.ending);
        assert_eq!((hard.opening.len(), hard.ending_start_ms), (300, 0));
        let quiet = follow(60, |at| if at < 40.0 { 1.0 } else { 0.05 });
        assert_eq!(quiet.fade_out_start_ms, None, "{quiet:?}");
        let rising = follow(60, |at| 10_f32.powf((at.min(8.0) - 8.0) * 4.0 / 20.0));
        assert!(near(rising.fade_in_end_ms, 7300, 900), "{rising:?}");
    }

    #[test]
    fn silence_has_no_sound() {
        let found = follow(5, |_| 0.0);
        assert_eq!((found.sound_ms, found.fade_out_start_ms), (None, None));
        assert!(found.opening.iter().all(|level| *level == 0));
    }
}
