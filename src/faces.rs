//! Who is in a picture. Two small models run on the graphics chip where that is
//! faster and nothing is converted, or else on the processor: YuNet finds
//! faces and SFace turns each one into 128 numbers, which are close for two
//! pictures of one person. A face is only ever compared with the cast of its
//! own title. Anybody who is not sure enough stays without a name.
//!
//! Both models come from OpenCV Zoo: YuNet under the MIT license, SFace under
//! Apache 2.0. The files of SFace do not say with which photos it was trained.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use image::{RgbImage, imageops};
use ort::{session::Session, value::TensorRef};
use uuid::Uuid;

/// Stored with each learned face. Another model makes other numbers.
pub(crate) const VERSION: &str = "sface-2021dec";
const ZOO: &str = "https://media.githubusercontent.com/media/opencv/opencv_zoo/eb9f4f2d4b79b58e5513b5d25d5f0243a8357bf4/models";
/// Name, address below the zoo, size and checksum.
const MODELS: [(&str, &str, usize, &str); 2] = [
    (
        "yunet.onnx",
        "face_detection_yunet/face_detection_yunet_2023mar.onnx",
        232_589,
        "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4",
    ),
    (
        "sface.onnx",
        "face_recognition_sface/face_recognition_sface_2021dec.onnx",
        38_696_353,
        "0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79",
    ),
];

/// The side of the picture that the detector reads.
const SIDE: u32 = 640;
const FOUND: f32 = 0.8;
/// The overlap at which two finds are one face.
const SAME: f32 = 0.3;
/// Smaller faces say too little. In parts of the picture's width.
const SMALLEST: f32 = 40. / 960.;
/// The same in the small pictures of the seek bar.
pub(crate) const SMALLEST_ROUGH: f32 = 32. / 320.;

pub(crate) const WIDTH: usize = 128;
/// One face as SFace sees it, with the length 1.
pub(crate) type Face = [f32; WIDTH];

/// A name needs this likeness. Two pictures of different people stay below it.
const LIKE: f32 = 0.45;
/// And it must be ahead of the next person by this.
const AHEAD: f32 = 0.08;
/// A face teaches only with a surer likeness to the photo of the cast.
const TEACHES: f32 = 0.5;
const TEACHES_AHEAD: f32 = 0.12;
/// Learned faces of one person that are closer than this say the same.
const NEW: f32 = 0.8;
/// Learned faces of one person in one series.
pub(crate) const MOST: usize = 20;

/// Fetch the models once. They stay in the data folder.
pub(crate) async fn prepare() -> Result<PathBuf> {
    static FETCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = FETCH.lock().await;
    let dir = crate::storage::dir("models/faces/v1");
    tokio::fs::create_dir_all(&dir).await?;
    let client = crate::pinned::client()?;
    for (name, address, size, sum) in MODELS {
        crate::pinned::fetch(
            &client,
            &format!("{ZOO}/{address}"),
            size,
            sum,
            &dir.join(name),
        )
        .await?;
    }
    Ok(dir)
}

/// One face in a picture.
#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub face: Face,
    /// The middle of the face, from 0 at the left edge to 1.
    pub x: f32,
    /// The part of the picture it covers.
    size: f32,
}

/// A model on the processor, and on a graphics chip that is faster.
struct Net {
    processor: Session,
    chip: Option<(String, Session)>,
}

impl Net {
    fn load(path: &Path, sample: impl Fn(&mut Session) -> Result<Vec<f32>>) -> Result<Self> {
        let (processor, chip) = crate::sonic::small(path, sample)?;
        Ok(Self { processor, chip })
    }

    fn device(&self) -> &str {
        self.chip.as_ref().map_or("cpu", |(name, _)| name)
    }

