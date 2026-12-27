use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

/// The device word of this server, which changes by itself.
const WORD: u64 = 5;

/// A share over a folder of the test. It rounds times differently from the
/// disk and keeps creation times of its own.
struct Server {
    folder: PathBuf,
    down: AtomicBool,
    lists: AtomicUsize,
    asked: AtomicUsize,
    /// Its numbers follow from those of the disk, as with Samba.
    plain: bool,
}

impl Server {
    fn new(folder: &Path) -> Arc<Self> {
        Arc::new(Self {
            folder: folder.to_owned(),
            down: AtomicBool::new(false),
            lists: AtomicUsize::new(0),
            asked: AtomicUsize::new(0),
            plain: false,
        })
    }

    fn plain(folder: &Path) -> Arc<Self> {
        let mut server = Arc::into_inner(Self::new(folder)).unwrap();
        server.plain = true;
        Arc::new(server)
    }

    fn up(&self) -> Result<(), Error> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        if self.down.load(Ordering::Relaxed) {
            return Err(gone("down"));
        }
        Ok(())
    }

    fn read(&self, path: &Path) -> Result<Stat, Error> {
        let meta = fs::symlink_metadata(self.folder.join(path))?;
        if self.plain {
            return Ok(as_share(&meta, WORD).unwrap());
        }
        let mut stat = local::stat(&meta)?;
        stat.modified_ns += 300;
        stat.created_ns = Some(1_000);
        stat.file_id = stat.file_id.map(|id| (WORD << 32) | (id & 0xffff_ffff));
        stat.device = None;
        stat.changed_ns = None;
        Ok(stat)
    }

    fn row(&self, path: &str) -> Witness {
        let stat = self.read(Path::new(path)).unwrap();
        Witness {
            path: path.to_owned(),
            content_stamp: self.stamp(Path::new(path), &stat),
            object_key: self.object_key(&stat).unwrap(),
        }
    }
}

struct Whole(Vec<u8>);

impl Handle for Whole {
    fn read_at(&self, offset: u64, len: usize) -> BoxFuture<'_, Result<Bytes, Error>> {
        Box::pin(async move {
            let from = (offset as usize).min(self.0.len());
            let to = (from + len).min(self.0.len());
            Ok(Bytes::copy_from_slice(&self.0[from..to]))
        })
    }
}

impl Remote for Server {
    fn list<'a>(&'a self, dir: &'a Path) -> BoxFuture<'a, Result<Vec<Entry>, Error>> {
        Box::pin(async move {
            self.up()?;
            self.lists.fetch_add(1, Ordering::Relaxed);
            let mut entries = Vec::new();
            for entry in fs::read_dir(self.folder.join(dir))? {
                let name = entry?.file_name();
                let stat = self.read(&dir.join(&name))?;
                entries.push(Entry {
                    name,
                    kind: stat.kind,
                    stat: Some(stat),
                });
            }
            Ok(entries)
        })
    }

    fn stat<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Stat, Error>> {
        Box::pin(async move {
            self.up()?;
            self.read(path)
        })
    }

    fn open<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<Opened, Error>> {
        Box::pin(async move {
            self.up()?;
            let stat = self.read(path)?;
            let bytes = fs::read(self.folder.join(path))?;
            Ok((Arc::new(Whole(bytes)) as Arc<dyn Handle>, stat))
        })
    }

    fn stamp(&self, _: &Path, stat: &Stat) -> String {
        format!(
            "x:{}:{}:{}",
            stat.file_id.unwrap_or_default(),
            stat.size,
            stat.modified_ns
        )
    }

    fn object_key(&self, stat: &Stat) -> Option<String> {
        Some(format!(
            "x:{}:{}",
            stat.file_id?,
            stat.created_ns.unwrap_or_default()
        ))
    }

    fn identity(&self) -> BoxFuture<'_, Result<Identity, Error>> {
        Box::pin(async move {
            self.up()?;
            Ok(Identity {
                stable: "server".into(),
                generation: "1".into(),
            })
        })
    }
}

struct Rows(Vec<Witness>);

impl Book for Rows {
    fn rows(&self, paths: Vec<String>) -> BoxFuture<'_, Result<Vec<Witness>, Error>> {
        Box::pin(async move {
            Ok(self
                .0
                .iter()
                .filter(|row| paths.contains(&row.path))
                .cloned()
                .collect())
        })
    }
}

