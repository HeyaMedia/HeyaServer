//! Choose a better cover where the provider's is a Discogs scan. A picture only
//! replaces the present one when it looks like it and is clearly sharper, so
//! that no file or tag that names another record can change what an album shows.

use std::{io::Cursor, time::Duration};

use anyhow::Result;
use image::imageops::FilterType;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Original, Role, provider, sources};

/// Grey thumbnails of the same artwork correlate above this. Other editions of
/// one design can reach 0.8, so that is not enough to replace a picture.
const ALIKE: f32 = 0.85;
/// The mean difference in colour that a scan and a file of one artwork stay
/// under. A sleeve printed in another colour is far above it.
const TINT: f32 = 20.0;
/// How much more detail a picture must show to be clearly sharper.
const SHARPER: f32 = 1.5;
/// The side that sharpness is measured at, whatever the size of the picture.
const DETAIL: u32 = 1000;
/// The side of the colour thumbnail.
const SWATCH: u32 = 8;
/// An album page draws a cover this large on a sharp screen.
const GOOD: i32 = 475;
/// The side of the grey thumbnail that is kept.
const SIDE: usize = 32;
/// The side that the border is looked for at.
const LARGE: usize = 128;

#[derive(Clone, sqlx::FromRow)]
struct Mark {
    width: i32,
    height: i32,
    mark: Vec<u8>,
    trimmed: Vec<u8>,
    colour: Vec<u8>,
    sharpness: f32,
}

impl Mark {
    fn short(&self) -> i32 {
        self.width.min(self.height)
    }

    fn alike(&self, other: &Self) -> bool {
        [&self.mark, &self.trimmed].into_iter().any(|a| {
            [&other.mark, &other.trimmed]
                .into_iter()
                .any(|b| likeness(a, b) >= ALIKE)
        })
    }

    /// Square within 5 percent and large enough for an album page.
    fn good(&self) -> bool {
        (self.width - self.height).abs() * 20 <= self.width.max(self.height) && self.short() >= GOOD
    }

    /// How far two pictures are apart in colour, leaving brightness out.
    fn tint(&self, other: &Self) -> f32 {
        let chroma = |p: &[u8; 3]| {
            let grey = p.iter().map(|&x| f32::from(x)).sum::<f32>() / 3.0;
            (f32::from(p[0]) - grey, f32::from(p[2]) - grey)
        };
        let cells = self
            .colour
            .as_chunks::<3>()
            .0
            .iter()
            .zip(other.colour.as_chunks::<3>().0);
        let sum: f32 = cells
            .map(|(a, b)| {
                let (a, b) = (chroma(a), chroma(b));
                (a.0 - b.0).abs() + (a.1 - b.1).abs()
            })
            .sum();
        sum / (SWATCH * SWATCH) as f32
    }

    /// Whether this picture may take the place of another.
    fn replaces(&self, present: &Self) -> bool {
        self.short() >= present.short()
            && self.alike(present)
            && self.tint(present) <= TINT
            && self.sharpness >= present.sharpness * SHARPER
    }
}

/// The correlation of two thumbnails. Even pictures are alike when their
/// brightness is.
fn likeness(a: &[u8], b: &[u8]) -> f32 {
    let mean = |v: &[u8]| v.iter().map(|&x| f32::from(x)).sum::<f32>() / v.len().max(1) as f32;
    let (ma, mb) = (mean(a), mean(b));
    let spread = |v: &[u8], m: f32| {
        v.iter()
            .map(|&x| (f32::from(x) - m).powi(2))
            .sum::<f32>()
            .sqrt()
    };
    let (da, db) = (spread(a, ma), spread(b, mb));
    if da < 50.0 || db < 50.0 {
        return f32::from(u8::from(da < 50.0 && db < 50.0 && (ma - mb).abs() < 8.0));
    }
    a.iter()
        .zip(b)
        .map(|(&x, &y)| (f32::from(x) - ma) * (f32::from(y) - mb))
        .sum::<f32>()
        / (da * db)
}

