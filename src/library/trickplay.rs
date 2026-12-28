//! Ready-made seek-bar pictures beside a video, in the form of Jellyfin:
//! `<name>.trickplay/320 - 10x10/0.jpg`, each file a sheet of many pictures.
//! Neither the folder nor the files tell the time between two pictures, so it
//! is worked out from the length of the video and checked.
use std::{collections::BTreeMap, fs, io::Cursor, path::Path};

use anyhow::{Context, Result, ensure};
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::volume::{self, Purpose};

/// What Heya makes itself: the defaults of Jellyfin, which assumes the seconds
/// of its own settings for every set that it finds.
pub(crate) const SECONDS: u32 = 10;
pub(crate) const WIDTH: u32 = 320;
pub(crate) const GRID: u32 = 10;

const MAX_SHEET: u64 = 32 << 20;
/// Seconds between two pictures that programs use, the usual one first.
const INTERVALS: [u32; 8] = [10, 5, 15, 20, 30, 2, 1, 60];

/// The pictures of one video that may be shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sheets {
    /// The library path that holds the sheets. `None`: Heya's own folder.
    path_id: Option<Uuid>,
    grid: Grid,
    interval_ms: u32,
    pictures: u32,
    /// Path and stamp of each sheet, in order.
    files: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Grid {
    width: u32,
    columns: u32,
    rows: u32,
}

impl Grid {
    /// Read `320 - 10x10`.
    fn parse(name: &str) -> Option<Self> {
        let (width, tiles) = name.split_once(" - ")?;
        let (columns, rows) = tiles.split_once('x')?;
        let number =
            |text: &str, max: u32| text.parse::<u32>().ok().filter(|n| (1..=max).contains(n));
        Some(Self {
            width: number(width, 4096)?,
            columns: number(columns, 100)?,
            rows: number(rows, 100)?,
        })
    }

    fn places(self) -> u32 {
        self.columns * self.rows
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    path: String,
    stamp: String,
    older: bool,
}

/// All sheets of one folder.
struct Set {
    folder: String,
    grid: Grid,
    files: Vec<(String, String)>,
}

/// The complete sets among the files beside a video.
fn sets(rows: Vec<Row>) -> Vec<Set> {
    struct Folder {
        grid: Grid,
        older: bool,
        files: BTreeMap<u32, (String, String)>,
    }
    let mut folders: BTreeMap<String, Folder> = BTreeMap::new();
    for row in rows {
        let Some((folder, name)) = row.path.rsplit_once('/') else {
            continue;
        };
        let grid = folder.rsplit('/').next().and_then(Grid::parse);
        let number = name.strip_suffix(".jpg").and_then(|n| n.parse().ok());
        let (Some(grid), Some(number)) = (grid, number) else {
            continue;
        };
        let found = folders.entry(folder.to_owned()).or_insert_with(|| Folder {
            grid,
            older: false,
            files: BTreeMap::new(),
        });
        // Pictures from before the video show another one.
        found.older |= row.older;
        found.files.insert(number, (row.path.clone(), row.stamp));
    }
    folders
        .into_iter()
        .filter(|(_, f)| !f.older && f.files.keys().copied().eq(0..f.files.len() as u32))
        .map(|(folder, f)| Set {
            folder,
            grid: f.grid,
            files: f.files.into_values().collect(),
        })
        .collect()
}

/// The times between two pictures that the number of sheets allows.
fn by_sheets(sheets: u32, places: u32, duration_ms: u64) -> Vec<u32> {
    INTERVALS
        .into_iter()
        .filter(|seconds| {
            let expected = duration_ms as f64 / (f64::from(*seconds) * 1000.0);
            let (full, all) = (f64::from((sheets - 1) * places), f64::from(sheets * places));
            full < expected + 1.0 && expected - 1.5 <= all
        })
        .collect()
}

/// The same from the number of pictures. Black ones at the end of a video look
/// like empty places, so a few may be missing.
fn by_pictures(choices: &[u32], pictures: u32, duration_ms: u64) -> Option<u32> {
    choices.iter().copied().find(|seconds| {
        let expected = duration_ms as f64 / (f64::from(*seconds) * 1000.0);
        let found = f64::from(pictures);
        found <= expected + 1.5 && found >= expected * 0.95 - 2.0
    })
}

fn decode(data: &[u8]) -> Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(data), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    reader.limits(limits);
    Ok(reader.decode()?)
}

