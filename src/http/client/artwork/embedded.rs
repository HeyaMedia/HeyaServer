use std::{borrow::Cow, io::Read};

use lofty::{
    config::ParseOptions,
    file::{FileType, TaggedFileExt},
    picture::PictureType,
    probe::Probe,
};
use percent_encoding::percent_decode_str;
use roxmltree::Document;
use zip::ZipArchive;

use super::{MAX_SOURCE_BYTES, Original, Role};
use crate::library::{probe::LimitedFile, volume::Blocking};

const XML_LIMIT: usize = 4 << 20;

pub(super) fn render(file: Blocking, extension: &str, role: Role, width: u32) -> Option<Original> {
    let file = LimitedFile::new(file, 3 * MAX_SOURCE_BYTES);
    match extension {
        "opus" => audio(file, FileType::Opus, role, width),
        "ogg" | "oga" => {
            let probe = Probe::new(file).guess_file_type().ok()?;
            pictures(probe, role, width)
        }
        "wav" => audio(file, FileType::Wav, role, width),
        "aiff" | "aif" => audio(file, FileType::Aiff, role, width),
        "mp3" => audio(file, FileType::Mpeg, role, width),
        "flac" => audio(file, FileType::Flac, role, width),
        "mp4" | "m4a" | "m4b" | "alac" => audio(file, FileType::Mp4, role, width),
        "epub" | "cbz" => {
            let mut archive = ZipArchive::new(file).ok()?;
            if archive.len() > 20_000 {
                return None;
            }
            if extension == "epub" {
                epub(&mut archive, role, width)
            } else {
                comic(&mut archive, role, width)
            }
        }
        _ => None,
    }
}

fn audio(file: LimitedFile, kind: FileType, role: Role, width: u32) -> Option<Original> {
    pictures(Probe::with_file_type(file, kind), role, width)
}

fn pictures(probe: Probe<LimitedFile>, role: Role, width: u32) -> Option<Original> {
    let tagged = probe
        .options(ParseOptions::new().read_properties(false))
        .read()
        .ok()?;
    let mut pictures: Vec<_> = tagged
        .tags()
        .iter()
        .flat_map(|tag| tag.pictures())
        .collect();
    pictures.sort_by_key(|p| p.pic_type() != PictureType::CoverFront);
    pictures
        .into_iter()
        .filter(|picture| picture.data().len() <= MAX_SOURCE_BYTES)
        .find_map(|picture| Original::encode(picture.data().to_vec(), role, width, true))
}

fn member(archive: &mut ZipArchive<LimitedFile>, name: &str, limit: usize) -> Option<Vec<u8>> {
    let mut file = archive.by_name(name).ok()?;
    if file.is_dir() || file.enclosed_name().is_none() || file.size() > limit as u64 {
        return None;
    }
    let mut data = Vec::new();
    file.by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= limit).then_some(data)
}

fn xml(input: &[u8]) -> Option<Document<'_>> {
    Document::parse_with_options(
        std::str::from_utf8(input).ok()?,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 100_000,
            ..Default::default()
        },
    )
    .ok()
}

fn embedded_path(container: &str, href: &str) -> Option<String> {
    let href = percent_decode_str(href.split(['#', '?']).next()?)
        .decode_utf8()
        .ok()?;
    if href.is_empty() || href.starts_with('/') || href.contains(['\\', ':', '\0']) {
        return None;
    }
    let dir = container.rsplit_once('/').map_or("", |(dir, _)| dir);
    let mut parts: Vec<_> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in href.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop()?;
            }
            path => parts.push(path),
        }
    }
    Some(parts.join("/"))
}

fn epub(archive: &mut ZipArchive<LimitedFile>, role: Role, width: u32) -> Option<Original> {
    let container = member(archive, "META-INF/container.xml", XML_LIMIT)?;
    let document = xml(&container)?;
    let opf = document
        .descendants()
        .find(|node| node.has_tag_name("rootfile"))?
        .attribute("full-path")?;
    let data = member(archive, opf, XML_LIMIT)?;
    let package = xml(&data)?;
    let cover_id = package
        .descendants()
        .find(|n| n.has_tag_name("meta") && n.attribute("name") == Some("cover"))
        .and_then(|n| n.attribute("content"));
    for item in package.descendants().filter(|n| n.has_tag_name("item")) {
        let properties = item.attribute("properties").unwrap_or_default();
        if !properties
            .split_ascii_whitespace()
            .any(|p| p == "cover-image")
            && !cover_id.is_some_and(|id| item.attribute("id") == Some(id))
        {
            continue;
        }
        if let Some(path) = item
            .attribute("href")
            .and_then(|href| embedded_path(opf, href))
            && let Some(data) = member(archive, &path, MAX_SOURCE_BYTES)
            && let Some(image) = Original::encode(data, role, width, true)
        {
            return Some(image);
        }
    }
    None
}

fn comic(archive: &mut ZipArchive<LimitedFile>, role: Role, width: u32) -> Option<Original> {
    let mut pages: Vec<_> = archive
        .file_names()
        // A name that no page can be opened by does not count.
        .filter_map(Result::ok)
        .filter(|name| {
            !name.starts_with("__MACOSX/")
                && !name.split('/').any(|p| p.starts_with('.'))
                && name.rsplit_once('.').is_some_and(|(_, ext)| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp"
                    )
                })
        })
        .map(Cow::into_owned)
        .collect();
    pages.sort_unstable();
    let info = archive
        .file_names()
        .filter_map(Result::ok)
        .find(|name| name.eq_ignore_ascii_case("ComicInfo.xml"))
        .map(Cow::into_owned);
    if let Some(data) = info.and_then(|name| member(archive, &name, XML_LIMIT))
        && let Some(document) = xml(&data)
        && let Some(cover) = document
            .descendants()
            .find(|n| n.has_tag_name("Page") && n.attribute("Type") == Some("FrontCover"))
        && let Some(index) = cover
            .attribute("Image")
            .and_then(|index| index.parse::<usize>().ok())
        && let Some(name) = pages.get(index)
        && let Some(data) = member(archive, name, MAX_SOURCE_BYTES)
        && let Some(image) = Original::encode(data, role, width, true)
    {
        return Some(image);
    }
    let first = member(archive, pages.first()?, MAX_SOURCE_BYTES)?;
    Original::encode(first, role, width, true)
}
