//! Inspect documents without extracting archive members to disk.
mod mapping;
pub(super) use mapping::Evidence;

use std::{borrow::Cow, collections::HashMap, io::Read};

use anyhow::{Context, Result, ensure};
use percent_encoding::percent_decode_str;
use roxmltree::{Document, Node};
use serde_json::{Value, json};
use zip::ZipArchive;

use super::volume::{self, Blocking};

const XML_LIMIT: u64 = 4 << 20;
const MAX_ENTRIES: usize = 20_000;

fn xml(text: &str) -> Result<Document<'_>> {
    Ok(Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 100_000,
            ..Default::default()
        },
    )?)
}

fn text(doc: &Document<'_>, name: &str) -> Option<String> {
    doc.descendants()
        .find(|n| n.has_tag_name(name))?
        .text()
        .map(|s| s.trim().chars().take(512).collect())
}

fn values(doc: &Document<'_>, name: &str) -> Vec<String> {
    doc.descendants()
        .filter(|n| n.has_tag_name(name))
        .filter_map(|n| n.text().map(str::trim))
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .take(16)
        .map(str::to_owned)
        .collect()
}

fn member(archive: &mut ZipArchive<Blocking>, name: &str) -> Result<String> {
    let entry = archive.by_name(name)?;
    ensure!(
        entry.size() <= XML_LIMIT && entry.enclosed_name().is_some(),
        "invalid archive metadata"
    );
    let mut value = String::new();
    entry.take(XML_LIMIT + 1).read_to_string(&mut value)?;
    ensure!(value.len() as u64 <= XML_LIMIT, "oversized metadata");
    Ok(value)
}

// EPUB links are relative to the package inside the archive. Keep
// normalized resource names consistent with the native reader.
fn resource_path(base: &str, href: &str) -> Result<String> {
    let path = percent_decode_str(href.split('#').next().unwrap_or_default()).decode_utf8()?;
    ensure!(!path.contains([':', '\\', '\0']), "invalid chapter path");
    let mut parts = Vec::new();
    if !path.starts_with('/')
        && let Some((parent, _)) = base.rsplit_once('/')
    {
        parts.extend(parent.split('/'));
    }
    for part in path.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop().context("chapter outside archive")?;
            }
            _ => parts.push(part),
        }
    }
    let name = parts.join("/");
    ensure!(
        !name.is_empty() && name.len() <= 2048,
        "invalid chapter name"
    );
    Ok(name)
}

// The native reader weighs each word by its Unicode length plus a space.
// Stop counting at the archive budget. A readable book can still have
// sections with unknown weights, malformed markup or only illustrations.
fn weight(archive: &mut ZipArchive<Blocking>, href: &str, budget: &mut u64) -> Option<usize> {
    let file = archive.by_name(href).ok()?;
    let size = file.size();
    if file.enclosed_name().is_none() || size > XML_LIMIT || size > *budget {
        return None;
    }
    *budget -= size;
    let mut body = String::new();
    file.take(size + 1).read_to_string(&mut body).ok()?;
    if body.len() as u64 != size {
        return None;
    }
    let body = body.replace("&nbsp;", " ");
    let doc = xml(&body).ok()?;
    let node = doc.descendants().find(|n| n.tag_name().name() == "body")?;
    Some(
        node.descendants()
            .filter(Node::is_text)
            .filter_map(|n| n.text())
            .flat_map(str::split_whitespace)
            .map(|w| w.chars().count() + 1)
            .sum(),
    )
}