/// How many places of a sheet hold a picture. The empty ones are black.
fn filled(sheet: &DynamicImage, grid: Grid, height: u32) -> u32 {
    let luma = sheet.to_luma8();
    let width = luma.width() / grid.columns;
    let rows = (luma.height() / height).min(grid.rows);
    (0..rows * grid.columns)
        .rev()
        .find(|place| {
            let (left, top) = (place % grid.columns * width, place / grid.columns * height);
            (0..height).step_by(4).any(|y| {
                (0..width)
                    .step_by(4)
                    .any(|x| luma.get_pixel(left + x, top + y).0[0] > 24)
            })
        })
        .map_or(0, |last| last + 1)
}

/// Name the folder of new sheets by their size, as `320 - 10x10`.
pub(crate) fn settle(folder: &Path, duration_ms: u64) -> Result<()> {
    let first = imagesize::size(folder.join("0.jpg")).context("no sheet was made")?;
    let set = folder.join(format!("{} - {GRID}x{GRID}", first.width as u32 / GRID));
    let sheets: Vec<_> = fs::read_dir(folder)?.collect::<std::io::Result<_>>()?;
    fs::create_dir(&set)?;
    for sheet in sheets {
        fs::rename(sheet.path(), set.join(sheet.file_name()))?;
    }
    Sheets::own(folder, duration_ms).context("the new sheets are not complete")?;
    Ok(())
}