const FILES: [&str; 4] = ["a/one.mkv", "a/two.mkv", "b/three.mkv", "b/four.mkv"];

fn folder() -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    for name in FILES {
        let path = folder.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, name).unwrap();
    }
    folder
}

fn saved(server: &Server) -> Arc<Vec<Witness>> {
    Arc::new(FILES.iter().map(|name| server.row(name)).collect())
}

async fn mirror(server: &Arc<Server>, local: &Path, scanning: bool) -> Mirror {
    let rows = saved(server);
    let scan = scanning.then(|| Scan {
        witnesses: rows.clone(),
        names: Arc::new(names(FILES)),
    });
    let id = Uuid::new_v4();
    check(id, local, rows.clone(), LIMIT).await.unwrap();
    Mirror::new(
        id,
        server.clone(),
        Arc::new(Rows(rows.to_vec())),
        local.to_owned(),
        scan,
        Some("saved".into()),
    )
    .await
    .unwrap()
}

#[test]
fn a_file_is_the_saved_one_by_inode_size_and_time() {
    let row = Witness {
        path: "a".into(),
        content_stamp: "x:21474836487:9:5000000".into(),
        object_key: "x:21474836487:77".into(),
    };
    let file = Saved::read(&row).unwrap();
    let disk = Stat {
        kind: Kind::File,
        size: 9,
        modified_ns: 5_000_300,
        changed_ns: Some(1),
        // Another creation time than the server keeps.
        created_ns: Some(123),
        arrived_ns: Some(123),
        // The inode alone, without the word that the server puts above it.
        file_id: Some(7),
        device: Some(3),
    };
    assert!(file.unchanged(&disk));
    assert!(!file.unchanged(&Stat {
        modified_ns: 5_002_000,
        ..disk
    }));
    assert!(!file.unchanged(&Stat { size: 10, ..disk }));
    assert!(!file.unchanged(&Stat {
        file_id: Some(8),
        ..disk
    }));
}

#[test]
fn only_the_scanned_folder_is_proven() {
    let right = folder();
    let server = Server::new(right.path());
    let rows = saved(&server);
    assert_eq!(prove(right.path(), &rows).map(|found| found.same), Ok(4));

    // The same names and contents, but other files.
    assert!(prove(folder().path(), &rows).is_err());

    let empty = tempfile::tempdir().unwrap();
    let reason = prove(empty.path(), &rows).unwrap_err().to_string();
    assert!(
        reason.starts_with("Of 4 saved files 0 are there"),
        "{reason}"
    );
    assert!(prove(&empty.path().join("gone"), &rows).is_err());

    // Some files replaced or retagged leave the folder the same one.
    fs::write(right.path().join("new"), "a/one.mkv").unwrap();
    fs::rename(right.path().join("new"), right.path().join("b/four.mkv")).unwrap();
    assert_eq!(prove(right.path(), &rows).map(|found| found.same), Ok(3));

    // A file that was written again in place says nothing either way.
    std::thread::sleep(Duration::from_millis(5));
    fs::write(right.path().join("a/one.mkv"), "a new tag here").unwrap();
    let reason = prove(right.path(), &rows).unwrap_err().to_string();
    assert!(reason.contains("2 are there unchanged"), "{reason}");

    // As many different files as unchanged ones refuse the folder.
    let replaced = folder();
    let rows = saved(&Server::new(replaced.path()));
    for name in ["a/one.mkv", "a/two.mkv"] {
        fs::write(replaced.path().join("new"), name).unwrap();
        fs::rename(replaced.path().join("new"), replaced.path().join(name)).unwrap();
    }
    assert!(prove(replaced.path(), &rows).is_err());
}

#[tokio::test]
async fn a_file_replaced_during_a_scan_is_the_servers_and_the_scan_goes_on() {
    let right = folder();
    let server = Server::new(right.path());
    let scan = mirror(&server, right.path(), true).await;
    fs::write(right.path().join("new"), "another file").unwrap();
    fs::rename(right.path().join("new"), right.path().join("a/one.mkv")).unwrap();
    let asked = server.asked.load(Ordering::Relaxed);
    let stat = scan.stat(Path::new("a/one.mkv")).await.unwrap();
    assert_eq!(stat, server.read(Path::new("a/one.mkv")).unwrap());
    assert_eq!(server.asked.load(Ordering::Relaxed), asked + 1);
    assert!(scan.identity().await.is_ok());
}

