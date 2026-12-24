//! A representative picture of a video that has no artwork of its own.
use std::path::Path;

use sqlx::PgPool;
use uuid::Uuid;

use super::{Profile, plan, render};
use crate::{
    accelerator,
    http::files::{self, LocalFile},
    library::inventory::facts,
};

/// Positions to try, in percent of the length. The first are the ones wanted;
/// the later ones serve a file that opens on a long black or plain stretch.
const POSITIONS: [u64; 5] = [12, 18, 30, 50, 70];

pub(in crate::http) enum StillError {
    /// The file cannot be read now, or is not inspected yet.
    Unavailable,
    /// FFmpeg made no picture of the file.
    Failed,
}

/// A JPEG frame up to 480 pixels wide, from the frame grabber of the seek
/// preview. Dark and blank frames are passed over. The caller checks access.
pub(in crate::http) async fn still(
    pool: &PgPool,
    id: Uuid,
    file: &LocalFile,
) -> Result<Vec<u8>, StillError> {
    let unavailable = |_| StillError::Unavailable;
    let mut conn = pool.acquire().await.map_err(unavailable)?;
    let probe = facts::load(&mut conn, &[id])
        .await
        .map_err(|_| StillError::Unavailable)?
        .remove(&id)
        .ok_or(StillError::Unavailable)?
        .probe;
    drop(conn);
    let extension = Path::new(&file.path)
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or("");
    let plan = plan::decide(
        &probe,
        &Profile::default(),
        extension,
        &crate::rights::Limits::NONE,
    )
    .map_err(|_| StillError::Failed)?;
    let video = plan.video.ok_or(StillError::Failed)?;
    let input = files::input(pool, file)
        .await
        .map_err(|_| StillError::Unavailable)?;
    let mut best: Option<(f64, Vec<u8>)> = None;
    let mut busy = false;
    for percent in POSITIONS {
        let at = plan.duration_ms * percent / 100;
        let frame = match render::preview(&input, at, video, &plan.workload).await {
            Ok(frame) => frame,
            // A broken file fails everywhere, and a busy server stays busy.
            // Do not read the file five times.
            Err(error) => {
                if error.to_string() != accelerator::NO_PIPELINE_LEFT {
                    busy = true;
                }
                break;
            }
        };
        let Some((detail, plain)) = judge(&frame) else {
            continue;
        };
        if !plain {
            best = Some((detail, frame));
            break;
        }
        if best.as_ref().is_none_or(|(other, _)| detail > *other) {
            best = Some((detail, frame));
        }
    }
    // The file must still be the one that was scanned.
    files::open(pool, file)
        .await
        .map_err(|_| StillError::Unavailable)?;
    best.map(|(_, frame)| frame).ok_or(if busy {
        StillError::Unavailable
    } else {
        StillError::Failed
    })
}

/// How much a frame shows, as the spread of its brightness, and whether it is
/// too dark or too even to stand for the video.
fn judge(jpeg: &[u8]) -> Option<(f64, bool)> {
    let image = image::load_from_memory(jpeg).ok()?.into_luma8();
    let count = f64::from(image.width()) * f64::from(image.height());
    if count == 0. {
        return None;
    }
    let (sum, squares) = image.pixels().fold((0., 0.), |(sum, squares), pixel| {
        let value = f64::from(pixel[0]);
        (sum + value, squares + value * value)
    });
    let mean: f64 = sum / count;
    let spread = (squares / count - mean * mean).max(0.).sqrt();
    Some((spread, mean < 28. || spread < 12.))
}