impl Sheets {
    /// The pictures that Heya made and keeps in its own folder.
    pub(crate) fn own(folder: &Path, duration_ms: u64) -> Option<Self> {
        let set = fs::read_dir(folder).ok()?.next()?.ok()?;
        let grid = Grid::parse(set.file_name().to_str()?)?;
        let count = fs::read_dir(set.path()).ok()?.count() as u32;
        let files = (0..count)
            .map(|number| {
                let path = set.path().join(format!("{number}.jpg"));
                Some((
                    path.is_file().then_some(path)?.to_str()?.to_owned(),
                    String::new(),
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        // The last picture can be missing, so it is not promised.
        let pictures = (duration_ms / (u64::from(SECONDS) * 1000)) as u32;
        let least = count.checked_sub(1)? * grid.places() + 1;
        Some(Self {
            path_id: None,
            grid,
            interval_ms: SECONDS * 1000,
            pictures: pictures.clamp(least, count * grid.places()),
            files,
        })
    }

    /// Where each sheet lies, in order.
    #[cfg(unix)]
    pub(crate) fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.iter().map(|(path, _)| Path::new(path))
    }

    /// The ready-made pictures of a video that belong to it.
    pub(crate) async fn find(pool: &PgPool, file: Uuid) -> Result<Option<Self>> {
        let Some((path_id, path, stamp, duration, width, height)) =
            sqlx::query_as::<_, (Uuid, String, String, i64, Option<i32>, Option<i32>)>(
                "SELECT f.library_path_id,f.path,f.content_stamp,f.duration_ms,s.width,s.height
                 FROM library_files f
                 LEFT JOIN LATERAL (SELECT width,height FROM file_streams
                     WHERE file_id=f.id AND kind='video' AND width>0 AND height>0
                     ORDER BY stream_index LIMIT 1) s ON true
                 WHERE f.id=$1 AND f.status='ok' AND f.duration_ms>0",
            )
            .bind(file)
            .fetch_optional(pool)
            .await?
        else {
            return Ok(None);
        };
        let stem = path
            .rsplit_once('.')
            .map_or(path.as_str(), |(stem, _)| stem);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT f.path,f.content_stamp AS stamp,f.modified_at<v.modified_at AS older
             FROM library_files v
             CROSS JOIN unnest($2::text[]) AS folder
             JOIN library_files f ON f.library_path_id=v.library_path_id
               AND f.path>=folder||'/' AND f.path<folder||'0' AND f.status='ok'
             WHERE v.id=$1 ORDER BY f.path",
        )
        .bind(file)
        .bind([format!("{stem}.trickplay"), format!("{path}.trickplay")])
        .fetch_all(pool)
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut hash = Sha256::new();
        for row in &rows {
            hash.update(format!("{}\0{}\0", row.path, row.stamp));
        }
        let sheets_stamp = hex::encode(hash.finalize());
        let found = sets(rows);
        let known: Option<(String, i32, i32)> = sqlx::query_as(
            "SELECT folder,interval_ms,pictures FROM trickplay_sets
             WHERE file_id=$1 AND video_stamp=$2 AND sheets_stamp=$3",
        )
        .bind(file)
        .bind(&stamp)
        .bind(&sheets_stamp)
        .fetch_optional(pool)
        .await?;
        if let Some((folder, interval, pictures)) = known {
            return Ok(found
                .into_iter()
                .find(|set| pictures > 0 && set.folder == folder)
                .map(|set| set.with(path_id, interval as u32, pictures as u32)));
        }
        let mut best: Option<(String, Self)> = None;
        for set in found {
            let folder = set.folder.clone();
            let shape = width.zip(height).map(|(w, h)| f64::from(w) / f64::from(h));
            let judged = match set.judge(pool, path_id, duration as u64, shape).await {
                Ok(judged) => judged,
                // The storage says nothing about the pictures, so nothing is
                // kept and the next request looks again.
                Err(error) if volume::unreachable(&error) => return Err(error),
                Err(error) => {
                    tracing::debug!(%folder, "cannot use seek-bar pictures: {error:#}");
                    None
                }
            };
            if let Some(sheets) = judged
                // More pictures show more, up to the usual ten seconds.
                && best.as_ref().is_none_or(|(_, old)| {
                    sheets.interval_ms.abs_diff(10_000) < old.interval_ms.abs_diff(10_000)
                })
            {
                best = Some((folder, sheets));
            }
        }
        let (folder, grid, interval, pictures) = match &best {
            Some((folder, s)) => (folder.as_str(), s.grid, s.interval_ms, s.pictures),
            None => (
                "",
                Grid {
                    width: 1,
                    columns: 1,
                    rows: 1,
                },
                1,
                0,
            ),
        };
        sqlx::query(
            "INSERT INTO trickplay_sets(file_id,folder,columns,rows,interval_ms,pictures,
                                        video_stamp,sheets_stamp)
             SELECT id,$2,$3,$4,$5,$6,$7,$8 FROM library_files WHERE id=$1 AND content_stamp=$7
             ON CONFLICT (file_id) DO UPDATE SET folder=excluded.folder,columns=excluded.columns,
                 rows=excluded.rows,interval_ms=excluded.interval_ms,pictures=excluded.pictures,
                 video_stamp=excluded.video_stamp,sheets_stamp=excluded.sheets_stamp",
        )
        .bind(file)
        .bind(folder)
        .bind(grid.columns as i16)
        .bind(grid.rows as i16)
        .bind(interval as i32)
        .bind(pictures as i32)
        .bind(&stamp)
        .bind(&sheets_stamp)
        .execute(pool)
        .await?;
        Ok(best.map(|(_, sheets)| sheets))
    }

    /// How many sheets there are.
    pub(crate) fn count(&self) -> usize {
        self.files.len()
    }

    /// The width of a picture, the columns and rows of a sheet, the time between
    /// two pictures in milliseconds, and how many pictures there are.
    pub(crate) fn shape(&self) -> (u32, u32, u32, u32, u32) {
        let grid = self.grid;
        let every = self.interval_ms;
        (grid.width, grid.columns, grid.rows, every, self.pictures)
    }

    /// One sheet as it is.
    pub(crate) async fn file(&self, pool: &PgPool, number: usize) -> Result<Vec<u8>> {
        let (path, stamp) = self.files.get(number).context("no such sheet")?;
        read(pool, self.path_id, path, stamp).await
    }

    /// The height of a picture. `sheet` is the first one, which is not cut off
    /// when there are more.
    pub(crate) fn height(&self, sheet: &[u8]) -> Result<u32> {
        tile_height(sheet, self.grid)
    }

    /// All pictures of one sheet with their times.
    pub(crate) async fn sheet(
        &self,
        pool: &PgPool,
        number: usize,
    ) -> Result<Vec<(i64, image::RgbImage)>> {
        let first = self.files.first().context("no sheet")?;
        let (path, stamp) = self.files.get(number).context("no such sheet")?;
        let data = read(pool, self.path_id, path, stamp).await?;
        let full = if number > 0 && number + 1 == self.files.len() {
            Some(read(pool, self.path_id, &first.0, &first.1).await?)
        } else {
            None
        };
        let (grid, every) = (self.grid, i64::from(self.interval_ms));
        let before = number as u32 * grid.places();
        let last = self.pictures.saturating_sub(before).min(grid.places());
        crate::background::compute(move || {
            let height = tile_height(full.as_deref().unwrap_or(&data), grid)?;
            let sheet = decode(&data)?.into_rgb8();
            let width = sheet.width() / grid.columns;
            Ok((0..last)
                .map(|place| (place, place / grid.columns * height))
                .take_while(|(_, top)| top + height <= sheet.height())
                .map(|(place, top)| {
                    let left = place % grid.columns * width;
                    let picture = image::imageops::crop_imm(&sheet, left, top, width, height);
                    (i64::from(before + place) * every, picture.to_image())
                })
                .collect())
        })
        .await?
    }

    /// The picture of one moment as a JPEG.
    pub(crate) async fn picture(&self, pool: &PgPool, at_ms: u64) -> Result<Vec<u8>> {
        let number = (at_ms / u64::from(self.interval_ms)).min(u64::from(self.pictures) - 1) as u32;
        let (sheet, place) = (number / self.grid.places(), number % self.grid.places());
        let first = self.files.first().context("no sheet")?;
        let (path, stamp) = self.files.get(sheet as usize).context("no such sheet")?;
        let data = read(pool, self.path_id, path, stamp).await?;
        // The last sheet can be cut off below its last row.
        let full = if sheet as usize + 1 == self.files.len() && sheet > 0 {
            Some(read(pool, self.path_id, &first.0, &first.1).await?)
        } else {
            None
        };
        let grid = self.grid;
        tokio::task::spawn_blocking(move || {
            let height = tile_height(full.as_deref().unwrap_or(&data), grid)?;
            let sheet = decode(&data)?;
            let width = sheet.width() / grid.columns;
            let (left, top) = (place % grid.columns * width, place / grid.columns * height);
            ensure!(top + height <= sheet.height(), "the sheet is too small");
            let mut out = Vec::new();
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
            sheet
                .crop_imm(left, top, width, height)
                .into_rgb8()
                .write_with_encoder(encoder)?;
            Ok(out)
        })
        .await?
    }
}

/// The height of one picture, from a sheet with all its rows.
fn tile_height(sheet: &[u8], grid: Grid) -> Result<u32> {
    let size = imagesize::blob_size(sheet)?;
    let (width, height) = (size.width as u32, size.height as u32);
    ensure!(
        width == grid.width * grid.columns && height > 0 && height.is_multiple_of(grid.rows),
        "a sheet of {width}x{height} does not have the size that its folder says"
    );
    Ok(height / grid.rows)
}

async fn read(pool: &PgPool, path_id: Option<Uuid>, path: &str, stamp: &str) -> Result<Vec<u8>> {
    let Some(path_id) = path_id else {
        return Ok(tokio::fs::read(path).await?);
    };
    let volume = volume::for_path(pool, path_id, Purpose::Playback).await?;
    let file = volume.handy(path.as_ref(), stamp).await?;
    ensure!(file.size() <= MAX_SHEET, "the sheet is too large");
    let mut data = Vec::with_capacity(file.size() as usize);
    file.take(MAX_SHEET).read_to_end(&mut data).await?;
    Ok(data)
}

impl Set {
    fn with(self, path_id: Uuid, interval_ms: u32, pictures: u32) -> Sheets {
        Sheets {
            path_id: Some(path_id),
            grid: self.grid,
            interval_ms,
            pictures,
            files: self.files,
        }
    }

