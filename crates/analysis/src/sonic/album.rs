//! Album loudness: EBU R128 integrated loudness over all songs of an album
//! together, so quiet and loud songs keep their proportion. Each song keeps a
//! histogram of its 400 ms gating blocks, so no file is decoded again.
//!
//! Gating does not depend on the order of the blocks. The sum of the song
//! histograms therefore equals one measurement of the album in playing order,
//! apart from the blocks that would span two songs.
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

/// The absolute gate of EBU R128.
const FLOOR: f64 = -70.0;
const STEP: f64 = 0.1;
const BINS: usize = 800;

/// `[first bin, count, count, …]`, with bins of 0.1 LU above the absolute gate.
/// Silence gives an empty array.
pub(super) fn histogram(blocks: &[f64]) -> Vec<i32> {
    let mut bins = [0i32; BINS];
    for block in blocks {
        if block.is_finite() && *block > FLOOR {
            bins[(((block - FLOOR) / STEP) as usize).min(BINS - 1)] += 1;
        }
    }
    let Some(first) = bins.iter().position(|count| *count > 0) else {
        return Vec::new();
    };
    let last = bins.iter().rposition(|count| *count > 0).unwrap_or(first);
    std::iter::once(first as i32)
        .chain(bins[first..=last].iter().copied())
        .collect()
}

/// Integrated loudness of all blocks in the histograms: the mean energy above
/// the absolute gate sets a second gate 10 LU below it.
pub(super) fn integrated<'a>(histograms: impl IntoIterator<Item = &'a [i32]>) -> Option<f64> {
    let mut bins = [0u64; BINS];
    for histogram in histograms {
        let Some((&first, counts)) = histogram.split_first() else {
            continue;
        };
        for (bin, &count) in bins.iter_mut().skip(first.max(0) as usize).zip(counts) {
            *bin += count.max(0) as u64;
        }
    }
    let level = |bin: usize| FLOOR + (bin as f64 + 0.5) * STEP;
    let mean = |gate: f64| {
        let (mut energy, mut blocks) = (0.0, 0u64);
        for (bin, &count) in bins.iter().enumerate() {
            if count > 0 && level(bin) > gate {
                energy += count as f64 * 10f64.powf((level(bin) + 0.691) / 10.0);
                blocks += count;
            }
        }
        (blocks > 0).then(|| -0.691 + 10.0 * (energy / blocks as f64).log10())
    };
    mean(mean(FLOOR)? - 10.0)
}

/// The file that a song plays.
macro_rules! played {
    ($song:literal) => {
        concat!(
            "SELECT f.id, f.content_stamp FROM entity_files s
             JOIN library_files f ON f.id = s.file_id
             WHERE s.entity_id = ",
            $song,
            ".id AND f.class = 'primary' AND f.status = 'ok'
             ORDER BY s.part_number, f.id LIMIT 1"
        )
    };
}