fn measure(data: &[u8]) -> Option<Mark> {
    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    let picture = reader.decode().ok()?;
    let grey = picture
        .resize_exact(LARGE as u32, LARGE as u32, FilterType::Triangle)
        .into_luma8();
    let grey = grey.into_raw();
    // A border is an even line at an edge; no more than a sixth of a side is cut.
    let even = |line: &mut dyn Iterator<Item = u8>| {
        let line: Vec<f32> = line.map(f32::from).collect();
        let mean = line.iter().sum::<f32>() / line.len() as f32;
        line.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / (line.len() as f32) < 40.0
    };
    let row = |y: usize| even(&mut grey[y * LARGE..(y + 1) * LARGE].iter().copied());
    let column = |x: usize| even(&mut (0..LARGE).map(|y| grey[y * LARGE + x]));
    let most = LARGE / 6;
    let (mut top, mut bottom, mut left, mut right) = (0, LARGE, 0, LARGE);
    while top < most && row(top) {
        top += 1;
    }
    while bottom > LARGE - most && row(bottom - 1) {
        bottom -= 1;
    }
    while left < most && column(left) {
        left += 1;
    }
    while right > LARGE - most && column(right - 1) {
        right -= 1;
    }
    Some(Mark {
        width: i32::try_from(picture.width()).ok()?,
        height: i32::try_from(picture.height()).ok()?,
        colour: picture
            .resize_exact(256, 256, FilterType::Triangle)
            .resize_exact(SWATCH, SWATCH, FilterType::Triangle)
            .into_rgb8()
            .into_raw(),
        sharpness: sharpness(&picture),
        mark: small(&grey, 0..LARGE, 0..LARGE),
        trimmed: small(&grey, left..right, top..bottom),
    })
}

/// The mean step between a pixel and its four neighbours, on every fourth line.
fn sharpness(picture: &image::DynamicImage) -> f32 {
    let side = DETAIL as usize;
    let grey = picture
        .resize_exact(DETAIL, DETAIL, FilterType::Triangle)
        .into_luma8()
        .into_raw();
    let (mut sum, mut count) = (0u64, 0u64);
    for y in (1..side - 1).step_by(4) {
        for x in 1..side - 1 {
            let at = y * side + x;
            let around = [at - 1, at + 1, at - side, at + side]
                .iter()
                .map(|&n| i32::from(grey[n]))
                .sum::<i32>();
            sum += u64::from((4 * i32::from(grey[at]) - around).unsigned_abs());
            count += 1;
        }
    }
    sum as f32 / count as f32
}

/// The mean of each cell of a grid over a part of the grey picture.
fn small(grey: &[u8], x: std::ops::Range<usize>, y: std::ops::Range<usize>) -> Vec<u8> {
    let cell = |at: usize, range: &std::ops::Range<usize>| {
        let from = range.start + at * range.len() / SIDE;
        let to = range.start + (at + 1) * range.len() / SIDE;
        from..to.max(from + 1)
    };
    let mut out = Vec::with_capacity(SIDE * SIDE);
    for j in 0..SIDE {
        for i in 0..SIDE {
            let (xs, ys) = (cell(i, &x), cell(j, &y));
            let count = (xs.len() * ys.len()) as u32;
            let sum: u32 = ys
                .flat_map(|y| xs.clone().map(move |x| u32::from(grey[y * LARGE + x])))
                .sum();
            out.push((sum / count) as u8);
        }
    }
    out
}

/// Which picture replaces the present one.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    Inside,
    Folder,
    Front,
}

/// The picture inside the songs comes before the one of the folder, and a known
/// front of the Cover Art Archive before both. Each must be able to replace the
/// present cover by itself.
fn choose(
    present: &Mark,
    inside: Option<&Mark>,
    folder: Option<&Mark>,
    front: Option<&Mark>,
) -> Option<Pick> {
    [
        (Pick::Front, front),
        (Pick::Inside, inside),
        (Pick::Folder, folder),
    ]
    .into_iter()
    .find(|(_, mark)| mark.is_some_and(|mark| mark.replaces(present)))
    .map(|(pick, _)| pick)
}

async fn kept(pool: &PgPool, source: &str) -> sqlx::Result<Option<Mark>> {
    sqlx::query_as("SELECT width,height,mark,trimmed,colour,sharpness FROM music_picture_marks WHERE source=$1")
        .bind(source)
        .fetch_optional(pool)
        .await
}

async fn keep(pool: &PgPool, source: &str, original: Option<Original>) -> Result<Option<Mark>> {
    let Some(original) = original else {
        return Ok(None);
    };
    let mark = tokio::task::spawn_blocking(move || measure(&original.data)).await?;
    if let Some(mark) = &mark {
        sqlx::query(
            "INSERT INTO music_picture_marks(source,width,height,mark,trimmed,colour,sharpness)
             VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (source) DO NOTHING",
        )
        .bind(source)
        .bind(mark.width)
        .bind(mark.height)
        .bind(&mark.mark)
        .bind(&mark.trimmed)
        .bind(&mark.colour)
        .bind(mark.sharpness)
        .execute(pool)
        .await?;
    }
    Ok(mark)
}