    /// Conversions go first on the chip. One that fails is not asked again.
    fn run<T>(&mut self, work: impl Fn(&mut Session) -> Result<T>) -> Result<T> {
        if let Some((name, chip)) = &mut self.chip
            && crate::accelerator::active_jobs() == 0
        {
            match work(chip) {
                Ok(done) => return Ok(done),
                Err(error) => {
                    tracing::warn!(device = name, %error, "faces go on on the processor");
                    self.chip = None;
                }
            }
        }
        work(&mut self.processor)
    }
}

pub(crate) struct Models {
    finder: Net,
    reader: Net,
}

/// The models of the last look, for the next one.
static KEPT: Mutex<Option<(Instant, Models)>> = Mutex::new(None);

/// Give the models back after a look.
pub(crate) fn keep(models: Models) {
    *KEPT.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), models));
}

/// Let the models go when nobody has asked for a while.
pub(crate) fn unload() {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if kept
        .as_ref()
        .is_some_and(|(at, _)| at.elapsed() > Duration::from_secs(900))
    {
        *kept = None;
    }
}

#[derive(Clone, Copy, Debug)]
struct Found {
    /// Left, top, width and height.
    area: [f32; 4],
    /// Both eyes, the nose and both corners of the mouth.
    marks: [[f32; 2]; 5],
    score: f32,
}

impl Models {
    pub(crate) fn load(dir: &Path) -> Result<Self> {
        let kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some((_, models)) = kept {
            return Ok(models);
        }
        // Something soft with edges, to compare a chip with the processor.
        let sample = |side: u32| {
            let picture = RgbImage::from_fn(side, side, |x, y| {
                let near = x.abs_diff(side / 2) + y.abs_diff(side / 2) < side / 4;
                image::Rgb([
                    (x * 255 / side) as u8,
                    (y * 255 / side) as u8,
                    200 * u8::from(near),
                ])
            });
            planes(&picture, side as usize, false)
        };
        let (large, small) = (sample(SIDE), sample(STRAIGHT));
        let models = Self {
            finder: Net::load(&dir.join(MODELS[0].0), |net| all(net, SIDE, &large))?,
            reader: Net::load(&dir.join(MODELS[1].0), |net| all(net, STRAIGHT, &small))?,
        };
        tracing::info!(
            finder = models.finder.device(),
            reader = models.reader.device(),
            "face models are ready"
        );
        Ok(models)
    }

    /// Every face of a picture that is large enough to compare.
    pub(crate) fn read(&mut self, picture: &RgbImage) -> Result<Vec<Seen>> {
        self.read_from(picture, SMALLEST)
    }

    /// The same for faces from another size on, in parts of the picture's width.
    pub(crate) fn read_from(&mut self, picture: &RgbImage, smallest: f32) -> Result<Vec<Seen>> {
        let (width, height) = (picture.width() as f32, picture.height() as f32);
        ensure!(width > 0. && height > 0., "empty picture");
        self.find(picture)?
            .into_iter()
            .filter(|found| found.area[3] >= smallest * width)
            .map(|found| {
                let [left, _, wide, high] = found.area;
                Ok(Seen {
                    face: self.describe(&straight(picture, &found.marks))?,
                    x: ((left + wide / 2.) / width).clamp(0., 1.),
                    size: wide * high / (width * height),
                })
            })
            .collect()
    }

    /// The face of a portrait: the largest one.
    pub(crate) fn portrait(&mut self, picture: &RgbImage) -> Result<Option<Face>> {
        let faces = self.read(picture)?;
        Ok(faces
            .into_iter()
            .max_by(|a, b| a.size.total_cmp(&b.size))
            .map(|seen| seen.face))
    }