struct Counted {
    share: Arc<Server>,
    times: AtomicUsize,
}

impl Prepare for Counted {
    fn ready(&self) -> BoxFuture<'_, Result<Arc<dyn Remote>, Error>> {
        Box::pin(async move {
            self.times.fetch_add(1, Ordering::Relaxed);
            self.share.up()?;
            Ok(self.share.clone() as Arc<dyn Remote>)
        })
    }
}

#[tokio::test]
async fn a_known_file_opens_without_a_question_to_the_share() {
    let right = folder();
    let server = Server::new(right.path());
    let rows = saved(&server);
    server.down.store(true, Ordering::Relaxed);
    let counted = Arc::new(Counted {
        share: server.clone(),
        times: AtomicUsize::new(0),
    });
    let play = Mirror::new(
        Uuid::new_v4(),
        Arc::new(Late::new(server.clone(), counted.clone())),
        Arc::new(Rows(rows.to_vec())),
        right.path().to_owned(),
        None,
        None,
    )
    .await
    .unwrap();
    let (file, _) = play.open(Path::new("a/one.mkv")).await.unwrap();
    assert_eq!(&file.read_at(2, 3).await.unwrap()[..], b"one");
    assert_eq!(counted.times.load(Ordering::Relaxed), 0);
    assert_eq!(server.asked.load(Ordering::Relaxed), 0);
    // A program can open it by name, until another file has that name.
    let at = right.path().join("a/one.mkv");
    assert_eq!(file.near().await, Some(at.clone()));
    fs::rename(&at, right.path().join("a/old.mkv")).unwrap();
    assert_eq!(file.near().await, None);
    fs::write(&at, b"another film").unwrap();
    assert_eq!(file.near().await, None);
    fs::remove_file(&at).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(right.path().join("a/old.mkv"), &at).unwrap();
        assert_eq!(file.near().await, None);
        fs::remove_file(&at).unwrap();
    }
    fs::rename(right.path().join("a/old.mkv"), &at).unwrap();
    assert_eq!(file.near().await, Some(at));
    // Only an unknown one needs it, and fails while it is down.
    assert!(play.open(Path::new("a/missing.mkv")).await.is_err());
    assert_eq!(counted.times.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn saved_files_are_answered_without_the_server() {
    let right = folder();
    let server = Server::new(right.path());
    let play = mirror(&server, right.path(), false).await;
    let scan = mirror(&server, right.path(), true).await;
    let stat = server.read(Path::new("a/one.mkv")).unwrap();
    server.down.store(true, Ordering::Relaxed);
    // The saved text, not what the disk would make of it.
    assert_eq!(play.stat(Path::new("a/one.mkv")).await.unwrap(), stat);
    let (file, opened) = play.open(Path::new("a/one.mkv")).await.unwrap();
    assert_eq!(opened, stat);
    assert_eq!(&file.read_at(2, 100).await.unwrap()[..], b"one.mkv");
    let listed = scan.list(Path::new("a")).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].stat, Some(stat));
    // The arrival is what the disk knows, not the old time that the share gives.
    let disk = local::stat(&fs::metadata(right.path().join("a/one.mkv")).unwrap()).unwrap();
    assert_eq!(stat.created_ns, Some(1_000));
    assert_eq!(stat.arrived_ns, disk.created_ns);
    assert!(stat.arrived_ns > stat.created_ns);
    // What the folder cannot answer needs the server.
    for result in [
        play.stat(Path::new("a/missing.mkv")).await.map(|_| ()),
        play.stat(Path::new("a")).await.map(|_| ()),
        scan.list(Path::new("")).await.map(|_| ()),
    ] {
        assert!(matches!(result, Err(Error::Unreachable(_))));
    }
}

#[tokio::test]
async fn a_new_changed_or_lacking_file_is_the_servers_to_tell() {
    let right = folder();
    let server = Server::new(right.path());
    let scan = mirror(&server, right.path(), true).await;
    // One listing for the folder, whatever in it is not as saved.
    fs::write(right.path().join("a/new.mkv"), "new").unwrap();
    assert_eq!(scan.list(Path::new("a")).await.unwrap().len(), 3);
    assert_eq!(server.lists.load(Ordering::Relaxed), 1);
    let new = scan.stat(Path::new("a/new.mkv")).await.unwrap();
    assert_eq!(new, server.read(Path::new("a/new.mkv")).unwrap());
    // With the server away it is not taken in, and nothing is said to be gone.
    server.down.store(true, Ordering::Relaxed);
    assert!(matches!(
        scan.list(Path::new("a")).await,
        Err(Error::Unreachable(_))
    ));
    fs::remove_file(right.path().join("b/four.mkv")).unwrap();
    assert!(matches!(
        scan.list(Path::new("b")).await,
        Err(Error::Unreachable(_))
    ));
}

