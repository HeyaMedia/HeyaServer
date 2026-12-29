use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Cursor, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use axum::{Router, serve::Listener};
use image::{ImageBuffer, ImageFormat, Rgb, Rgba};
use reqwest::{Client, Method, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use tokio_rustls::server::TlsStream;
use uuid::Uuid;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::play_tracks::ffmpeg;
use super::support::{Api, Postgres, Service, command_output, eventually, stdout};

fn path(file: &Path) -> &str {
    file.to_str().unwrap()
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    ImageBuffer::from_pixel(width, height, Rgba([235_u8, 76, 32, 128]))
        .write_to(&mut output, ImageFormat::Png)
        .unwrap();
    output.into_inner()
}

fn jpeg() -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    let picture = ImageBuffer::from_fn(1600, 900, |x, y| {
        Rgb([
            ((x / 8 + y / 16) % 256) as u8,
            (y % 256) as u8,
            (x % 256) as u8,
        ])
    });
    picture.write_to(&mut output, ImageFormat::Jpeg).unwrap();
    output.into_inner()
}

fn webp(bytes: &[u8]) -> (u32, u32, bool, &[u8]) {
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WEBP");
    let mut offset = 12;
    while offset < bytes.len() {
        let chunk = &bytes[offset..offset + 4];
        let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let payload = offset + 8;
        match chunk {
            b"VP8L" => {
                assert_eq!(bytes[payload], 0x2f);
                let size = u32::from_le_bytes(bytes[payload + 1..payload + 5].try_into().unwrap());
                return (
                    (size & 0x3fff) + 1,
                    ((size >> 14) & 0x3fff) + 1,
                    size & (1 << 28) != 0,
                    chunk,
                );
            }
            b"VP8 " => {
                assert_eq!(&bytes[payload + 3..payload + 6], b"\x9d\x01\x2a");
                let size = u32::from_le_bytes(bytes[payload + 6..payload + 10].try_into().unwrap());
                return (size & 0x3fff, (size >> 16) & 0x3fff, false, chunk);
            }
            _ => offset = payload + len + len % 2,
        }
    }
    panic!("missing image chunk");
}

