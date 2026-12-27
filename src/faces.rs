//! Who is in a picture. Two small models run on the processor: YuNet finds
//! faces and SFace turns each one into 128 numbers, which are close for two
//! pictures of one person. A face is only ever compared with the cast of its
//! own title. Anybody who is not sure enough stays without a name.
//!
//! Both models come from OpenCV Zoo: YuNet under the MIT license, SFace under
//! Apache 2.0. The files of SFace do not say with which photos it was trained.
use std::path::{Path, PathBuf};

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

pub(crate) struct Models {
    finder: Session,
    reader: Session,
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
        let open = |name| crate::sonic::on_processor(&dir.join(name));
        Ok(Self {
            finder: open(MODELS[0].0)?,
            reader: open(MODELS[1].0)?,
        })
    }

    /// Every face of a picture that is large enough to compare.
    pub(crate) fn read(&mut self, picture: &RgbImage) -> Result<Vec<Seen>> {
        let (width, height) = (picture.width() as f32, picture.height() as f32);
        ensure!(width > 0. && height > 0., "empty picture");
        self.find(picture)?
            .into_iter()
            .filter(|found| found.area[3] >= SMALLEST * width)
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
        // Blue, green, red, each a plane of its own. The rest stays black.
        let mut input = vec![0_f32; 3 * side * side];
        for (x, y, pixel) in small.enumerate_pixels() {
            let at = y as usize * side + x as usize;
            for plane in 0..3 {
                input[plane * side * side + at] = f32::from(pixel[2 - plane]);
            }
        }
        let tensor = TensorRef::from_array_view(([1, 3, side, side], input.as_slice()))?;
        let out = self.finder.run(ort::inputs![tensor])?;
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
                let (column, row) = ((at % (side / stride)) as f32, (at / (side / stride)) as f32);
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
    }

    fn describe(&mut self, face: &RgbImage) -> Result<Face> {
        let side = STRAIGHT as usize;
        let mut input = vec![0_f32; 3 * side * side];
        for (x, y, pixel) in face.enumerate_pixels() {
            let at = y as usize * side + x as usize;
            for plane in 0..3 {
                input[plane * side * side + at] = f32::from(pixel[plane]);
            }
        }
        let tensor = TensorRef::from_array_view(([1, 3, side, side], input.as_slice()))?;
        let out = self.reader.run(ort::inputs![tensor])?;
        let values = out[0].try_extract_tensor::<f32>()?.1;
        unit(values).context("invalid face numbers")
    }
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

pub(crate) fn names(seen: &[Seen], people: &[Person]) -> Vec<Option<usize>> {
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