    fn find(&mut self, picture: &RgbImage) -> Result<Vec<Found>> {
        let scale = SIDE as f32 / picture.width().max(picture.height()) as f32;
        let fit = |side: u32| ((side as f32 * scale).round() as u32).clamp(1, SIDE);
        let small = imageops::resize(
            picture,
            fit(picture.width()),
            fit(picture.height()),
            imageops::FilterType::Triangle,
        );
        let side = SIDE as usize;
        let input = planes(&small, side, true);
        self.finder.run(|finder| {
            let tensor = TensorRef::from_array_view(([1, 3, side, side], input.as_slice()))?;
            let out = finder.run(ort::inputs![tensor])?;
            let mut found = Vec::new();
            for stride in [8_usize, 16, 32] {
                let read = |kind: &str, per: usize| -> Result<&[f32]> {
                    let values = out
                        .get(format!("{kind}_{stride}"))
                        .context("missing face output")?
                        .try_extract_tensor::<f32>()?
                        .1;
                    let cells = side / stride;
                    ensure!(values.len() == cells * cells * per, "invalid face output");
                    Ok(values)
                };
                let (class, object) = (read("cls", 1)?, read("obj", 1)?);
                let (areas, marks) = (read("bbox", 4)?, read("kps", 10)?);
                let step = stride as f32;
                for at in 0..class.len() {
                    let score = (class[at].clamp(0., 1.) * object[at].clamp(0., 1.)).sqrt();
                    if score.is_nan() || score < FOUND {
                        continue;
                    }
                    let (column, row) =
                        ((at % (side / stride)) as f32, (at / (side / stride)) as f32);
                    let area = &areas[at * 4..][..4];
                    let (wide, high) = (area[2].exp() * step, area[3].exp() * step);
                    let points = &marks[at * 10..][..10];
                    found.push(Found {
                        area: [
                            ((column + area[0]) * step - wide / 2.) / scale,
                            ((row + area[1]) * step - high / 2.) / scale,
                            wide / scale,
                            high / scale,
                        ],
                        marks: std::array::from_fn(|n| {
                            [
                                (points[2 * n] + column) * step / scale,
                                (points[2 * n + 1] + row) * step / scale,
                            ]
                        }),
                        score,
                    });
                }
            }
            Ok(apart(found))
        })
    }

    fn describe(&mut self, face: &RgbImage) -> Result<Face> {
        let side = STRAIGHT as usize;
        let input = planes(face, side, false);
        self.reader.run(|reader| {
            let tensor = TensorRef::from_array_view(([1, 3, side, side], input.as_slice()))?;
            let out = reader.run(ort::inputs![tensor])?;
            let values = out[0].try_extract_tensor::<f32>()?.1;
            unit(values).context("invalid face numbers")
        })
    }
}

/// The colors of a picture, each a plane of its own, or blue first. What the
/// picture does not fill stays black.
fn planes(picture: &RgbImage, side: usize, blue_first: bool) -> Vec<f32> {
    let mut input = vec![0_f32; 3 * side * side];
    for (x, y, pixel) in picture.enumerate_pixels() {
        let at = y as usize * side + x as usize;
        for plane in 0..3 {
            let color = if blue_first { 2 - plane } else { plane };
            input[plane * side * side + at] = f32::from(pixel[color]);
        }
    }
    input
}

/// Everything that a model says of a picture.
fn all(net: &mut Session, side: u32, input: &[f32]) -> Result<Vec<f32>> {
    let side = side as usize;
    let tensor = TensorRef::from_array_view(([1, 3, side, side], input))?;
    let out = net.run(ort::inputs![tensor])?;
    let mut numbers = Vec::new();
    for (_, value) in out.iter() {
        numbers.extend_from_slice(value.try_extract_tensor::<f32>()?.1);
    }
    Ok(numbers)
}

/// The same numbers with the length 1.
fn unit(values: &[f32]) -> Option<Face> {
    let length = values.iter().map(|x| x * x).sum::<f32>().sqrt();
    let face: Face = values.try_into().ok()?;
    (length.is_finite() && length > 1e-6).then(|| face.map(|x| x / length))
}

/// A stored face, if it is whole.
pub(crate) fn stored(values: &[f32]) -> Option<Face> {
    unit(values)
}