fn with_cover(source: &[u8], cover: &[u8], title: &str, number: &str) -> Vec<u8> {
    fn frame(out: &mut Vec<u8>, name: &str, parts: &[&[u8]]) {
        out.extend_from_slice(name.as_bytes());
        let size = parts.iter().map(|part| part.len()).sum::<usize>();
        out.extend_from_slice(&u32::try_from(size).unwrap().to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        for part in parts {
            out.extend_from_slice(part);
        }
    }
    let audio = if source.starts_with(b"ID3") {
        let size = source[6..10]
            .iter()
            .fold(0, |n, &b| (n << 7) + usize::from(b));
        &source[10 + size..]
    } else {
        source
    };
    let mut body = Vec::new();
    for (name, value) in [
        ("TPE1", "Fixture Band"),
        ("TPE2", "Fixture Band"),
        ("TALB", "Shared Cover"),
        ("TIT2", title),
        ("TRCK", number),
        ("TYER", "2001"),
    ] {
        frame(&mut body, name, &[b"\0", value.as_bytes()]);
    }
    frame(&mut body, "APIC", &[b"\0image/png\0\x03\0", cover]);
    let mut result = b"ID3\x03\0\0".to_vec();
    result.extend([21, 14, 7, 0].map(|shift| ((body.len() >> shift) & 127) as u8));
    result.extend(body);
    result.extend_from_slice(audio);
    result
}

fn book(file: &Path) {
    let mut zip = ZipWriter::new(fs::File::create(file).unwrap());
    let cover = png(250, 375);
    for (name, content) in [
        ("META-INF/container.xml", br#"<container><rootfiles><rootfile full-path="OEBPS/book.opf"/></rootfiles></container>"#.as_slice()),
        ("OEBPS/book.opf", br#"<package version="3.0"><metadata><title>Embedded</title></metadata><manifest><item id="cover" href="cover%20art.png" media-type="image/png" properties="cover-image"/><item id="page" href="page.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="page"/></spine></package>"#.as_slice()),
        ("OEBPS/cover art.png", &cover),
        ("OEBPS/page.xhtml", b"<html><body>Fixture</body></html>"),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(content).unwrap();
    }
    zip.finish().unwrap();
}

struct Tls {
    socket: TcpListener,
    acceptor: TlsAcceptor,
}

impl Listener for Tls {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (socket, addr) = Listener::accept(&mut self.socket).await;
            if let Ok(Ok(stream)) =
                timeout(Duration::from_secs(3), self.acceptor.accept(socket)).await
            {
                return (stream, addr);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.socket.local_addr()
    }
}

struct Photos {
    origin: String,
    ca: PathBuf,
    data: Arc<PhotoData>,
    task: JoinHandle<()>,
}

struct PhotoData {
    origin: String,
    photo: Vec<u8>,
    calls: Mutex<BTreeMap<String, usize>>,
}

async fn photos(
    State(state): State<Arc<PhotoData>>,
    uri: Uri,
    headers: header::HeaderMap,
) -> Response {
    assert!(!headers.contains_key(header::AUTHORIZATION));
    let path = uri.path();
    *state
        .calls
        .lock()
        .unwrap()
        .entry(path.to_owned())
        .or_default() += 1;
    if path.ends_with("/redirect.jpg") {
        return (
            axum::http::StatusCode::FOUND,
            [(header::LOCATION, format!("{}/hidden", state.origin))],
        )
            .into_response();
    }
    if path.ends_with("/square.jpg") {
        return ([(header::CONTENT_TYPE, "image/png")], png(600, 600)).into_response();
    }
    assert!(
        path.ends_with("/photo.jpg") || path.ends_with("/backdrop.jpg"),
        "{path}"
    );
    sleep(Duration::from_millis(50)).await;
    ([(header::CONTENT_TYPE, "image/jpeg")], state.photo.clone()).into_response()
}

async fn openssl(args: &[&str]) {
    let mut command = Command::new("openssl");
    command.args(args);
    stdout(
        command_output(command, Duration::from_secs(20)).await,
        "create artwork fixture certificates",
        true,
    );
}

impl Photos {
    async fn start(directory: &Path) -> Self {
        let file = |name| directory.join(name);
        let ca = file("ca.pem");
        let ca_key = file("ca.key");
        let cert = file("provider.pem");
        let crt_key = file("provider.key");
        let csr = file("provider.csr");
        let ext = file("provider.ext");
        fs::write(
            &ext,
            "subjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n",
        )
        .unwrap();
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=Heya Artwork Fixture Root",
            "-keyout",
            path(&ca_key),
            "-out",
            path(&ca),
        ])
        .await;
        openssl(&[
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=127.0.0.1",
            "-keyout",
            path(&crt_key),
            "-out",
            path(&csr),
        ])
        .await;
        openssl(&[
            "x509",
            "-req",
            "-in",
            path(&csr),
            "-CA",
            path(&ca),
            "-CAkey",
            path(&ca_key),
            "-CAcreateserial",
            "-days",
            "1",
            "-extfile",
            path(&ext),
            "-out",
            path(&cert),
        ])
        .await;
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_file(cert).unwrap()],
                PrivateKeyDer::from_pem_file(crt_key).unwrap(),
            )
            .unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("https://{}", socket.local_addr().unwrap());
        let data = Arc::new(PhotoData {
            origin: origin.clone(),
            photo: jpeg(),
            calls: Mutex::default(),
        });
        let service = Router::new().fallback(photos).with_state(data.clone());
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let task = tokio::spawn(async move {
            axum::serve(Tls { socket, acceptor }, service)
                .await
                .unwrap()
        });
        Self {
            origin,
            ca,
            data,
            task,
        }
    }

    fn count(&self, path: &str) -> usize {
        self.data
            .calls
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or_default()
    }
    fn downloads(&self, name: &str) -> usize {
        self.data
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with(name))
            .map(|(_, hits)| hits)
            .sum()
    }
}

