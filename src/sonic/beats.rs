//! The beats at both ends of a song, so that a player can lay the next one over
//! it as a DJ does. What finds them is shared with the client.
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{PgConnection, PgPool, Row};
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) use heya_audio::beats::{Beats, End, SHORTEST_MS, Sound, VERSION, WINDOW, loud, read};

/// The tempo of a song, from its rows in `song_beats`, `file_tempo` and
/// `sonic_analysis`, which may all be missing. Steady beats are right more often
/// than a tag, which often counts them twice as fast. The analysis comes last:
/// it can say half or two thirds.
macro_rules! tempo {
    ($beats:literal, $tag:literal, $analysis:literal) => {
        concat!(
            "coalesce(CASE WHEN num_nonnulls(",
            $beats,
            ".start_beat_ms,",
            $beats,
            ".end_beat_ms)>0 THEN ",
            $beats,
            ".tempo_bpm END,",
            $tag,
            ".bpm::real,",
            $beats,
            ".tempo_bpm,",
            $analysis,
            ".tempo_bpm)"
        )
    };
}
pub(crate) use tempo;

pub(super) async fn save(found: &Beats, conn: &mut PgConnection, file: Uuid) -> sqlx::Result<()> {
    let (start, end) = (found.start.as_ref(), found.end.as_ref());
    sqlx::query(
        "INSERT INTO song_beats(file_id,version,tempo_bpm,
             start_beat_ms,start_bar_ms,start_from_ms,start_low,start_all,
             end_beat_ms,end_bar_ms,end_to_ms,end_low,end_all)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) ON CONFLICT(file_id) DO UPDATE SET
             version=excluded.version,tempo_bpm=excluded.tempo_bpm,measured_at=now(),
             start_beat_ms=excluded.start_beat_ms,start_bar_ms=excluded.start_bar_ms,
             start_from_ms=excluded.start_from_ms,
             start_low=excluded.start_low,start_all=excluded.start_all,
             end_beat_ms=excluded.end_beat_ms,end_bar_ms=excluded.end_bar_ms,
             end_to_ms=excluded.end_to_ms,
             end_low=excluded.end_low,end_all=excluded.end_all",
    )
    .bind(file)
    .bind(VERSION)
    .bind(found.tempo_bpm)
    .bind(start.map(|side| side.beat_ms))
    .bind(start.map(|side| side.bar_ms))
    .bind(start.map(|side| side.loud_ms))
    .bind(start.map(|side| &side.low[..]))
    .bind(start.map(|side| &side.all[..]))
    .bind(end.map(|side| side.beat_ms))
    .bind(end.map(|side| side.bar_ms))
    .bind(end.map(|side| side.loud_ms))
    .bind(end.map(|side| &side.low[..]))
    .bind(end.map(|side| &side.all[..]))
    .execute(conn)
    .await?;
    Ok(())
}

/// The steady beats at both ends of a song, to lay the next one over it. A side
/// without a steady beat is left out. All times are milliseconds from the first
/// sample.
#[derive(Clone, Debug, Serialize, JsonSchema)]
#[schemars(rename = "SongBeats")]
pub(crate) struct Known {
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<Side>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<Side>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[schemars(rename = "SongBeatsSide")]
struct Side {
    /// The time between two beats.
    beat_ms: f64,
    /// Where the first whole bar begins. The others follow every four beats.
    bar_ms: f64,
    /// The loudness of the bass in each bar, 0 to 255: half of it, less 70, is
    /// the level in dB.
    low: Vec<u8>,
    /// The same for all of the sound.
    all: Vec<u8>,
    /// The first moment that is loud enough for a mix, or the last one.
    loud_ms: i32,
}

impl Known {
    pub(super) fn for_mixing(&self) -> Beats {
        let end = |side: &Option<Side>| {
            side.as_ref().map(|side| End {
                beat_ms: side.beat_ms,
                bar_ms: side.bar_ms,
                low: side.low.clone(),
                all: side.all.clone(),
                loud_ms: side.loud_ms,
            })
        };
        Beats {
            tempo_bpm: None,
            start: end(&self.start),
            end: end(&self.end),
        }
    }
}

/// What is known of these files. The caller has checked who may play them.
pub(crate) async fn known(pool: &PgPool, files: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Known>> {
    let rows = sqlx::query(
        "SELECT file_id,start_beat_ms,start_bar_ms,start_low,start_all,start_from_ms,
                end_beat_ms,end_bar_ms,end_low,end_all,end_to_ms
         FROM song_beats WHERE file_id=ANY($1)
           AND (start_beat_ms IS NOT NULL OR end_beat_ms IS NOT NULL)",
    )
    .bind(files)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            // One side is five columns, all of them or none.
            let side = |at: usize| -> sqlx::Result<Option<Side>> {
                let Some(beat_ms) = row.try_get(at)? else {
                    return Ok(None);
                };
                Ok(Some(Side {
                    beat_ms,
                    bar_ms: row.try_get(at + 1)?,
                    low: row.try_get(at + 2)?,
                    all: row.try_get(at + 3)?,
                    loud_ms: row.try_get(at + 4)?,
                }))
            };
            let known = Known {
                start: side(1)?,
                end: side(6)?,
            };
            Ok((row.try_get(0)?, known))
        })
        .collect()
}