fn epub(archive: &mut ZipArchive<Blocking>) -> Result<Value> {
    let container = member(archive, "META-INF/container.xml")?;
    let doc = xml(&container)?;
    let opf = doc
        .descendants()
        .find(|n| n.has_tag_name("rootfile"))
        .and_then(|n| n.attribute("full-path"))
        .context("missing rootfile")?;
    let package = member(archive, opf)?;
    let doc = xml(&package)?;
    let manifest: HashMap<_, _> = doc
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|n| {
            Some((
                n.attribute("id")?,
                (
                    n.attribute("href")?,
                    n.attribute("media-type").unwrap_or_default(),
                ),
            ))
        })
        .collect();
    let spine = doc
        .descendants()
        .find(|n| n.has_tag_name("spine"))
        .context("missing spine")?;
    let mut sections = 0;
    let mut reading_order = Vec::new();
    let mut budget = 32 << 20;
    let mut path_budget = 1usize << 20;
    for item in spine.children().filter(|n| n.has_tag_name("itemref")) {
        let (href, media_type) = manifest
            .get(item.attribute("idref").context("missing reference")?)
            .context("unknown chapter")?;
        let location = resource_path(opf, href)?;
        ensure!(
            archive.index_for_name(&location).is_some(),
            "missing chapter"
        );
        sections += 1;
        ensure!(sections <= MAX_ENTRIES, "too many chapters");
        if media_type.contains("html")
            || (media_type.is_empty()
                && (location.ends_with(".xhtml") || location.ends_with(".html")))
        {
            path_budget = path_budget
                .checked_sub(location.len())
                .context("chapter paths too large")?;
            let chars = weight(archive, &location, &mut budget);
            reading_order.push(json!({"href":location,"chars":chars}));
        }
    }
    ensure!(sections > 0, "empty spine");
    let fixed = doc.descendants().any(|n| {
        n.attribute("property") == Some("rendition:layout") && n.text() == Some("pre-paginated")
    });
    let encrypted = if archive.index_for_name("META-INF/encryption.xml").is_some() {
        let file = member(archive, "META-INF/encryption.xml")?;
        xml(&file)?.descendants().any(|n| {
            n.has_tag_name("EncryptionMethod")
                && !matches!(
                    n.attribute("Algorithm"),
                    Some("http://www.idpf.org/2008/embedding" | "http://ns.adobe.com/pdf/enc#RC")
                )
        })
    } else {
        false
    };
    Ok(
        json!({"format":"epub","version":doc.root_element().attribute("version"),
        "title":text(&doc,"title"),"author":text(&doc,"creator"),"language":text(&doc,"language"),
        "identifier":text(&doc,"identifier"),"publisher":text(&doc,"publisher"),"date":text(&doc,"date"),
        "identifiers":values(&doc,"identifier"),"authors":values(&doc,"creator"),
        "description":text(&doc,"description"),"subject":text(&doc,"subject"),
        "sections":sections,"spine":reading_order,"fixed_layout":fixed,"direction":spine.attribute("page-progression-direction"),
        "encrypted":encrypted,"reader":(!encrypted).then_some("epub")}),
    )
}