/// The songs of an album and the file that each one plays.
macro_rules! members {
    () => {
        concat!(
            "SELECT t.parent_id AS album, f.id AS file_id, f.content_stamp AS stamp
             FROM entities t JOIN libraries l ON l.id = t.library_id AND l.kind = 'music'
                 AND l.removed_at IS NULL
             CROSS JOIN LATERAL (",
            played!("t"),
            ") f
             WHERE t.kind = 'track' AND t.available AND t.parent_id IS NOT NULL"
        )
    };
}

/// Changes whenever a file of the album is added, removed or replaced.
macro_rules! key {
    () => {
        "md5(string_agg(m.file_id::text || ':' || coalesce(m.stamp, ''), ',' ORDER BY m.file_id))"
    };
}

/// Albums whose songs are all measured and whose stored value is out of date.
/// A song that cannot be measured does not hold its album back.
macro_rules! stale {
    ($narrow:expr) => {
        concat!(
            "WITH failed AS MATERIALIZED (
                SELECT args->>'item_id' AS file_id FROM river_job
                WHERE kind = 'track_loudness' AND state = 'discarded'
            ), m AS (",
            members!(),
            $narrow,
            ")
            SELECT a.id, ",
            key!(),
            ", array_agg(m.file_id) FROM m
            JOIN entity_specs a ON a.kind='album' AND a.id = m.album
            LEFT JOIN sonic_analysis p ON p.file_id = m.file_id AND p.loudness_blocks IS NOT NULL
            GROUP BY a.id
            HAVING count(p.file_id) > 0
               AND count(*) FILTER (WHERE p.file_id IS NULL
                       AND m.file_id::text NOT IN (SELECT file_id FROM failed)) = 0
               AND a.loudness_key IS DISTINCT FROM ",
            key!(),
            " LIMIT 500"
        )
    };
}

type Stale = (Uuid, String, Vec<Uuid>);

async fn store(pool: &PgPool, (album, key, files): Stale) -> Result<()> {
    let songs: Vec<(Vec<i32>, Option<f32>)> = sqlx::query_as(
        "SELECT loudness_blocks, true_peak_dbtp FROM sonic_analysis
         WHERE file_id = ANY($1) AND loudness_blocks IS NOT NULL",
    )
    .bind(files)
    .fetch_all(pool)
    .await?;
    let loudness = integrated(songs.iter().map(|song| song.0.as_slice()));
    let peak = songs.iter().filter_map(|song| song.1).reduce(f32::max);
    sqlx::query(
        "UPDATE entity_specs SET loudness_lufs = $2, true_peak_dbtp = $3, loudness_key = $4
         WHERE kind='album' AND id = $1",
    )
    .bind(album)
    .bind(loudness.map(|value| value as f32))
    .bind(peak)
    .bind(key)
    .execute(pool)
    .await?;
    Ok(())
}

/// Bring albums up to date from the stored song measurements. Reads no media.
pub async fn sweep(pool: &PgPool) -> Result<usize> {
    let round = crate::rounds::begin(pool, "album_loudness", 1).await?;
    // A song that was given up no longer holds its album back.
    let given_up: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.entity_id FROM river_job j
         JOIN entity_files s ON s.file_id=(j.args->>'item_id')::uuid
         WHERE j.kind='track_loudness' AND j.state='discarded' AND j.finalized_at>=$1",
    )
    .bind(round.since)
    .fetch_all(pool)
    .await?;
    let albums: Vec<Stale> = sqlx::query_as(stale!(
        " AND t.parent_id = ANY(ARRAY(SELECT x.parent_id FROM entities x
              WHERE x.id = ANY($1) AND x.kind = 'track'))"
    ))
    .bind([round.songs.as_slice(), &given_up].concat())
    .fetch_all(pool)
    .await?;
    let count = albums.len();
    for album in albums {
        store(pool, album).await?;
    }
    // A full batch can have left albums behind.
    if count < 500 {
        round.finish(pool).await?;
    }
    Ok(count)
}

/// The same for the album of one newly measured file.
pub(super) async fn refresh(pool: &PgPool, file: Uuid) -> Result<()> {
    let albums: Vec<Stale> = sqlx::query_as(stale!(
        " AND t.parent_id = (SELECT x.parent_id FROM entity_files s
              JOIN entities x ON x.id = s.entity_id AND x.kind = 'track'
              WHERE s.file_id = $1 LIMIT 1)"
    ))
    .bind(file)
    .fetch_all(pool)
    .await?;
    for album in albums {
        store(pool, album).await?;
    }
    Ok(())
}

/// The album level of the song in this file, if it still describes the album.
pub async fn level_for_file(pool: &PgPool, file: Uuid) -> sqlx::Result<Option<super::Mix>> {
    Ok(level_for_files(pool, &[file]).await?.remove(&file))
}

/// The level of the album that holds each of these files, where one is known.
pub async fn level_for_files(
    pool: &PgPool,
    files: &[Uuid],
) -> sqlx::Result<std::collections::HashMap<Uuid, super::Mix>> {
    let rows: Vec<(Uuid, Option<f32>, Option<f32>)> = sqlx::query_as(concat!(
        "SELECT DISTINCT ON (s.file_id) s.file_id, a.loudness_lufs, a.true_peak_dbtp
         FROM entity_files s
         JOIN entities x ON x.id = s.entity_id AND x.kind = 'track'
         JOIN entity_specs a ON a.kind='album' AND a.id = x.parent_id
         WHERE s.file_id = ANY($1) AND a.loudness_key = (SELECT ",
        key!(),
        " FROM (",
        members!(),
        " AND t.parent_id = a.id) m) ORDER BY s.file_id"
    ))
    .bind(files)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(file, loudness, peak)| Some((file, super::Mix::from_levels(loudness, peak)?)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn album_keeps_the_proportion_of_its_songs() {
        let loud = histogram(&[-10.0; 100]);
        let quiet = histogram(&[-16.0; 100]);
        let level = integrated([loud.as_slice(), quiet.as_slice()]).unwrap();
        let expected = 10.0 * ((10f64.powf(-1.0) + 10f64.powf(-1.6)) / 2.0).log10();
        assert!((level - expected).abs() < 0.1);
        assert_eq!(integrated([histogram(&[-80.0]).as_slice()]), None);
    }

    #[test]
    fn a_silent_passage_falls_below_the_gate() {
        let song = histogram(&[[-10.0; 90].as_slice(), [-50.0; 10].as_slice()].concat());
        assert!((integrated([song.as_slice()]).unwrap() + 10.0).abs() < 0.1);
    }
}