/// Of several finds of one face, the surest.
fn apart(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Found> = Vec::new();
    for one in found {
        let [x, y, w, h] = one.area;
        let covered = kept.iter().any(|other| {
            let [ox, oy, ow, oh] = other.area;
            let wide = ((x + w).min(ox + ow) - x.max(ox)).max(0.);
            let high = ((y + h).min(oy + oh) - y.max(oy)).max(0.);
            let both = wide * high;
            both > SAME * (w * h + ow * oh - both)
        });
        if !covered {
            kept.push(one);
        }
    }
    kept
}

const STRAIGHT: u32 = 112;
/// Where SFace expects the marks.
const PLACES: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

/// Turn, move and scale a face so that its marks lie where SFace expects them.
fn straight(picture: &RgbImage, marks: &[[f32; 2]; 5]) -> RgbImage {
    let middle = |points: &[[f32; 2]; 5]| {
        [0, 1].map(|axis| points.iter().map(|point| point[axis]).sum::<f32>() / 5.)
    };
    // The turn and scale that bring the marks nearest to their places, and then
    // the way back. Fitting the way back itself gives a turned head another size
    // than SFace learned from.
    let (from, to) = (middle(&PLACES), middle(marks));
    let (mut along, mut across, mut size) = (0., 0., 0.);
    for (place, mark) in PLACES.iter().zip(marks) {
        let (x, y) = (place[0] - from[0], place[1] - from[1]);
        let (u, v) = (mark[0] - to[0], mark[1] - to[1]);
        along += x * u + y * v;
        across += x * v - y * u;
        size += u * u + v * v;
    }
    let back = size / (along * along + across * across).max(1e-6);
    let (a, b) = (along * back, across * back);
    let pixel = |x: i64, y: i64, channel: usize| {
        let inside = (0..i64::from(picture.width())).contains(&x)
            && (0..i64::from(picture.height())).contains(&y);
        if inside {
            f32::from(picture.get_pixel(x as u32, y as u32)[channel])
        } else {
            0.
        }
    };
    RgbImage::from_fn(STRAIGHT, STRAIGHT, |x, y| {
        let (x, y) = (x as f32 - from[0], y as f32 - from[1]);
        let (u, v) = (a * x - b * y + to[0], b * x + a * y + to[1]);
        let (left, top) = (u.floor(), v.floor());
        let (right, below) = (u - left, v - top);
        let (left, top) = (left as i64, top as i64);
        image::Rgb(std::array::from_fn(|channel| {
            let upper =
                pixel(left, top, channel) * (1. - right) + pixel(left + 1, top, channel) * right;
            let lower = pixel(left, top + 1, channel) * (1. - right)
                + pixel(left + 1, top + 1, channel) * right;
            (upper * (1. - below) + lower * below).round() as u8
        }))
    })
}

/// Somebody of the cast: the photo, and faces that were surely theirs.
#[derive(Clone, Debug)]
pub(crate) struct Person {
    pub id: Uuid,
    pub photo: Option<Face>,
    pub known: Vec<Face>,
}

fn alike(a: &Face, b: &Face) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

impl Person {
    fn by_photo(&self, face: &Face) -> f32 {
        self.photo.as_ref().map_or(-1., |photo| alike(photo, face))
    }

    /// One learned face can be a mistake or a chance likeness, so two of them
    /// must agree.
    fn like(&self, face: &Face) -> f32 {
        let (mut best, mut second) = (-1_f32, -1_f32);
        for known in &self.known {
            let like = alike(known, face);
            if like > best {
                (best, second) = (like, best);
            } else if like > second {
                second = like;
            }
        }
        second.max(self.by_photo(face))
    }
}