/// The mark of a file picture, read once for each state of the file.
async fn file(pool: &PgPool, source: &sources::Source) -> Result<Option<Mark>> {
    let identity = source.identity();
    if let Some(mark) = kept(pool, &identity).await? {
        return Ok(Some(mark));
    }
    let original = source.original(pool, Role::Cover, 480).await;
    keep(pool, &identity, original).await
}

/// The mark of a provider picture, fetched once, a second apart.
async fn remote(pool: &PgPool, url: &str) -> Result<Option<Mark>> {
    if let Some(mark) = kept(pool, url).await? {
        return Ok(Some(mark));
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    keep(pool, url, provider::original(url, Role::Cover, 480).await).await
}

struct Change {
    album: Uuid,
    present: String,
    file: Option<(Uuid, String)>,
    url: Option<String>,
}

/// The album as an account that may see it reads it.
async fn readable(pool: &PgPool, album: Uuid) -> sqlx::Result<Option<(sources::Item, Uuid)>> {
    let viewer: Option<Uuid> = sqlx::query_scalar(
        "SELECT a.account_id FROM entities e JOIN library_access a ON a.library_id=e.library_id
         JOIN accounts u ON u.id=a.account_id AND NOT u.disabled
         WHERE e.id=$1 ORDER BY u.is_admin DESC LIMIT 1",
    )
    .bind(album)
    .fetch_optional(pool)
    .await?;
    let Some(viewer) = viewer else {
        return Ok(None);
    };
    let item = sources::Item::get(pool, album, viewer).await?;
    Ok(item.map(|item| (item, viewer)))
}

/// Whether a chosen picture stays when the provider gives a new one. The
/// internet's picture wins unless it is from Discogs or not good enough, and the
/// chosen one is clearly better.
fn stays(new: &Mark, chosen: &Mark, discogs: bool) -> bool {
    (discogs || !new.good()) && chosen.replaces(new)
}

/// A choice and the provider picture that the album has now.
type Changed = (Uuid, Option<Uuid>, Option<String>, Option<String>, String);

/// Judge the choices again whose provider picture has changed. A picture that
/// cannot be read now is judged another time. Returns how many were judged.
pub(crate) async fn rejudge(pool: &PgPool) -> Result<usize> {
    let changed: Vec<Changed> = sqlx::query_as(
        "SELECT c.entity_id,c.library_path_id,c.path,c.url,d.value
         FROM music_cover_choices c
         CROSS JOIN LATERAL (
             SELECT value FROM entity_fields
             WHERE field_type='detail' AND entity_id=c.entity_id AND key='artwork_cover'
             ORDER BY ordinal LIMIT 1
         ) d
         WHERE d.value<>c.instead_of",
    )
    .fetch_all(pool)
    .await?;
    let mut judged = 0;
    for (album, root, path, url, current) in changed {
        let chosen = match (root, path, url) {
            (_, _, Some(url)) => remote(pool, &url).await?,
            (Some(root), Some(path), None) => match readable(pool, album).await? {
                Some((item, _)) => {
                    let mut sources = item
                        .local_sources(pool, album, Role::Cover)
                        .await?
                        .into_iter();
                    match sources.find(|s| s.place() == (root, path.clone())) {
                        Some(source) => file(pool, &source).await?,
                        None => None,
                    }
                }
                None => None,
            },
            _ => None,
        };
        let Some(chosen) = chosen else {
            continue;
        };
        let Some(new) = remote(pool, &current).await? else {
            continue;
        };
        let sql = if stays(&new, &chosen, current.starts_with("https://i.discogs.com/")) {
            "UPDATE music_cover_choices SET instead_of=$2,decided_at=now() WHERE entity_id=$1"
        } else {
            "DELETE FROM music_cover_choices WHERE entity_id=$1 AND instead_of<>$2"
        };
        sqlx::query(sql)
            .bind(album)
            .bind(&current)
            .execute(pool)
            .await?;
        judged += 1;
    }
    Ok(judged)
}

/// The better cover of one album, if it has one.
async fn judge(
    pool: &PgPool,
    album: Uuid,
    present_url: &str,
    front_url: Option<&str>,
) -> Result<Option<Change>> {
    let Some((item, _)) = readable(pool, album).await? else {
        return Ok(None);
    };
    // The pictures of up to three songs, and the first one of the folder.
    let mut inside = Vec::new();
    let mut folder = None;
    for source in item.local_sources(pool, album, Role::Cover).await? {
        let beside = source.beside();
        if (beside && folder.is_some()) || (!beside && inside.len() >= 3) {
            continue;
        }
        let mark = file(pool, &source).await?;
        let Some(mark) = mark else {
            continue;
        };
        if beside {
            folder = Some((source, mark));
        } else {
            inside.push((source, mark));
        }
    }
    if folder.is_none() && inside.is_empty() {
        return Ok(None);
    }
    let Some(present) = remote(pool, present_url).await? else {
        return Ok(None);
    };
    let front = match front_url {
        Some(url) => remote(pool, url).await?,
        None => None,
    };
    // The picture that most of the songs carry.
    let most = (0..inside.len()).max_by_key(|&at| {
        let carried = inside.iter().filter(|(_, m)| inside[at].1.alike(m)).count();
        (carried, std::cmp::Reverse(at))
    });
    let inside = most.map(|at| inside.swap_remove(at));
    let pick = choose(
        &present,
        inside.as_ref().map(|(_, m)| m),
        folder.as_ref().map(|(_, m)| m),
        front.as_ref(),
    );
    let file = match pick {
        None => return Ok(None),
        Some(Pick::Front) => None,
        Some(Pick::Inside) => inside,
        Some(Pick::Folder) => folder,
    };
    let file = file.map(|(source, _)| source.place());
    Ok(Some(Change {
        album,
        present: present_url.to_owned(),
        url: file
            .is_none()
            .then(|| front_url.map(str::to_owned))
            .flatten(),
        file,
    }))
}

/// Judge the albums whose cover is a Discogs picture and was not chosen by hand.
/// `fronts` lists known Archive fronts as `album<tab>address`; `only`, when
/// given, the albums that may change.
pub async fn run(pool: &PgPool, apply: bool, fronts: &str, only: Option<&str>) -> Result<()> {
    if apply {
        let judged = rejudge(pool).await?;
        if judged > 0 {
            println!("{judged} choices judged again against a new provider cover");
        }
    }
    let only: Option<std::collections::HashSet<Uuid>> = only.map(|ids| {
        ids.lines()
            .filter_map(|id| id.trim().parse().ok())
            .collect()
    });
    let fronts: std::collections::HashMap<Uuid, &str> = fronts
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(id, url)| Some((id.parse().ok()?, url)))
        .collect();
    // Those without a choice against the cover that the provider gives now.
    let albums: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT a.id,a.value FROM (
             SELECT DISTINCT ON (e.id) e.id,d.value FROM entities e
             JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=e.id AND d.key='artwork_cover'
             WHERE e.kind='album' AND e.available
               AND NOT EXISTS (SELECT FROM entity_fields o
                               WHERE o.field_type='edit' AND o.entity_id=e.id AND o.key='artwork_cover')
             ORDER BY e.id,d.ordinal) a
         WHERE NOT EXISTS (SELECT FROM music_cover_choices c
                           WHERE c.entity_id=a.id AND c.instead_of=a.value)",
    )
    .fetch_all(pool)
    .await?;
    let mut changes = Vec::new();
    for (album, url) in albums.iter().filter(|(id, url)| {
        url.starts_with("https://i.discogs.com/")
            && only.as_ref().is_none_or(|only| only.contains(id))
    }) {
        match judge(pool, *album, url, fronts.get(album).copied()).await {
            Ok(Some(change)) => {
                println!(
                    "{}\t{}",
                    change.album,
                    change
                        .file
                        .as_ref()
                        .map_or_else(|| change.url.as_deref(), |f| Some(f.1.as_str()))
                        .unwrap_or_default()
                );
                changes.push(change);
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%album, "could not judge the cover: {error:#}"),
        }
    }
    println!(
        "{} of {} albums get another cover",
        changes.len(),
        albums.len()
    );
    if !apply || changes.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for change in &changes {
        let (root, path) = change.file.clone().unzip();
        sqlx::query(
            "INSERT INTO music_cover_choices(entity_id,library_path_id,path,url,instead_of)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT (entity_id) DO UPDATE SET
                 library_path_id=excluded.library_path_id,path=excluded.path,
                 url=excluded.url,instead_of=excluded.instead_of,decided_at=now()",
        )
        .bind(change.album)
        .bind(root)
        .bind(path)
        .bind(&change.url)
        .bind(&change.present)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    println!("Written to music_cover_choices.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Mark, Pick, choose, likeness, measure, stays};
    use image::{Rgb, RgbImage, imageops};

    /// A grid of 8 by 8 squares, drawn small and stretched to be soft.
    fn picture(side: u32, border: u32, tint: [u8; 3], shade: fn(u32, u32) -> u8) -> Mark {
        let inner = side - 2 * border;
        let image = RgbImage::from_fn(side, side, |x, y| {
            if x < border || y < border || x >= side - border || y >= side - border {
                return Rgb([255; 3]);
            }
            let v = u32::from(shade((x - border) * 8 / inner, (y - border) * 8 / inner));
            Rgb(tint.map(|t| (v * u32::from(t) / 255) as u8))
        });
        let mut data = std::io::Cursor::new(Vec::new());
        image.write_to(&mut data, image::ImageFormat::Png).unwrap();
        measure(data.get_ref()).unwrap()
    }

    fn soft(tint: [u8; 3], shade: fn(u32, u32) -> u8) -> Mark {
        let mut mark = picture(600, 0, tint, shade);
        mark.sharpness /= 2.0;
        mark
    }

    fn one(x: u32, y: u32) -> u8 {
        ((x * 7 + y * 13) % 11 * 23) as u8
    }

    fn other(x: u32, y: u32) -> u8 {
        ((x * 5 + y * 3 + x * y) % 7 * 36) as u8
    }

    const GREY: [u8; 3] = [255; 3];

    #[test]
    fn a_picture_looks_like_itself_and_like_itself_in_a_border() {
        let (small, large) = (picture(600, 0, GREY, one), picture(1200, 0, GREY, one));
        assert!(likeness(&small.mark, &large.mark) > 0.9);
        assert!(picture(600, 40, GREY, one).alike(&large));
        assert!(!picture(600, 0, GREY, other).alike(&large));
    }

    #[test]
    fn a_soft_picture_measures_softer() {
        let sharp = picture(1000, 0, GREY, one);
        let thumb = imageops::resize(
            &RgbImage::from_fn(1000, 1000, |x, y| Rgb([one(x / 125, y / 125); 3])),
            200,
            200,
            imageops::FilterType::Triangle,
        );
        let mut data = std::io::Cursor::new(Vec::new());
        thumb.write_to(&mut data, image::ImageFormat::Png).unwrap();
        assert!(sharp.sharpness > measure(data.get_ref()).unwrap().sharpness);
    }

    #[test]
    fn only_a_clearly_sharper_picture_of_the_same_artwork_replaces_one() {
        let red = [255, 60, 60];
        let present = soft(GREY, one);
        let same = picture(1200, 0, GREY, one);
        assert_eq!(
            choose(&present, Some(&same), None, None),
            Some(Pick::Inside)
        );
        let wrong = picture(1200, 0, GREY, other);
        assert_eq!(
            choose(&present, Some(&wrong), Some(&same), None),
            Some(Pick::Folder)
        );
        assert_eq!(choose(&present, Some(&wrong), None, None), None);
        assert_eq!(
            choose(&present, Some(&picture(1200, 0, red, one)), None, None),
            None
        );
        assert_eq!(
            choose(&present, Some(&picture(500, 0, GREY, one)), None, None),
            None
        );
        // Equally sharp keeps the present cover.
        let present = picture(600, 0, GREY, one);
        assert_eq!(choose(&present, Some(&present), None, None), None);
        assert_eq!(
            choose(&soft(GREY, one), Some(&present), None, Some(&same)),
            Some(Pick::Front)
        );
    }

    #[test]
    fn a_new_provider_picture_is_judged_against_the_chosen_one() {
        let chosen = picture(1200, 0, GREY, one);
        // A small Discogs scan of the same artwork leaves the file.
        assert!(stays(&soft(GREY, one), &chosen, true));
        // A good picture of another source wins.
        assert!(!stays(&soft(GREY, one), &chosen, false));
        // A thumbnail of another source does not.
        let mut small = picture(200, 0, GREY, one);
        small.sharpness /= 2.0;
        assert!(stays(&small, &chosen, false));
        // Other artwork is the provider's to show.
        assert!(!stays(&soft(GREY, other), &chosen, true));
    }
}