    /// Work out the interval. `shape` is width by height of the video.
    async fn judge(
        self,
        pool: &PgPool,
        path_id: Uuid,
        duration_ms: u64,
        shape: Option<f64>,
    ) -> Result<Option<Sheets>> {
        let (count, places) = (self.files.len() as u32, self.grid.places());
        let choices = by_sheets(count, places, duration_ms);
        if choices.is_empty() {
            return Ok(None);
        }
        // Another cut of the film can fit an unusual interval by accident, so
        // only the usual one is taken without a look at the pictures.
        if let [seconds @ 10] = choices[..] {
            // One less than would fit, so that the last is never an empty place.
            let pictures = (duration_ms / (u64::from(seconds) * 1000))
                .saturating_sub(1)
                .max(1);
            let pictures = pictures.min(u64::from(count * places)) as u32;
            return Ok(Some(self.with(path_id, seconds * 1000, pictures)));
        }
        let (path, stamp) = self.files.last().context("no sheet")?;
        let last = read(pool, Some(path_id), path, stamp).await?;
        let full = match self.files.first().filter(|_| count > 1) {
            Some((path, stamp)) => Some(read(pool, Some(path_id), path, stamp).await?),
            None => None,
        };
        let grid = self.grid;
        let pictures = tokio::task::spawn_blocking(move || {
            let height = tile_height(full.as_deref().unwrap_or(&last), grid)?;
            // A single sheet can be cut off below its last row, and then its
            // height says nothing about one picture.
            let own = f64::from(grid.width) / f64::from(height);
            ensure!(
                full.is_some() || shape.is_some_and(|shape| (own / shape - 1.0).abs() < 0.05),
                "the pictures have another shape than the video"
            );
            anyhow::Ok(filled(&decode(&last)?, grid, height))
        })
        .await??;
        let pictures = (count - 1) * places + pictures;
        Ok(by_pictures(&choices, pictures, duration_ms)
            .filter(|_| pictures > 0)
            .map(|seconds| self.with(path_id, seconds * 1000, pictures)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str) -> Row {
        Row {
            path: path.into(),
            stamp: "s".into(),
            older: false,
        }
    }

    #[test]
    fn only_complete_sets_with_a_known_grid_count() {
        let all = sets(vec![
            row("A/Film.trickplay/320 - 10x10/0.jpg"),
            row("A/Film.trickplay/320 - 10x10/1.jpg"),
            row("A/Film.trickplay/640 - 10x10/1.jpg"),
            row("A/Film.trickplay/320/0.jpg"),
        ]);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].files.len(), 2);
        let old = Row {
            older: true,
            ..row("A/Film.trickplay/320 - 10x10/0.jpg")
        };
        assert!(sets(vec![old]).is_empty());
    }