/// The names for the faces of one picture, as places in `people`. A person can
/// stand only once in it, so the surest face gets a name first and the others
/// choose among who is left. Of two who are too alike, neither is named.
fn matched(
    faces: usize,
    people: usize,
    like: impl Fn(usize, usize) -> f32,
    least: f32,
    ahead: f32,
) -> Vec<Option<usize>> {
    let mut names = vec![None; faces];
    let mut taken = vec![false; people];
    loop {
        let mut best: Option<(f32, usize, usize)> = None;
        for face in (0..faces).filter(|face| names[*face].is_none()) {
            let (mut first, mut second) = ((-1_f32, 0), -1_f32);
            for person in (0..people).filter(|person| !taken[*person]) {
                let score = like(face, person);
                if score > first.0 {
                    second = first.0;
                    first = (score, person);
                } else if score > second {
                    second = score;
                }
            }
            if first.0 >= least
                && first.0 - second >= ahead
                && best.is_none_or(|(score, _, _)| first.0 > score)
            {
                best = Some((first.0, face, first.1));
            }
        }
        let Some((_, face, person)) = best else {
            return names;
        };
        names[face] = Some(person);
        taken[person] = true;
    }
}

/// Two faces this alike are the start of a group.
const PAIR: f32 = 0.55;
/// All faces of two groups must be this alike on average to become one.
const WHOLE: f32 = 0.45;
/// How many of its nearest faces each face is tried with.
const NEAREST: usize = 8;
/// A face that somebody named is found again from this likeness on.
const AGAIN: f32 = 0.6;

/// Faces of a title that are surely one person.
#[derive(Clone)]
pub(crate) struct Group {
    sum: Face,
    count: usize,
    /// The pictures it is in. Nobody is twice in one.
    pictures: HashSet<usize>,
}

impl Group {
    /// The middle of its faces.
    pub(crate) fn face(&self) -> Face {
        unit(&self.sum).unwrap_or(self.sum)
    }

    fn joins(&self, other: &Self) -> bool {
        let (few, many) = if self.pictures.len() < other.pictures.len() {
            (self, other)
        } else {
            (other, self)
        };
        alike(&self.sum, &other.sum) >= WHOLE * (self.count * other.count) as f32
            && few.pictures.is_disjoint(&many.pictures)
    }

    fn take(&mut self, other: Self) {
        for (all, one) in self.sum.iter_mut().zip(other.sum) {
            *all += one;
        }
        self.count += other.count;
        self.pictures.extend(other.pictures);
    }
}

/// Join the faces of all pictures into groups. Gives the group of each face of
/// each picture, and the groups.
pub(crate) fn groups(pictures: &[&[Seen]]) -> (Vec<Vec<usize>>, Vec<Group>) {
    let faces: Vec<(usize, &Face)> = pictures
        .iter()
        .enumerate()
        .flat_map(|(at, seen)| seen.iter().map(move |one| (at, &one.face)))
        .collect();
    let mut groups: Vec<Option<Group>> = faces
        .iter()
        .map(|(at, face)| {
            Some(Group {
                sum: **face,
                count: 1,
                pictures: HashSet::from([*at]),
            })
        })
        .collect();
    // Where a group went, and at the end of the way the group itself.
    let mut into: Vec<usize> = (0..faces.len()).collect();
    let mut pairs = Vec::new();
    for (one, (picture, face)) in faces.iter().enumerate() {
        let mut near: Vec<(f32, usize)> = faces
            .iter()
            .enumerate()
            .filter(|(_, (other, _))| other != picture)
            .map(|(other, (_, with))| (alike(face, with), other))
            .filter(|(like, _)| *like >= PAIR)
            .collect();
        near.sort_by(|a, b| b.0.total_cmp(&a.0));
        pairs.extend(
            near.into_iter()
                .take(NEAREST)
                .map(|(like, other)| (like, one, other)),
        );
    }
    join(pairs, &mut groups, &mut into);
    // The nearest faces of a face are often those beside it in time, so one
    // person can still be several groups.
    let left: Vec<(usize, Face)> = groups
        .iter()
        .enumerate()
        .filter_map(|(at, group)| Some((at, group.as_ref().filter(|g| g.count > 1)?.face())))
        .collect();
    let mut pairs = Vec::new();
    for (at, (one, face)) in left.iter().enumerate() {
        for (other, with) in &left[at + 1..] {
            let like = alike(face, with);
            if like >= PAIR {
                pairs.push((like, *one, *other));
            }
        }
    }
    join(pairs, &mut groups, &mut into);

    let mut numbers = vec![usize::MAX; faces.len()];
    let mut kept = Vec::new();
    for (at, group) in groups.into_iter().enumerate() {
        if let Some(group) = group {
            numbers[at] = kept.len();
            kept.push(group);
        }
    }
    let mut face = 0;
    let of = pictures
        .iter()
        .map(|seen| {
            seen.iter()
                .map(|_| {
                    face += 1;
                    numbers[end(&mut into, face - 1)]
                })
                .collect()
        })
        .collect();
    (of, kept)
}