impl Drop for Photos {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Items {
    movie: Uuid,
    text: Uuid,
    book: Uuid,
    alice: Value,
    bob: Value,
}

async fn media_id(db: &PgPool, sql: &'static str) -> Uuid {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

async fn setup(service: &Service, db: &PgPool, directory: &Path) -> Items {
    let movie = directory.join("source.mp4");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x180:d=2",
            "-c:v",
            "libx264",
            "-threads:v",
            "2",
        ],
        &movie,
    )
    .await;
    let movies = directory.join("Movies");
    for name in ["Provider", "Text"] {
        let folder = movies.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::copy(&movie, folder.join(format!("{name} (2020).mp4"))).unwrap();
    }
    fs::write(movies.join("Text/poster.jpg"), b"POSTER").unwrap();
    fs::write(movies.join("Provider/logo.png"), png(200, 80)).unwrap();
    fs::write(
        movies.join("Provider/Provider (2020)-thumb.png"),
        png(180, 90),
    )
    .unwrap();
    let books = directory.join("Books");
    fs::create_dir(&books).unwrap();
    book(&books.join("Embedded.epub"));
    let music = directory.join("Music");
    let album = music.join("Fixture Band/Shared Cover");
    fs::create_dir_all(&album).unwrap();
    let sine = directory.join("sine.mp3");
    ffmpeg(
        &["-f", "lavfi", "-i", "sine=440:d=1", "-c:a", "libmp3lame"],
        &sine,
    )
    .await;
    let audio = fs::read(sine).unwrap();
    let cover = png(300, 300);
    for (number, title) in [("1", "One"), ("2", "Two")] {
        fs::write(
            album.join(format!("0{number} {title}.mp3")),
            with_cover(&audio, &cover, title, number),
        )
        .unwrap();
    }
    for (label, kind, root) in [
        ("films", "movies", movies),
        ("books", "books", books),
        ("songs", "music", music),
    ] {
        service
            .cli(&["library", "add", label, kind, path(&root)])
            .await;
        service.cli(&["library", "scan", label]).await;
    }
    let movie = media_id(db, "SELECT id FROM entities WHERE title='Provider'").await;
    let text = media_id(db, "SELECT id FROM entities WHERE title='Text'").await;
    let book = media_id(db, "SELECT id FROM entities WHERE kind='book'").await;
    sqlx::query("INSERT INTO entity_metadata(entity_id,provider_entity_key,match_state,language) VALUES($1,$2,'ready','en-US')
        ON CONFLICT (entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
        match_state=excluded.match_state, language=excluded.language")
        .bind(movie).bind(Uuid::new_v4()).execute(db).await.unwrap();
    for (key, value) in [
        (
            "artwork_poster",
            "https://image.tmdb.org/t/p/w342/photo.jpg",
        ),
        (
            "artwork_backdrop",
            "https://image.tmdb.org/t/p/w1280/backdrop.jpg",
        ),
    ] {
        sqlx::query("INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,$1,$2,$3)")
            .bind(movie)
            .bind(key)
            .bind(value)
            .execute(db)
            .await
            .unwrap();
    }
    // This movie has no still of its own, so the provider is asked for one.
    sqlx::query("INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,$1,'artwork_still',$2)")
        .bind(text)
        .bind("https://image.tmdb.org/t/p/w780/redirect.jpg")
        .execute(db)
        .await
        .unwrap();
    let alice = service.account("artwork", "films").await;
    service.cli(&["user", "grant", "artwork", "books"]).await;
    service.cli(&["user", "grant", "artwork", "songs"]).await;
    let bob = service.account("reader", "books").await;
    Items {
        movie,
        text,
        book,
        alice,
        bob,
    }
}

struct Http {
    client: Client,
    origin: String,
}

impl Http {
    fn new(origin: String) -> Self {
        assert!(!matches!(
            reqwest::Url::parse(&origin).unwrap().port(),
            Some(3070 | 3071)
        ));
        Self {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap(),
            origin,
        }
    }

    async fn get(
        &self,
        path: &str,
        status: u16,
        token: Option<&str>,
        tag: Option<&str>,
    ) -> (Vec<u8>, header::HeaderMap) {
        let mut req = self.client.get(format!("{}{path}", self.origin));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if let Some(tag) = tag {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        let reply = req.send().await.unwrap();
        let code = reply.status();
        let headers = reply.headers().clone();
        let body = reply.bytes().await.unwrap();
        assert_eq!(
            code,
            status,
            "{path}: {}",
            String::from_utf8_lossy(&body[..body.len().min(150)])
        );
        (body.to_vec(), headers)
    }
}

fn prefix(id: Uuid) -> String {
    id.simple().to_string()[..8].to_owned()
}

fn folder(parent: &Path, id: Uuid) -> PathBuf {
    let end = format!("[{}]", prefix(id));
    let found: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .map(|child| child.unwrap().path())
        .filter(|entry| path(entry).ends_with(&end))
        .collect();
    assert_eq!(found.len(), 1, "{parent:?} {id}");
    found.into_iter().next().unwrap()
}

struct ArtworkRow {
    source: String,
    digest: String,
    original: String,
    alias: String,
}

fn manifest(item: &Path) -> (Uuid, BTreeMap<String, ArtworkRow>) {
    let body = fs::read_to_string(item.join("manifest.tsv")).unwrap();
    let mut lines = body.lines();
    let (version, owner) = lines.next().unwrap().split_once('\t').unwrap();
    assert_eq!(version, "heya-artwork-v1");
    let rows = lines
        .map(|line| {
            let fields: Vec<_> = line.split('\t').collect();
            let [stem, source, digest, original, alias] = fields.as_slice() else {
                panic!("expected five artwork fields in {line:?}");
            };
            assert_eq!(digest.len(), 64);
            assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
            (
                (*stem).to_owned(),
                ArtworkRow {
                    source: percent_encoding::percent_decode_str(source)
                        .decode_utf8()
                        .unwrap()
                        .into_owned(),
                    digest: (*digest).to_owned(),
                    original: (*original).to_owned(),
                    alias: (*alias).to_owned(),
                },
            )
        })
        .collect();
    (owner.parse().unwrap(), rows)
}

async fn title(db: &PgPool, movie: Uuid, name: &str) {
    sqlx::query(
        "UPDATE entities SET display_title=$2,sort_title=lower($2),changed_at=now() WHERE id=$1",
    )
    .bind(movie)
    .bind(name)
    .execute(db)
    .await
    .unwrap();
}

async fn verify(
    service: &Service,
    db: &PgPool,
    art: &Path,
    ids: &Items,
    fixture: &Photos,
) -> BTreeMap<u32, Vec<u8>> {
    let server = service.start("serve").await;
    let alice = Api::login(service, &server, &ids.alice).await;
    let bob = Api::login(service, &server, &ids.bob).await;
    let token = Some(alice.session_token());
    let limited = Some(bob.session_token());
    let http = Http::new(server.url(""));
    let path = format!("/v1/items/{}/artwork/", ids.movie);
    let (photo, _) = http.get(&format!("{path}backdrop"), 200, token, None).await;
    assert_eq!(webp(&photo), (1280, 720, false, b"VP8 ".as_slice()));
    assert!(photo.len() < 280_000);
    let spec: Value =
        serde_json::from_slice(&http.get("/openapi.json", 200, None, None).await.0).unwrap();
    let route = &spec["paths"]["/v1/items/{id}/artwork/{role}"]["get"];
    let parameters: BTreeSet<_> = route["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| part["name"].as_str().unwrap())
        .collect();
    assert!(BTreeSet::from(["id", "role", "w", "v"]).is_subset(&parameters));
    assert!(
        route["responses"]["200"]["content"]
            .get("image/webp")
            .is_some()
    );
    for code in ["200", "304", "400", "404"] {
        assert!(route["responses"].get(code).is_some());
    }
    http.get(&format!("{path}poster"), 401, None, None).await;
    let denied = http
        .get(&format!("{path}poster"), 404, limited, None)
        .await
        .0;
    assert_eq!(
        denied,
        http.get(
            &format!("/v1/items/{}/artwork/poster", Uuid::new_v4()),
            404,
            limited,
            None
        )
        .await
        .0
    );
    for target in [
        format!("{path}invalid"),
        format!("{path}poster?url=https://example.invalid/image.jpg"),
    ] {
        let body: Value =
            serde_json::from_slice(&http.get(&target, 400, token, None).await.0).unwrap();
        assert_eq!(body["code"], "invalid_input");
    }
    let rev = hex::encode(Sha256::digest(
        b"poster\nhttps://image.tmdb.org/t/p/w342/photo.jpg",
    ));
    let poster = format!("{path}poster?w=235&v={}", &rev[..12]);
    let fetch = || http.get(&poster, 200, token, None);
    let ((small, headers), (two, _), (three, _), (four, _)) =
        tokio::join!(fetch(), fetch(), fetch(), fetch());
    assert_eq!(small, two);
    assert_eq!(small, three);
    assert_eq!(small, four);
    assert_eq!(fixture.count("/t/p/original/photo.jpg"), 1);
    assert_eq!(webp(&small).0, 240);
    assert_eq!(webp(&small).1, 135);
    assert_eq!(headers[header::CONTENT_TYPE], "image/webp");
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=604800, immutable"
    );
    assert_eq!(headers[header::VARY], "Authorization");
    let tag = format!("\"{}\"", hex::encode(Sha256::digest(&small)));
    assert_eq!(headers[header::ETAG], tag);
    let (body, cached) = http
        .get(&poster, 304, token, Some(&format!("\"stale\", W/{tag}")))
        .await;
    assert!(body.is_empty());
    assert_eq!(cached[header::ETAG], tag);
    assert_eq!(cached[header::VARY], "Authorization");
    let (_, stale) = http
        .get(&format!("{path}poster?w=240&v=old"), 200, token, None)
        .await;
    assert_eq!(stale[header::CACHE_CONTROL], "private, max-age=604800");
    let wrong = format!("/v1/items/{}/artwork/poster", ids.text);
    let problem: Value =
        serde_json::from_slice(&http.get(&wrong, 404, token, None).await.0).unwrap();
    assert_eq!(problem["code"], "artwork_missing");
    for (role, width, height) in [("logo", 200, 80), ("still", 180, 90)] {
        let data = http.get(&format!("{path}{role}"), 200, token, None).await.0;
        assert_eq!(webp(&data), (width, height, true, b"VP8L".as_slice()));
    }
    // A file beside the movie comes before the provider.
    assert_eq!(fixture.downloads("/redirect.jpg"), 0);
    let still = format!("/v1/items/{}/artwork/still", ids.text);
    http.get(&still, 404, token, None).await;
    for size in ["original", "w1280", "w780"] {
        assert_eq!(fixture.count(&format!("/t/p/{size}/redirect.jpg")), 1);
    }
    assert_eq!(fixture.count("/hidden"), 0);
    // The failure is remembered.
    http.get(&still, 404, token, None).await;
    assert_eq!(fixture.downloads("/redirect.jpg"), 3);
    let cover = http
        .get(
            &format!("/v1/items/{}/artwork/cover?w=160", ids.book),
            200,
            token,
            None,
        )
        .await
        .0;
    assert_eq!(webp(&cover), (160, 240, true, b"VP8L".as_slice()));
    let mut images = BTreeMap::new();
    for width in [160, 240, 320] {
        images.insert(
            width,
            http.get(&format!("{path}poster?w={width}"), 200, token, None)
                .await
                .0,
        );
    }
    assert_eq!(fixture.downloads("/photo.jpg"), 1);
    let item = art.join(format!("movies/Provider (2020) [{}]", prefix(ids.movie)));
    for name in ["poster.jpg", "backdrop.jpg"] {
        assert_eq!(fs::read(item.join(name)).unwrap(), fixture.data.photo);
    }
    let (owner, saved) = manifest(&item);
    assert_eq!(owner, ids.movie);
    assert_eq!(saved["poster"].original, "poster.jpg");
    assert_eq!(
        saved["poster"].digest,
        hex::encode(Sha256::digest(&fixture.data.photo))
    );
    assert_eq!(
        saved["poster"].source,
        "https://image.tmdb.org/t/p/w342/photo.jpg"
    );
    assert_eq!(fs::read(item.join("sizes/poster-240.webp")).unwrap(), small);
    assert_eq!(images[&240], small);
    assert_eq!(
        fs::read(item.join("sizes/backdrop-1280.webp")).unwrap(),
        photo
    );
    assert!(saved["logo"].original.is_empty());
    assert!(!item.join("logo.png").exists());
    assert!(item.join("sizes/logo-640.webp").is_file());
    assert!(item.join("sizes/still-640.webp").is_file());
    assert_eq!(
        fs::read(folder(&art.join("books"), ids.book).join("cover.png")).unwrap(),
        png(250, 375)
    );
    title(db, ids.movie, "Renamed: Movie?").await;
    let resized = http
        .get(&format!("{path}poster?w=480"), 200, token, None)
        .await
        .0;
    assert_eq!(webp(&resized).0, 480);
    let renamed = art.join(format!(
        "movies/Renamed Movie (2020) [{}]",
        prefix(ids.movie)
    ));
    assert!(!item.exists() && renamed.join("sizes/poster-480.webp").is_file());
    assert_eq!(fixture.downloads("/photo.jpg"), 1);
    tracks(&http, db, art, token).await;
    server.stop().await;
    images
}

async fn tracks(http: &Http, db: &PgPool, art: &Path, token: Option<&str>) {
    let album = media_id(db, "SELECT id FROM entities WHERE kind='album'").await;
    let artist = media_id(db, "SELECT id FROM entities WHERE kind='artist'").await;
    let tracks: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM entity_specs WHERE kind='track' ORDER BY track_number")
            .fetch_all(db)
            .await
            .unwrap();
    let [one, two]: [Uuid; 2] = tracks.try_into().unwrap();
    let cover = async |id| {
        http.get(
            &format!("/v1/items/{id}/artwork/cover?w=160"),
            200,
            token,
            None,
        )
        .await
        .0
    };
    let first = cover(two).await;
    assert_eq!(cover(album).await, first);
    assert_eq!(cover(one).await, first);
    let music = art.join("music");
    let artist = folder(&music, artist);
    let place = folder(&artist, album);
    let files: BTreeSet<_> = fs::read_dir(&place)
        .unwrap()
        .map(|child| child.unwrap().path())
        .filter(|child| child.is_file())
        .map(|file| file.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        files,
        BTreeSet::from(["cover.png".to_owned(), "manifest.tsv".to_owned()])
    );
    assert_eq!(fs::read(place.join("cover.png")).unwrap(), png(300, 300));
    let (owner, saved) = manifest(&place);
    assert_eq!(owner, album);
    assert_eq!(saved[&format!("cover [{}]", prefix(two))].alias, "cover");
    let sizes: Vec<_> = fs::read_dir(place.join("sizes"))
        .unwrap()
        .map(|child| child.unwrap().file_name())
        .collect();
    assert_eq!(sizes, ["cover-160.webp"]);
    for child in walkdir::WalkDir::new(music) {
        let child = child.unwrap();
        // An ID starts with its time, so these two can share the first signs.
        if [&artist, &place].contains(&&child.path().to_owned()) {
            continue;
        }
        for track in [one, two] {
            assert!(
                !child
                    .file_name()
                    .to_string_lossy()
                    .ends_with(&format!("[{}]", prefix(track)))
            );
        }
    }
}

async fn cleanup(service: &Service, db: &PgPool, art: &Path, movie: Uuid) {
    let gone = Uuid::new_v4();
    let stale = art.join(format!("movies/Gone (1999) [{}]", prefix(gone)));
    fs::create_dir(&stale).unwrap();
    fs::write(
        stale.join("manifest.tsv"),
        format!("heya-artwork-v1\t{gone}\n"),
    )
    .unwrap();
    fs::write(stale.join("poster.jpg"), "stale").unwrap();
    let legacy = art.join("0".repeat(64));
    fs::write(&legacy, "flat preview").unwrap();
    title(db, movie, "Swept Title").await;
    service.cli(&["cron", "run", "cleanup"]).await;
    let worker = service.start("worker").await;
    eventually("cleanup completed", async || {
        let jobs = service.json(&["cron", "list"]).await;
        jobs.as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "cleanup" && row["state"] == "completed")
            .then_some(())
    })
    .await;
    worker.stop().await;
    assert!(!stale.exists() && !legacy.exists());
    let swept = folder(&art.join("movies"), movie);
    assert_eq!(
        swept.file_name().unwrap().to_str().unwrap(),
        format!("Swept Title (2020) [{}]", prefix(movie))
    );
    assert!(swept.join("poster.jpg").is_file());
}

async fn eviction(
    mut service: Service,
    cache: &Path,
    ids: &Items,
    images: &BTreeMap<u32, Vec<u8>>,
    fixture: &Photos,
) {
    let sizes = [images[&160].len(), images[&240].len(), images[&320].len()];
    let limit = sizes.iter().sum::<usize>() - sizes.into_iter().min().unwrap();
    service.setting("HEYA_DATA_DIR", path(cache));
    service.setting("HEYA_ARTWORK_CACHE_BYTES", limit.to_string());
    let server = service.start("serve").await;
    let user = Api::login(&service, &server, &ids.alice).await;
    let http = Http::new(server.url(""));
    for width in [160, 240, 160, 320] {
        let reply = http
            .get(
                &format!("/v1/items/{}/artwork/poster?w={width}", ids.movie),
                200,
                Some(user.session_token()),
                None,
            )
            .await
            .0;
        assert_eq!(reply, images[&width]);
    }
    let item = folder(&cache.join("artwork/movies"), ids.movie);
    let files: BTreeSet<_> = fs::read_dir(item.join("sizes"))
        .unwrap()
        .map(|child| fs::read(child.unwrap().path()).unwrap())
        .collect();
    assert_eq!(files.len(), 2);
    assert!(files.iter().map(Vec::len).sum::<usize>() <= limit);
    assert_eq!(
        files,
        BTreeSet::from([images[&160].clone(), images[&320].clone()])
    );
    assert_eq!(
        fs::read(item.join("poster.jpg")).unwrap(),
        fixture.data.photo
    );
    server.stop().await;
}

/// A cover that was judged better stands while the provider gives the picture it
/// was judged against, and a file that is away is asked for again soon.
async fn judged_cover(service: &Service, db: &PgPool, directory: &Path, ids: &Items) {
    let server = service.start("serve").await;
    let alice = Api::login(service, &server, &ids.alice).await;
    let http = Http::new(server.url(""));
    let album = media_id(db, "SELECT id FROM entities WHERE kind='album'").await;
    let file = directory.join("Music/Fixture Band/Shared Cover/folder.png");
    fs::write(&file, png(900, 900)).unwrap();
    service.cli(&["library", "scan", "songs"]).await;
    let judged_against = "https://image.tmdb.org/t/p/w500/photo.jpg";
    sqlx::query("DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='artwork_cover'")
        .bind(album)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO entity_fields(field_type,ordinal,entity_id,key,value) VALUES('detail',0,$1,'artwork_cover',$2)")
        .bind(album)
        .bind(judged_against)
        .execute(db)
        .await
        .unwrap();
    let address = |body: Vec<u8>| {
        let item: Value = serde_json::from_slice(&body).unwrap();
        item["item"]["artwork"]["cover"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let item = format!("/v1/items/{album}");
    let token = Some(alice.session_token());
    let plain = address(http.get(&item, 200, token, None).await.0);
    sqlx::query(
        "INSERT INTO music_cover_choices(entity_id,library_path_id,path,instead_of)
         SELECT $1,library_path_id,path,$2 FROM library_files WHERE path LIKE '%/folder.png'",
    )
    .bind(album)
    .bind(judged_against)
    .execute(db)
    .await
    .unwrap();
    let chosen = address(http.get(&item, 200, token, None).await.0);
    assert_ne!(chosen, plain);

    // Away: the provider picture stands in, for a minute.
    let away = directory.join("folder.away");
    fs::rename(&file, &away).unwrap();
    let (stand_in, headers) = http.get(&chosen, 200, token, None).await;
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
    // The colors of the stand-in are not those of the cover.
    let asked = json!({"items":[
        {"id":album,"role":"cover"},
        {"id":ids.movie,"role":"poster"},
        {"id":Uuid::new_v4(),"role":"cover"},
        {"id":album,"role":"logo"},
    ]});
    let palettes = "/v1/artwork/palettes";
    let nothing = json!({"colors":null});
    let later = json!({"colors":null,"later":true});
    // An answer takes about a second, and a slow machine may need more for the
    // colors of the poster. They say so until they are there.
    let first = eventually("the colors of the poster", async || {
        let answer = alice
            .request(Method::POST, palettes, Some(&asked), 200)
            .await;
        assert_eq!(answer["palettes"][0], later, "{answer}");
        (answer["palettes"][1] != later).then_some(answer)
    })
    .await;
    let poster = first["palettes"][1]["colors"]
        .as_array()
        .unwrap_or_else(|| panic!("{first}"));
    assert!((1..=5).contains(&poster.len()), "{first}");
    assert_eq!(first["palettes"][2], nothing);
    assert_eq!(first["palettes"][3], nothing);
    // An account without the library learns nothing.
    let bob = Api::login(service, &server, &ids.bob).await;
    let closed = bob.request(Method::POST, palettes, Some(&asked), 200).await;
    assert_eq!(
        closed["palettes"],
        json!([nothing, nothing, nothing, nothing])
    );
    let many = json!({"items": vec![json!({"id":album,"role":"cover"}); 101]});
    let refused = alice
        .request(Method::POST, palettes, Some(&many), 400)
        .await;
    assert_eq!(refused["code"], "too_many_items");
    // Back, with the new time that a copy gives it.
    fs::rename(&away, &file).unwrap();
    fs::write(&file, png(901, 901)).unwrap();
    service.cli(&["library", "scan", "songs"]).await;
    let (own, headers) = http.get(&chosen, 200, token, None).await;
    assert_ne!(headers[header::CACHE_CONTROL], "private, max-age=60");
    assert_ne!(own, stand_in);
    let second = eventually("the colors of the cover", async || {
        let answer = alice
            .request(Method::POST, palettes, Some(&asked), 200)
            .await;
        answer["palettes"][0]["later"].is_null().then_some(answer)
    })
    .await;
    assert_eq!(second["palettes"][0]["colors"].as_array().unwrap().len(), 1);
    assert_eq!(second["palettes"][1], first["palettes"][1]);
    // The answer for one picture is the same, from the same table.
    let one = alice.get(&format!("{item}/artwork/cover/palette")).await;
    assert_eq!(one["colors"], second["palettes"][0]["colors"]);

    // A new provider cover is not shown before it has been judged. One that
    // cannot be fetched leaves the choice.
    for newer in [
        "https://example.invalid/cover.jpg",
        "https://image.tmdb.org/t/p/w500/square.jpg",
    ] {
        sqlx::query(
            "UPDATE entity_fields SET value=$2 WHERE field_type='detail' AND entity_id=$1 AND key='artwork_cover'",
        )
        .bind(album)
        .bind(newer)
        .execute(db)
        .await
        .unwrap();
        let shown = address(http.get(&item, 200, token, None).await.0);
        assert_eq!(http.get(&shown, 200, token, None).await.0, own);
        service.cli(&["library", "covers", "--apply"]).await;
    }
    // The good picture of another source has won.
    let after = address(http.get(&item, 200, token, None).await.0);
    assert!(after != chosen && after != plain);
    http.get(&after, 200, token, None).await;
    let choices: i64 = sqlx::query_scalar("SELECT count(*) FROM music_cover_choices")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(choices, 0);

    // An album without a picture has an address, from the file that could hold
    // one. No picture is an answer, and a file that is away is none.
    let bare = directory.join("Music/Bare Band/Silent/01 Quiet.mp3");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::copy(directory.join("sine.mp3"), &bare).unwrap();
    service.cli(&["library", "scan", "songs"]).await;
    let silent = media_id(
        db,
        "SELECT a.id FROM entities a JOIN entities p ON p.id=a.parent_id
         WHERE a.kind='album' AND p.title='Bare Band'",
    )
    .await;
    let shown = http
        .get(&format!("/v1/items/{silent}"), 200, token, None)
        .await
        .0;
    address(shown);
    let asked = json!({"items":[{"id":silent,"role":"cover"}]});
    let missing = directory.join("quiet.away");
    fs::rename(&bare, &missing).unwrap();
    let away = alice
        .request(Method::POST, palettes, Some(&asked), 200)
        .await;
    assert_eq!(away["palettes"], json!([{"colors":null,"later":true}]));
    fs::rename(&missing, &bare).unwrap();
    // The move changed its times, so it counts as another file until a scan.
    service.cli(&["library", "scan", "songs"]).await;
    let none = alice
        .request(Method::POST, palettes, Some(&asked), 200)
        .await;
    assert_eq!(none["palettes"], json!([nothing]));
    sqlx::query(
        "DELETE FROM entities WHERE id=$1 OR id=(SELECT parent_id FROM entities WHERE id=$1)",
    )
    .bind(silent)
    .execute(db)
    .await
    .unwrap();
    server.stop().await;
}

#[tokio::test]
#[ignore = "requires Docker, disposable PostgreSQL, FFmpeg and OpenSSL"]
async fn artwork_delivery_originals_and_eviction() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let temp = tempfile::tempdir().unwrap();
    let fixture = Photos::start(temp.path()).await;
    let data = temp.path().join("data");
    service.setting("HEYA_DATA_DIR", path(&data));
    service.setting("HEYA_ARTWORK_TEST_ORIGIN", &fixture.origin);
    service.setting("HEYA_ARTWORK_TEST_CA", path(&fixture.ca));
    service.cli(&["migrate"]).await;
    let ids = setup(&service, &db, temp.path()).await;
    let art = data.join("artwork");
    let images = verify(&service, &db, &art, &ids, &fixture).await;
    judged_cover(&service, &db, temp.path(), &ids).await;
    cleanup(&service, &db, &art, ids.movie).await;
    eviction(
        service,
        &temp.path().join("bounded"),
        &ids,
        &images,
        &fixture,
    )
    .await;
}