    #[test]
    fn the_interval_follows_from_the_length() {
        // A film of 5,731 seconds with a picture every ten, and every five.
        assert_eq!(by_sheets(6, 100, 5_731_200), [10]);
        assert_eq!(by_sheets(12, 100, 5_731_200), [5]);
        // One sheet can hold several intervals. The pictures decide.
        let one = by_sheets(1, 100, 420_000);
        assert!(one.contains(&10) && one.contains(&5));
        assert_eq!(by_pictures(&one, 42, 420_000), Some(10));
        assert_eq!(by_pictures(&one, 84, 420_000), Some(5));
        // Black pictures at the end are not counted.
        assert_eq!(by_pictures(&one, 38, 420_000), Some(10));
        assert_eq!(by_pictures(&one, 50, 420_000), None);
        // The sheets of another cut of the film.
        assert!(
            by_sheets(4, 100, 5_731_200)
                .iter()
                .all(|seconds| *seconds != 10)
        );
    }

    #[test]
    fn empty_places_are_not_counted() {
        let grid = Grid {
            width: 32,
            columns: 10,
            rows: 10,
        };
        let mut sheet = image::RgbImage::new(320, 180);
        for x in 0..32 * 3 {
            for y in 18..36 {
                sheet.put_pixel(x, y, image::Rgb([90, 90, 90]));
            }
        }
        assert_eq!(filled(&DynamicImage::ImageRgb8(sheet), grid, 18), 13);
    }
}