fn end(into: &mut [usize], mut at: usize) -> usize {
    while into[at] != at {
        into[at] = into[into[at]];
        at = into[at];
    }
    at
}

/// Join the surest pairs first.
fn join(mut pairs: Vec<(f32, usize, usize)>, groups: &mut [Option<Group>], into: &mut [usize]) {
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, one, other) in pairs {
        let (one, other) = (end(into, one), end(into, other));
        if one == other {
            continue;
        }
        if let (Some(a), Some(b)) = (&groups[one], &groups[other])
            && a.joins(b)
            && let Some(gone) = groups[other].take()
            && let Some(stays) = &mut groups[one]
        {
            stays.take(gone);
            into[other] = one;
        }
    }
}

/// A face that a person gave a name, or said to be nobody of the cast.
#[derive(Clone, Debug)]
pub(crate) struct Said {
    pub face: Face,
    pub person: Option<Uuid>,
}

/// What a person said about the face of a group.
pub(crate) fn said<'a>(face: &Face, said: &'a [Said]) -> Option<&'a Said> {
    said.iter()
        .map(|one| (alike(&one.face, face), one))
        .filter(|(like, _)| *like >= AGAIN)
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, one)| one)
}

/// The faces of a title with their names.
pub(crate) struct Named {
    /// The name and the group of each face of each picture.
    pub faces: Vec<Vec<(Option<Uuid>, usize)>>,
    /// The middle and the name of each group.
    pub groups: Vec<(Face, Option<Uuid>)>,
}

/// Name whole groups, so that a turned head gets the name of the face it
/// belongs to. A person's word counts more than a likeness. In a group that
/// is like nobody, single faces can still be sure.
pub(crate) fn name(pictures: &[&[Seen]], people: &[Person], words: &[Said]) -> Named {
    let (of, groups) = groups(pictures);
    /// How sure a name is. Someone's word is beyond any likeness.
    const WORD: f32 = 2.;
    let groups: Vec<(Face, Option<(Uuid, f32)>, bool)> = groups
        .iter()
        .map(|group| {
            let face = group.face();
            if let Some(said) = said(&face, words) {
                return (face, said.person.map(|person| (person, WORD)), true);
            }
            let like = |_: usize, person: usize| people[person].like(&face);
            let name = matched(1, people.len(), like, LIKE, AHEAD)[0];
            let name = name.map(|person| (people[person].id, people[person].like(&face)));
            (face, name, name.is_some())
        })
        .collect();
    let faces = pictures
        .iter()
        .zip(of)
        .map(|(seen, of)| {
            let mut found: Vec<(Option<Uuid>, usize)> = of
                .iter()
                .map(|group| (groups[*group].1.map(|(person, _)| person), *group))
                .collect();
            // Two groups of one name in a picture: the surer one is them.
            for one in 0..found.len() {
                let sure = |at: usize| groups[of[at]].1.map_or(0., |(_, sure)| sure);
                let beaten = found[one].0.is_some()
                    && (0..found.len()).any(|other| {
                        other != one
                            && found[other].0 == found[one].0
                            && (sure(other), one) > (sure(one), other)
                    });
                if beaten {
                    found[one].0 = None;
                }
            }
            for (at, person) in names(seen, people).into_iter().enumerate() {
                let Some(person) = person.map(|person| people[person].id) else {
                    continue;
                };
                if !groups[of[at]].2 && found.iter().all(|(name, _)| *name != Some(person)) {
                    found[at].0 = Some(person);
                }
            }
            found
        })
        .collect();
    Named {
        faces,
        groups: groups
            .into_iter()
            .map(|(face, name, _)| (face, name.map(|(person, _)| person)))
            .collect(),
    }
}

