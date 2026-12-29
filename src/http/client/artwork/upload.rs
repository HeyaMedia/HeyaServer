//! Pictures that an administrator uploaded. They are originals that no provider
//! can return, so they live apart from the artwork cache and its sweep.
use std::{collections::HashSet, io::Cursor, path::PathBuf};

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::RESIZERS;

const MAX_SIDE: u32 = 8_000;
const MAX_PIXELS: u64 = 40_000_000;

fn folder(item: Uuid) -> PathBuf {
    crate::storage::dir("uploads")
        .join("artwork")
        .join(item.to_string())
}

/// Decode the picture and write its pixels again, which drops all metadata.
/// `None` means that the input is not an accepted picture.
fn sanitize(input: &[u8]) -> Option<Vec<u8>> {
    let format = image::guess_format(input).ok()?;
    if !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    if image.has_alpha() {
        let mut output = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image.into_rgba8())
            .write_to(&mut output, ImageFormat::WebP)
            .ok()?;
        return Some(output.into_inner());
    }
    let rgb = image.into_rgb8();
    let encoded = webp::Encoder::from_rgb(rgb.as_raw(), rgb.width(), rgb.height())
        .encode_simple(false, 92.0)
        .ok()?;
    Some(encoded.to_vec())
}

/// Store a picture for one item and return the value that selects it.
/// `Ok(None)` means that the input is not an accepted picture.
pub async fn save_upload(item: Uuid, input: axum::body::Bytes) -> anyhow::Result<Option<String>> {
    crate::runtime::keeps_files()?;
    let slot = RESIZERS.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let Some(data) = sanitize(&input) else {
            return Ok(None);
        };
        let hash = hex::encode(&Sha256::digest(&data)[..16]);
        let dir = folder(item);
        std::fs::create_dir_all(&dir)?;
        let temp = tempfile::NamedTempFile::new_in(&dir)?;
        std::fs::write(temp.path(), &data)?;
        temp.persist(dir.join(format!("{hash}.webp")))?;
        Ok(Some(format!("upload:{item}/{hash}")))
    })
    .await?
}

/// Read the picture of an `upload:<item>/<hash>` value.
pub(super) async fn read(value: &str) -> Option<Vec<u8>> {
    let (item, hash) = value.strip_prefix("upload:")?.split_once('/')?;
    let item = Uuid::parse_str(item).ok()?;
    if hash.len() != 32 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    tokio::fs::read(folder(item).join(format!("{hash}.webp")))
        .await
        .ok()
}

/// Delete the uploaded pictures of an item that no choice uses now.
pub async fn prune_uploads(pool: &PgPool, item: Uuid) -> anyhow::Result<()> {
    let values: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM entity_fields WHERE field_type='edit' AND entity_id=$1 AND value LIKE 'upload:%'
         UNION ALL SELECT cover FROM lists WHERE origin='saved' AND id=$1 AND cover IS NOT NULL",
    )
    .bind(item)
    .fetch_all(pool)
    .await?;
    let used: HashSet<String> = values
        .iter()
        .filter_map(|value| value.rsplit_once('/'))
        .map(|(_, hash)| format!("{hash}.webp"))
        .collect();
    // Delete only in a folder of our own: a link could lead anywhere, also
    // into a library.
    if !tokio::fs::symlink_metadata(folder(item))
        .await
        .is_ok_and(|found| found.is_dir())
    {
        return Ok(());
    }
    let Ok(mut files) = tokio::fs::read_dir(folder(item)).await else {
        return Ok(());
    };
    while let Some(file) = files.next_entry().await? {
        if !file
            .file_name()
            .to_str()
            .is_some_and(|name| used.contains(name))
        {
            tokio::fs::remove_file(file.path()).await?;
        }
    }
    if used.is_empty() {
        // A concurrent upload keeps the folder, which then is not empty.
        let _ = tokio::fs::remove_dir(folder(item)).await;
    }
    Ok(())
}

/// Delete the upload folders of items and playlists that no longer exist.
pub async fn sweep_uploads(pool: &PgPool) -> anyhow::Result<usize> {
    let Ok(mut folders) = tokio::fs::read_dir(crate::storage::dir("uploads").join("artwork")).await
    else {
        return Ok(0);
    };
    let mut owners = Vec::new();
    while let Some(entry) = folders.next_entry().await? {
        if let Some(owner) = entry
            .file_name()
            .to_str()
            .and_then(|name| Uuid::parse_str(name).ok())
        {
            owners.push(owner);
        }
    }
    let gone: Vec<Uuid> = sqlx::query_scalar(
        "SELECT o.id FROM unnest($1::uuid[]) o(id)
         WHERE NOT EXISTS (SELECT FROM entities e WHERE e.id=o.id)
           AND NOT EXISTS (SELECT FROM lists l WHERE l.origin='saved' AND l.id=o.id)",
    )
    .bind(owners)
    .fetch_all(pool)
    .await?;
    for owner in &gone {
        tokio::fs::remove_dir_all(folder(*owner)).await?;
    }
    Ok(gone.len())
}
