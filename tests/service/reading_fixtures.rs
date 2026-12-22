use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::process::Command;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::support::{Api, command_output, stdout};

pub const LONG_BOOK: usize = 213;

async fn audio(path: &Path, length: usize, title: Option<&str>, manifest: Option<&Path>) {
    let mut command = Command::new("ffmpeg");
    command.args([
        "-v",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=16000:cl=mono",
    ]);
    if let Some(tags) = manifest {
        command
            .args(["-f", "ffmetadata", "-i"])
            .arg(tags)
            .args(["-map_chapters", "1"]);
    }
    if let Some(title) = title {
        command.args(["-metadata", &format!("title={title}")]);
    }
    command
        .args(["-t", &length.to_string(), "-c:a", "aac"])
        .arg(path);
    stdout(
        command_output(command, Duration::from_secs(30)).await,
        "generate audiobook fixture",
        true,
    );
}

pub async fn make_audio(root: &Path) {
    let long = root.join("Long Story");
    fs::create_dir_all(&long).unwrap();
    let mut manifest = String::from(";FFMETADATA1\n");
    for number in 0..LONG_BOOK {
        writeln!(
            manifest,
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle=Section {}",
            number * 1000,
            (number + 1) * 1000,
            number + 1
        )
        .unwrap();
    }
    let tags = tempfile::NamedTempFile::new().unwrap();
    fs::write(tags.path(), manifest).unwrap();
    audio(
        &long.join("Long Story.m4b"),
        LONG_BOOK,
        None,
        Some(tags.path()),
    )
    .await;
    let multipart = root.join("Separately Spoken");
    fs::create_dir(&multipart).unwrap();
    audio(&multipart.join("Chapter 01.m4a"), 3, Some("Part One"), None).await;
    audio(&multipart.join("Chapter 02.m4a"), 4, Some("Part Two"), None).await;
}

pub(super) fn make_pdf(path: &Path) {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 500] >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 500] >>",
    ];
    let mut pdf = String::from("%PDF-1.7\n");
    let mut offsets = Vec::new();
    for (index, content) in objects.into_iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{content}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    pdf.push_str("xref\n0 5\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    fs::write(path, pdf).unwrap();
}

pub fn png(width: u32, height: u32) -> Vec<u8> {
    let pixel = [0xeb, 0x4c, 0x20, 0x80];
    let data = pixel.repeat((width * height) as usize);
    let mut output = Vec::new();
    PngEncoder::new(&mut output)
        .write_image(&data, width, height, ExtendedColorType::Rgba8)
        .unwrap();
    output
}

pub fn make_documents(root: &Path) {
    fs::create_dir(root).unwrap();
    make_pdf(&root.join("Printed.pdf"));
    let image = png(32, 48);
    let mut comic = ZipWriter::new(File::create(root.join("Graphic.cbz")).unwrap());
    for page in 1..=3 {
        comic
            .start_file(format!("{page:03}.png"), SimpleFileOptions::default())
            .unwrap();
        comic.write_all(&image).unwrap();
    }
    comic.finish().unwrap();
    let mut epub = ZipWriter::new(File::create(root.join("Letters.epub")).unwrap());
    for (name, data) in [
        (
            "META-INF/container.xml",
            r#"<container><rootfile full-path="OPS/package.opf"/></container>"#,
        ),
        (
            "OPS/package.opf",
            concat!(
                r#"<package><manifest><item id="a" media-type="application/xhtml+xml" href="First%20Page.xhtml"/>"#,
                r#"<item id="b" media-type="application/xhtml+xml" href="Next.xhtml"/></manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>"#
            ),
        ),
        ("OPS/First Page.xhtml", "<html><body>First</body></html>"),
        (
            "OPS/Next.xhtml",
            "<html><body>Longer text for the remaining section.</body></html>",
        ),
    ] {
        epub.start_file(name, SimpleFileOptions::default()).unwrap();
        epub.write_all(data.as_bytes()).unwrap();
    }
    epub.finish().unwrap();
}

pub async fn observe(api: &Api<'_>, item: &str, position: u64, unit: &str, extra: Value) -> Value {
    let mut body = json!({"position": position,"unit":unit});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    api.request(
        Method::PUT,
        &format!("/v1/items/{item}/progress?return_item=true"),
        Some(&body),
        200,
    )
    .await
}