fn names(seen: &[Seen], people: &[Person]) -> Vec<Option<usize>> {
    let like = |face: usize, person: usize| people[person].like(&seen[face].face);
    matched(seen.len(), people.len(), like, LIKE, AHEAD)
}

/// The faces that may teach: sure by the photo of the cast alone, so that a
/// mistake never grows.
pub(crate) fn lessons(seen: &[Seen], people: &[Person]) -> Vec<(usize, Face)> {
    let like = |face: usize, person: usize| people[person].by_photo(&seen[face].face);
    matched(seen.len(), people.len(), like, TEACHES, TEACHES_AHEAD)
        .into_iter()
        .zip(seen)
        .filter_map(|(person, seen)| Some((person?, seen.face)))
        .collect()
}

/// Keep a face if it shows something new, such as another light or angle.
pub(crate) fn learn(known: &mut Vec<Face>, face: Face) -> bool {
    let new = known.len() < MOST && known.iter().all(|other| alike(other, &face) < NEW);
    if new {
        known.push(face);
    }
    new
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(parts: &[(usize, f32)]) -> Face {
        let mut face = [0.; WIDTH];
        for (at, value) in parts {
            face[*at] = *value;
        }
        // What is left of the length lies where nobody else has anything.
        let rest = 1. - face.iter().map(|x| x * x).sum::<f32>();
        face[WIDTH - 1] = rest.max(0.).sqrt();
        face
    }

    fn person(at: usize) -> Person {
        let mut photo = [0.; WIDTH];
        photo[at] = 1.;
        Person {
            id: Uuid::now_v7(),
            photo: Some(photo),
            known: Vec::new(),
        }
    }

    fn seen(parts: &[(usize, f32)]) -> Seen {
        Seen {
            face: face(parts),
            x: 0.5,
            size: 0.1,
        }
    }

    #[test]
    fn a_person_stands_once_in_a_picture_and_the_unsure_stay_unnamed() {
        let people = [person(0), person(1)];
        // Both are most like the first person. The surer one is them.
        let two = [seen(&[(0, 0.6), (1, 0.5)]), seen(&[(0, 0.9)])];
        assert_eq!(names(&two, &people), [Some(1), Some(0)]);
        // Too alike, and not like enough.
        assert_eq!(names(&[seen(&[(0, 0.6), (1, 0.55)])], &people), [None]);
        assert_eq!(names(&[seen(&[(0, 0.4)])], &people), [None]);
    }

    #[test]
    fn learned_faces_help_when_two_agree_and_never_teach() {
        let mut people = [person(0), person(1)];
        let turned = seen(&[(0, 0.2), (5, 0.9)]);
        people[0].known.push(face(&[(5, 0.9), (6, 0.4)]));
        assert_eq!(names(std::slice::from_ref(&turned), &people), [None]);
        people[0].known.push(face(&[(5, 0.8), (7, 0.5)]));
        assert_eq!(names(std::slice::from_ref(&turned), &people), [Some(0)]);
        assert!(lessons(&[turned], &people).is_empty());
        let sure = lessons(&[seen(&[(0, 0.7)])], &people);
        assert_eq!(sure.len(), 1);
        let mut known = Vec::new();
        assert!(learn(&mut known, sure[0].1));
        assert!(!learn(&mut known, sure[0].1));
    }

    #[test]
    fn a_side_face_gets_the_name_of_its_group() {
        let people = [person(0), person(1)];
        let front = seen(&[(0, 0.8), (5, 0.6)]);
        let half = seen(&[(0, 0.5), (5, 0.85)]);
        // By itself it is like nobody.
        let side = seen(&[(0, 0.2), (5, 0.95)]);
        let stranger = seen(&[(9, 0.99)]);
        let pictures = [
            vec![front.clone(), stranger.clone()],
            vec![half],
            vec![side.clone(), stranger],
        ];
        let pictures: Vec<&[Seen]> = pictures.iter().map(Vec::as_slice).collect();
        let first = Some(people[0].id);
        let found = name(&pictures, &people, &[]);
        assert_eq!(found.groups.len(), 2);
        let names = |found: &Named| {
            let names = found.faces.iter().map(|p| p.iter().map(|f| f.0).collect());
            names.collect::<Vec<Vec<_>>>()
        };
        assert_eq!(
            names(&found),
            [vec![first, None], vec![first], vec![first, None]]
        );
        // A person's word goes for the whole group, also that it is nobody.
        let second = Some(people[1].id);
        for person in [second, None] {
            let face = found.groups[found.faces[0][0].1].0;
            let named = name(&pictures, &people, &[Said { face, person }]);
            assert_eq!(
                names(&named),
                [vec![person, None], vec![person], vec![person, None]]
            );
        }
        // Two faces in one picture are two people, however alike.
        let twins = [front.clone(), front];
        assert_eq!(groups(&[&twins]).1.len(), 2);
    }

    #[test]
    fn a_face_is_turned_to_its_places() {
        // The marks at twice the size, moved by 20: every corner fits.
        let marks = PLACES.map(|[x, y]| [x * 2. + 20., y * 2. + 20.]);
        let picture = RgbImage::from_fn(300, 300, |x, y| image::Rgb([x as u8, y as u8, 0]));
        let face = straight(&picture, &marks);
        for (x, y) in [(10, 10), (56, 71), (100, 40)] {
            let pixel = face.get_pixel(x, y);
            assert!(pixel[0].abs_diff((x * 2 + 20) as u8) <= 1);
            assert!(pixel[1].abs_diff((y * 2 + 20) as u8) <= 1);
        }
    }

    /// Against OpenCV, by hand: a folder with the models, and pictures beside
    /// the numbers that OpenCV made of their faces.
    #[test]
    #[ignore = "needs the models and pictures in HEYA_TEST_FACES"]
    fn the_numbers_are_those_of_opencv() {
        let Some(dir) = std::env::var_os("HEYA_TEST_FACES").map(PathBuf::from) else {
            return;
        };
        let mut models = Models::load(&dir).unwrap();
        let wanted: Vec<(String, Vec<Vec<f32>>)> =
            serde_json::from_slice(&std::fs::read(dir.join("faces.json")).unwrap()).unwrap();
        let (mut all, mut missed, mut lowest) = (0, 0, 1_f32);
        for (name, faces) in wanted {
            let picture = image::open(dir.join(name)).unwrap().into_rgb8();
            let seen = models.read(&picture).unwrap();
            for face in faces {
                let face = stored(&face).unwrap();
                let best = seen
                    .iter()
                    .map(|s| alike(&s.face, &face))
                    .fold(-1., f32::max);
                all += 1;
                if best < 0.95 {
                    missed += 1;
                } else {
                    lowest = lowest.min(best);
                }
            }
        }
        println!("{all} faces, {missed} not found again, lowest likeness {lowest}");
        assert!(all > 0 && missed * 20 <= all, "{missed} of {all}");
    }
}
