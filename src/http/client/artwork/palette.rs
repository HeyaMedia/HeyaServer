//! Read the main colors of an item's artwork, which clients tint players with.
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;

use super::super::{Session, hidden, protected};
use super::{ArtworkPath, image_for, sources};
use crate::http::{ApiError, Problem};

/// The smallest preview width: enough pixels for its colors.
const SAMPLE_WIDTH: u32 = 96;
const MAX_COLORS: usize = 5;
/// Colors closer than this (squared RGB distance) count as one.
const MIN_DISTANCE: u32 = 56 * 56;

/// The main colors of an artwork.
#[derive(Serialize, JsonSchema)]
pub struct ArtworkPalette {
    /// Up to five `#rrggbb` colors, the most prominent first. Colorful areas
    /// rank ahead of grey ones. Empty when the artwork has no clear color.
    colors: Vec<String>,
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/items/{id}/artwork/{role}/palette",
        get_with(palette, |op| {
            protected(op)
                .id("itemArtworkPalette")
                .tag("Library")
                .summary("Read the main colors of an artwork from a granted library")
                .response::<200, Json<ArtworkPalette>>()
                .response::<400, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }),
    )
}

async fn palette(
    session: Session,
    State(pool): State<PgPool>,
    Path(ArtworkPath { id, role }): Path<ArtworkPath>,
) -> Result<Json<ArtworkPalette>, ApiError> {
    let item = sources::Item::get(&pool, id, session.user)
        .await?
        .ok_or_else(hidden)?;
    let (bytes, _) = image_for(&pool, &item, id, role, SAMPLE_WIDTH, &mut false)
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artwork_missing"))?;
    let colors = colors(&bytes)
        .into_iter()
        .map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}"))
        .collect();
    Ok(Json(ArtworkPalette { colors }))
}

/// Group the pixels by color (4 bits a channel) and rank the groups by size,
/// weighted toward colorful and bright ones. Near repeats are left out.
fn colors(input: &[u8]) -> Vec<[u8; 3]> {
    let Ok(image) = image::load_from_memory(input) else {
        return Vec::new();
    };
    let mut groups = vec![(0u32, [0u32; 3]); 4096];
    for pixel in image.into_rgb8().pixels() {
        let [r, g, b] = pixel.0;
        let key = (usize::from(r >> 4) << 8) | (usize::from(g >> 4) << 4) | usize::from(b >> 4);
        let (count, sum) = &mut groups[key];
        *count += 1;
        sum[0] += u32::from(r);
        sum[1] += u32::from(g);
        sum[2] += u32::from(b);
    }
    let mut ranked: Vec<([u8; 3], f32)> = groups
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, sum)| {
            let color = sum.map(|channel| (channel / count) as u8);
            let max = f32::from(*color.iter().max().unwrap_or(&0)) / 255.0;
            let min = f32::from(*color.iter().min().unwrap_or(&0)) / 255.0;
            let score = count as f32 * (0.12 + (max - min)) * (0.15 + max);
            (color, score)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut picked: Vec<[u8; 3]> = Vec::new();
    for (color, _) in ranked {
        if picked
            .iter()
            .all(|other| distance(*other, color) >= MIN_DISTANCE)
        {
            picked.push(color);
            if picked.len() == MAX_COLORS {
                break;
            }
        }
    }
    picked
}

fn distance(a: [u8; 3], b: [u8; 3]) -> u32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| u32::from(x.abs_diff(y)).pow(2))
        .sum()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgb, RgbImage};

    use super::colors;

    fn png(image: &RgbImage) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn colorful_areas_rank_ahead_of_larger_grey_ones() {
        // Half dark grey, a third deep blue, the rest orange.
        let image = RgbImage::from_fn(60, 60, |x, _| match x {
            0..30 => Rgb([40, 40, 44]),
            30..50 => Rgb([30, 60, 200]),
            _ => Rgb([240, 140, 30]),
        });
        let found = colors(&png(&image));
        assert_eq!(found.len(), 3);
        assert_eq!(found[0], [30, 60, 200]);
        assert_eq!(found[1], [240, 140, 30]);
        assert_eq!(found[2], [40, 40, 44]);
    }

    #[test]
    fn near_repeats_count_once_and_bad_input_has_none() {
        let image = RgbImage::from_fn(20, 20, |x, _| {
            if x % 2 == 0 {
                Rgb([200, 20, 20])
            } else {
                Rgb([210, 30, 25])
            }
        });
        assert_eq!(colors(&png(&image)).len(), 1);
        assert!(colors(b"not an image").is_empty());
    }
}