fn image(name: &str) -> bool {
    !name.starts_with("__MACOSX/")
        && !name.split('/').any(|p| p.starts_with('.'))
        && matches!(
            name.rsplit('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp"
        )
}

fn comic(archive: &mut ZipArchive<Blocking>) -> Result<Value> {
    let mut names: Vec<_> = archive
        .file_names()
        // A name that no page can be opened by does not count.
        .filter_map(Result::ok)
        .filter(|s| image(s))
        .map(Cow::into_owned)
        .collect();
    names.sort();
    ensure!(!names.is_empty(), "no comic pages");
    let mut sizes = Vec::new();
    let mut formats = std::collections::BTreeSet::new();
    // Bound header reads across the whole archive, even for compressed images.
    let mut budget = 32 << 20;
    for name in &names {
        let file = archive.by_name(name)?;
        ensure!(file.enclosed_name().is_some(), "unsafe comic member");
        formats.insert(name.rsplit('.').next().unwrap_or("").to_ascii_lowercase());
        if budget == 0 {
            continue;
        }
        let mut bytes = Vec::new();
        file.take(budget.min(64 << 10)).read_to_end(&mut bytes)?;
        budget -= bytes.len() as u64;
        if let Ok(dim) = imagesize::blob_size(&bytes) {
            sizes.push([dim.width, dim.height]);
        }
    }
    ensure!(!sizes.is_empty(), "unreadable comic pages");
    let mut data = json!({"format":"cbz","reader":"cbz","pages":names.len(),"image_formats":formats,
        "sampled_pages":sizes.len(),"first_page_pixels":sizes[0],"largest_page_pixels":sizes.iter().max_by_key(|s|s[0].saturating_mul(s[1]))});
    let info_name = archive
        .file_names()
        .filter_map(Result::ok)
        .find(|p| p.eq_ignore_ascii_case("ComicInfo.xml"))
        .map(Cow::into_owned);
    if let Some(name) = info_name
        && let Ok(info) = member(archive, &name)
        && let Ok(doc) = xml(&info)
    {
        for (field, key) in [
            ("Title", "title"),
            ("Series", "series"),
            ("Number", "issue"),
            ("Writer", "author"),
            ("Year", "year"),
            ("LanguageISO", "language"),
            ("Manga", "manga"),
            ("Publisher", "publisher"),
            ("Summary", "description"),
            ("Genre", "subject"),
            ("GTIN", "identifier"),
        ] {
            if let Some(s) = text(&doc, field) {
                data[key] = json!(s);
            }
        }
    }
    Ok(data)
}

fn pdf(file: Blocking) -> Result<Value> {
    let doc = lopdf::Document::load_from(file)?;
    if doc.is_encrypted() {
        return Ok(json!({"format":"pdf","encrypted":true,"reader":null}));
    }
    let mut pages = doc.page_iter();
    let first = pages.next().context("no pages")?;
    let count = 1 + pages.take(100_000).count();
    ensure!(count <= 100_000, "too many pages");
    let mut data = json!({"format":"pdf","reader":"pdf","version":doc.version,"pages":count,"encrypted":false});
    if let Ok(info) = doc
        .trailer
        .get_deref(b"Info", &doc)
        .and_then(|info| info.as_dict())
    {
        for (key, field) in [
            ("Title", "title"),
            ("Author", "author"),
            ("Subject", "subject"),
            ("ISBN", "identifier"),
            ("Publisher", "publisher"),
            ("Description", "description"),
            ("Creator", "creator"),
        ] {
            if let Ok(s) = info
                .get_deref(key.as_bytes(), &doc)
                .and_then(lopdf::decode_text_string)
            {
                data[field] = json!(s.replace('\0', "").chars().take(512).collect::<String>());
            }
        }
    }
    let mut page = doc.get_dictionary(first)?;
    for _ in 0..32 {
        if let Ok(rect) = page.get_deref(b"MediaBox", &doc).and_then(|v| v.as_array()) {
            let coords: Vec<_> = rect.iter().filter_map(|v| v.as_float().ok()).collect();
            if let [x, y, a, b] = coords[..] {
                data["first_page_points"] = json!([(a - x).abs(), (b - y).abs()]);
            }
            break;
        }
        let Ok(parent) = page.get_deref(b"Parent", &doc).and_then(|p| p.as_dict()) else {
            break;
        };
        page = parent;
    }
    Ok(data)
}

fn inspect(file: Blocking, ext: &str, size: i64) -> Result<Value> {
    match ext {
        "pdf" => {
            ensure!(size <= 256 << 20, "PDF over inspection limit");
            pdf(file)
        }
        "epub" | "cbz" => {
            let mut archive = ZipArchive::new(file)?;
            ensure!(archive.len() <= MAX_ENTRIES, "too many members");
            if ext == "epub" {
                epub(&mut archive)
            } else {
                comic(&mut archive)
            }
        }
        "txt" | "fb2" => {
            let mut content = String::new();
            file.take(16 << 20).read_to_string(&mut content)?;
            ensure!(size <= 16 << 20 && !content.contains('\0'), "invalid text");
            if ext == "txt" {
                return Ok(
                    json!({"format":"text","reader":"text","characters":content.chars().count(),"lines":content.lines().count()}),
                );
            }
            let doc = xml(&content)?;
            let author = doc
                .descendants()
                .find(|n| n.has_tag_name("author"))
                .map(|n| {
                    n.children()
                        .filter(Node::is_element)
                        .filter_map(|c| c.text())
                        .collect::<Vec<_>>()
                        .join(" ")
                });
            Ok(
                json!({"format":"fb2","reader":null,"title":text(&doc,"book-title"),"author":author,
                "identifier":text(&doc,"isbn"),"publisher":text(&doc,"publisher"),"year":text(&doc,"year"),
                "description":text(&doc,"annotation"),"subject":text(&doc,"genre"),
                "language":text(&doc,"lang"),"sections":doc.descendants().filter(|n|n.has_tag_name("section")).count()}),
            )
        }
        "mobi" | "azw3" => {
            let mut bytes = Vec::new();
            file.take(XML_LIMIT).read_to_end(&mut bytes)?;
            ensure!(bytes.get(60..68) == Some(b"BOOKMOBI"), "invalid MOBI");
            let number = |pos: usize| -> Option<usize> {
                Some(u32::from_be_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize)
            };
            let base = number(78).context("missing record")?;
            ensure!(
                bytes.get(base + 16..base + 20) == Some(b"MOBI"),
                "invalid MOBI header"
            );
            let title = number(base + 84)
                .zip(number(base + 88))
                .and_then(|(start, len)| bytes.get(base + start..base + start + len.min(512)))
                .map(|s| String::from_utf8_lossy(s).replace('\0', ""));
            Ok(
                json!({"format":ext,"reader":null,"title":title,"text_bytes":number(base+4),
                "version":number(base+36),"encrypted":bytes.get(base+12..base+14)!=Some(&[0,0])}),
            )
        }
        _ => anyhow::bail!("unknown book format"),
    }
}

fn describe(mut probe: Value, size: i64) -> Value {
    // Keep the scanner's format and reader values. The native reader supports a subset.
    let reason = if probe.get("error").is_some() {
        Some("invalid_document")
    } else if probe["encrypted"] == true {
        Some("encrypted")
    } else if !(1..=256 * 1024 * 1024).contains(&size) {
        Some("file_too_large")
    } else if matches!(probe["reader"].as_str(), Some("epub" | "pdf" | "cbz")) {
        None
    } else {
        Some("unsupported_format")
    };
    if let Some(reason) = reason {
        probe["reader_unavailable"] = json!(reason);
    }
    probe
}

pub async fn read(file: &volume::File, size: i64) -> Result<Value> {
    let ext = file
        .target()
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "cbr" | "cb7" | "cbt") {
        // RAR and 7z listings need a seekable file. bsdtar cannot read a URL.
        let volume::MediaInput::Path(path) = file.input().await? else {
            anyhow::bail!("RAR, 7z and tar comics need local storage");
        };
        let mut cmd = tokio::process::Command::new("bsdtar");
        cmd.arg("-tf").arg(&path);
        let Some(list) = super::probe::output(cmd, 4 << 20).await? else {
            return Ok(describe(
                json!({"format":ext,"error":"invalid_comic"}),
                size,
            ));
        };
        let pages = String::from_utf8_lossy(&list)
            .lines()
            .filter(|s| image(s))
            .count();
        if pages == 0 || pages > MAX_ENTRIES {
            return Ok(describe(
                json!({"format":ext,"error":"invalid_comic"}),
                size,
            ));
        }
        return Ok(describe(
            json!({"format":ext,"pages":pages,"reader":null}),
            size,
        ));
    }
    // An offline drive is a scan failure. Corrupt document data is a file result.
    let reader = file.blocking().await?;
    tokio::task::spawn_blocking(move || {
        let probe = match inspect(reader, &ext, size) {
            Err(error) if volume::unreachable(&error) => return Err(error),
            probe => probe.unwrap_or_else(|_| json!({"format":ext,"error":"invalid_document"})),
        };
        Ok(describe(probe, size))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spine_names_are_archive_relative_and_cannot_escape() {
        assert_eq!(
            resource_path("Books/OPS/book.opf", "../Text/A%20B.xhtml#intro").unwrap(),
            "Books/Text/A B.xhtml"
        );
        assert!(resource_path("book.opf", "%2e%2e/outside").is_err());
        assert!(resource_path("book.opf", "https://example.test/").is_err());
    }
}