#[tokio::test]
async fn a_disk_with_the_numbers_of_the_share_answers_everything() {
    let right = folder();
    let server = Server::plain(right.path());
    let scan = mirror(&server, right.path(), true).await;
    let look = mirror(&server, right.path(), false).await;
    let moved = server.read(Path::new("b/three.mkv")).unwrap();
    // The server must not be needed for anything from here on.
    server.down.store(true, Ordering::Relaxed);
    assert_eq!(scan.identity().await.unwrap().stable, "proven:saved");

    // What is new, moved, or changed in place has the numbers of the share.
    fs::write(right.path().join("a/new.mkv"), "new").unwrap();
    fs::rename(
        right.path().join("b/three.mkv"),
        right.path().join("a/moved.mkv"),
    )
    .unwrap();
    fs::write(right.path().join("a/one.mkv"), "another text").unwrap();
    let mut listed = scan.list(Path::new("a")).await.unwrap();
    listed.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<_> = listed
        .iter()
        .map(|entry| entry.name.to_str().unwrap())
        .collect();
    assert_eq!(names, ["moved.mkv", "new.mkv", "one.mkv", "two.mkv"]);
    assert_eq!(
        scan.object_key(&listed[0].stat.unwrap()),
        server.object_key(&moved)
    );
    assert_eq!(
        listed[1].stat.unwrap(),
        server.read(Path::new("a/new.mkv")).unwrap()
    );
    let changed = listed[2].stat.unwrap();
    let saved = server_row(&scan, "a/one.mkv").await;
    assert_eq!(scan.object_key(&changed), Some(saved.object_key));
    assert_ne!(
        scan.stamp(Path::new("a/one.mkv"), &changed),
        saved.content_stamp
    );
    assert_eq!(scan.list(Path::new("")).await.unwrap().len(), 2);
    assert!(scan.open(Path::new("a/new.mkv")).await.is_ok());

    // What is not there is gone, for a scan and for a single look.
    for volume in [&scan, &look] {
        for path in ["b/three.mkv", "c/none.mkv", "a/one.mkv/none"] {
            let path = Path::new(path);
            assert!(matches!(volume.stat(path).await, Err(Error::NotFound(_))));
            assert!(matches!(volume.open(path).await, Err(Error::NotFound(_))));
        }
    }
    assert_eq!(server.asked.load(Ordering::Relaxed), 0);

    // A link is left to the server.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("two.mkv", right.path().join("a/link.mkv")).unwrap();
        for result in [
            scan.list(Path::new("a")).await.map(|_| ()),
            scan.stat(Path::new("a/link.mkv")).await.map(|_| ()),
        ] {
            assert!(matches!(result, Err(Error::Unreachable(_))));
        }
    }

    // Nothing is gone because the folder itself went away.
    let away = tempfile::tempdir().unwrap();
    fs::rename(right.path(), away.path().join("a")).unwrap();
    for volume in [&scan, &look] {
        let result = volume.stat(Path::new("a/two.mkv")).await;
        assert!(matches!(result, Err(Error::Unreachable(_))));
    }
    assert!(scan.identity().await.is_err());
}

async fn server_row(mirror: &Mirror, path: &str) -> Witness {
    mirror.row(Path::new(path)).await.unwrap().unwrap()
}

#[tokio::test]
async fn a_scan_ends_when_its_folder_goes_away() {
    let parent = tempfile::tempdir().unwrap();
    let mounted = parent.path().join("mount");
    fs::rename(folder().keep(), &mounted).unwrap();
    let server = Server::new(&mounted);
    let scan = mirror(&server, &mounted, true).await;
    let play = mirror(&server, &mounted, false).await;
    fs::rename(&mounted, parent.path().join("elsewhere")).unwrap();
    for result in [
        scan.stat(Path::new("a/one.mkv")).await.map(|_| ()),
        scan.list(Path::new("a")).await.map(|_| ()),
        scan.open(Path::new("a/one.mkv")).await.map(|_| ()),
        scan.identity().await.map(|_| ()),
    ] {
        assert!(matches!(result, Err(Error::Unreachable(_))));
    }
    // Playing asks the server.
    let server_has = parent.path().join("elsewhere");
    fs::rename(server_has, &mounted).unwrap();
    assert!(play.open(Path::new("a/one.mkv")).await.is_ok());
}

#[tokio::test]
async fn a_read_that_fails_goes_on_from_the_server_at_the_same_byte() {
    let right = folder();
    let server = Server::new(right.path());
    let saved = server.read(Path::new("a/one.mkv")).unwrap();
    // A local side that reads nothing, as a lost mount does.
    let both = |saved| Both {
        local: Arc::new(fs::File::open("/dev/null").unwrap()),
        folder: right.path().into(),
        limit: LIMIT,
        share: server.clone(),
        path: "a/one.mkv".into(),
        saved,
        fallback: OnceCell::new(),
    };
    assert_eq!(&both(saved).read_at(2, 3).await.unwrap()[..], b"one");
    // Once the share is read, the folder is not used again.
    let failed = both(saved);
    failed.read_at(2, 3).await.unwrap();
    assert_eq!(failed.near().await, None);
    // A server with another version gives nothing.
    let other = both(Stat { size: 100, ..saved });
    assert!(matches!(other.read_at(0, 3).await, Err(Error::Changed)));
}

#[tokio::test]
async fn a_read_that_hangs_is_left_and_no_other_is_started() {
    let folder = tempfile::tempdir().unwrap();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let limit = Duration::from_millis(50);
    let hung = on_disk(folder.path(), limit, move || wait.recv().ok()).await;
    assert!(hung.is_none());
    assert!(on_disk(folder.path(), limit, || ()).await.is_none());
    release.send(()).unwrap();
    for _ in 0..100 {
        if on_disk(folder.path(), limit, || ()).await.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the folder stayed hung");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_in_memory_is_read_without_the_share() {
    let folder = folder();
    let server = Server::new(folder.path());
    let volume = super::super::Volume::Remote(server.clone());
    let stamp = server.row(FILES[0]).content_stamp;
    let file = volume.checked(Path::new(FILES[0]), &stamp).await.unwrap();
    let input = file.input().await.unwrap();
    let url = input.as_ref().to_str().unwrap().to_owned();
    input.hold().await.unwrap();
    server.down.store(true, Ordering::Relaxed);
    let client = reqwest::Client::new();
    let whole = client.get(&url).send().await.unwrap();
    assert_eq!(whole.bytes().await.unwrap(), FILES[0]);
    let part = client.get(&url).header("range", "bytes=2-4");
    let part = part.send().await.unwrap();
    assert_eq!(part.headers()["content-range"], "bytes 2-4/9");
    assert_eq!(part.bytes().await.unwrap(), FILES[0][2..5]);
    input.whole().unwrap();
    // A file that is not in memory needs the share.
    let other = file.input().await.unwrap();
    assert!(other.hold().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs FFmpeg"]
async fn the_ends_of_a_song_are_read_from_a_share() {
    let folder = tempfile::tempdir().unwrap();
    // The first two are read whole at once, the last one by its two ends.
    for (name, seconds) in [("a.mp3", 40), ("short.m4a", 136), ("long.m4a", 180)] {
        let mut ffmpeg = std::process::Command::new("ffmpeg");
        ffmpeg.args(["-v", "error", "-f", "lavfi", "-i"]);
        ffmpeg.arg(format!("sine=frequency=440:duration={seconds},volume=4"));
        let path = folder.path().join(name);
        assert!(ffmpeg.arg(&path).status().unwrap().success());
        let server = Server::new(folder.path());
        let volume = super::super::Volume::Remote(server.clone());
        let stamp = server.row(name).content_stamp;
        let file = volume.checked(Path::new(name), &stamp).await.unwrap();
        let input = file.input().await.unwrap();
        let container = if name == "a.mp3" {
            "mp3"
        } else {
            "mov,mp4,m4a"
        };
        let found = crate::sonic::ends::read(&input, Some(seconds * 1000), Some(container));
        let found = found.await.unwrap().expect("the edges of the song");
        let (_, end) = found.edges.sound_ms.unwrap();
        assert!(
            (i64::from(end) - seconds * 1000).abs() < 300,
            "{name} {end}"
        );
    }
}
