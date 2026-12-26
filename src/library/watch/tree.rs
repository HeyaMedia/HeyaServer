//! Tells of changes below some folders.
//!
//! Linux watches each folder by itself. Heya does that here to leave out the
//! folders with the pictures of the seek bar, which are most of a library, and
//! to be told of no reading: a scan opens every file and would fill the queue.
//! New rights or owners say nothing of the media either. Some servers set them
//! anew for all files each hour.
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
};

pub(super) enum News {
    Changed(PathBuf),
    /// Changes were lost.
    Lost,
}

/// Folders where a change says nothing about the media.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn passed_over(path: &Path) -> bool {
    path.extension().is_some_and(|end| end == "trickplay")
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    over: AtomicBool,
    code: AtomicI32,
}

impl Shared {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn end(&self, error: Option<&io::Error>) {
        let code = error.and_then(io::Error::raw_os_error).unwrap_or(0);
        self.code.store(code, Ordering::Relaxed);
        self.over.store(true, Ordering::Release);
    }
}

pub(super) struct Tree {
    shared: Arc<Shared>,
    #[cfg(not(target_os = "linux"))]
    _watcher: notify::RecommendedWatcher,
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

impl Tree {
    /// Why this one tells of nothing any more. An error is worth a pause. With
    /// none a root is another folder now, so a new watch can begin at once.
    pub(super) fn over(&self) -> Option<Option<io::Error>> {
        self.shared.over.load(Ordering::Acquire).then(|| {
            match self.shared.code.load(Ordering::Relaxed) {
                0 => None,
                code => Some(io::Error::from_raw_os_error(code)),
            }
        })
    }
}

#[cfg(not(target_os = "linux"))]
impl Tree {
    pub(super) fn start(
        roots: &[PathBuf],
        mut tell: impl FnMut(News) + Send + 'static,
    ) -> io::Result<Self> {
        use notify::{Error, ErrorKind, EventKind, RecursiveMode, Watcher, event::ModifyKind};

        let plain = |error: Error| match error.kind {
            ErrorKind::Io(error) => error,
            ErrorKind::PathNotFound => io::ErrorKind::NotFound.into(),
            ErrorKind::MaxFilesWatch => io::ErrorKind::StorageFull.into(),
            _ => io::Error::other(error),
        };
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
                Ok(event)
                    if matches!(
                        event.kind,
                        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
                    ) => {}
                Ok(event) if !event.need_rescan() && !event.paths.is_empty() => event
                    .paths
                    .into_iter()
                    .for_each(|path| tell(News::Changed(path))),
                _ => tell(News::Lost),
            })
            .map_err(plain)?;
        for root in roots {
            watcher
                .watch(root, RecursiveMode::Recursive)
                .map_err(plain)?;
        }
        Ok(Self {
            shared: Arc::default(),
            _watcher: watcher,
        })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{collections::HashMap, os::fd::AsRawFd, time::Duration};

    use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};

    use super::*;

    impl Tree {
        /// The roots are watched when this returns. The folders below follow
        /// in a thread of their own, because a large library takes minutes.
        pub(in crate::library::watch) fn start(
            roots: &[PathBuf],
            tell: impl FnMut(News) + Send + 'static,
        ) -> io::Result<Self> {
            let mut watched = Watched {
                inotify: Inotify::init()?,
                folders: HashMap::new(),
                roots: Vec::new(),
                shared: Arc::default(),
                tell,
            };
            for root in roots {
                let id = watched.add(root, WatchMask::MOVE_SELF)?;
                watched.roots.push((id, root.clone()));
            }
            let shared = watched.shared.clone();
            std::thread::Builder::new()
                .name("library-watch".into())
                .spawn(move || {
                    let shared = watched.shared.clone();
                    match watched.run() {
                        Ok(()) => shared.end(None),
                        Err(error) => shared.end(Some(&error)),
                    }
                })?;
            Ok(Self { shared })
        }
    }

    struct Watched<F> {
        inotify: Inotify,
        folders: HashMap<WatchDescriptor, PathBuf>,
        roots: Vec<(WatchDescriptor, PathBuf)>,
        shared: Arc<Shared>,
        tell: F,
    }

    impl<F: FnMut(News)> Watched<F> {
        fn stopped(&self) -> bool {
            self.shared.stop.load(Ordering::Relaxed)
        }

        fn add(&mut self, folder: &Path, more: WatchMask) -> io::Result<WatchDescriptor> {
            let mask = WatchMask::CREATE
                | WatchMask::MODIFY
                | WatchMask::CLOSE_WRITE
                | WatchMask::DELETE
                | WatchMask::MOVED_FROM
                | WatchMask::MOVED_TO
                | WatchMask::ONLYDIR
                | WatchMask::MASK_ADD
                | more;
            let id = self.inotify.watches().add(folder, mask)?;
            self.folders.insert(id.clone(), folder.to_owned());
            Ok(id)
        }

        /// Watch this folder and those below. A folder that went away or does
        /// not open tells of nothing. The next scan says so.
        fn walk(&mut self, top: &Path) -> io::Result<()> {
            let found = walkdir::WalkDir::new(top)
                .follow_links(true)
                .into_iter()
                .filter_entry(|entry| !passed_over(entry.path()))
                .flatten()
                .filter(|entry| entry.file_type().is_dir());
            for folder in found {
                if self.stopped() {
                    break;
                }
                match self.add(folder.path(), WatchMask::empty()) {
                    // The system has no watch left.
                    Err(error)
                        if matches!(
                            error.raw_os_error(),
                            Some(libc::ENOSPC | libc::ENOMEM | libc::EMFILE)
                        ) =>
                    {
                        return Err(error);
                    }
                    _ => {}
                }
            }
            Ok(())
        }

        fn walk_all(&mut self) -> io::Result<()> {
            for (_, root) in self.roots.clone() {
                self.walk(&root)?;
            }
            Ok(())
        }

        /// A folder has another name now, or is outside.
        fn leave(&mut self, top: &Path) {
            let mut watches = self.inotify.watches();
            self.folders.retain(|id, folder| {
                let stays = !folder.starts_with(top);
                if !stays {
                    let _ = watches.remove(id.clone());
                }
                stays
            });
        }

        /// Until nobody asks any more, or a root is gone.
        fn run(mut self) -> io::Result<()> {
            self.walk_all()?;
            let mut buffer = vec![0; 256 << 10];
            while !self.stopped() {
                if !self.wait(Duration::from_secs(1))? {
                    continue;
                }
                let events: Vec<_> = match self.inotify.read_events(&mut buffer) {
                    Ok(events) => events.map(|event| event.to_owned()).collect(),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                for event in events {
                    if event.mask.contains(EventMask::Q_OVERFLOW) {
                        (self.tell)(News::Lost);
                        // New folders may be among what was lost.
                        self.walk_all()?;
                        continue;
                    }
                    let gone = EventMask::IGNORED | EventMask::UNMOUNT | EventMask::MOVE_SELF;
                    if event.mask.intersects(gone) {
                        if self.roots.iter().any(|(id, _)| *id == event.wd) {
                            return Ok(());
                        }
                        if !event.mask.contains(EventMask::MOVE_SELF) {
                            self.folders.remove(&event.wd);
                        }
                        continue;
                    }
                    let Some(folder) = self.folders.get(&event.wd) else {
                        continue;
                    };
                    // Without a name it is about the folder itself, and the one
                    // above tells of that too.
                    let Some(name) = event.name else { continue };
                    let path = folder.join(name);
                    if event.mask.contains(EventMask::ISDIR) {
                        if event.mask.contains(EventMask::MOVED_FROM) {
                            self.leave(&path);
                        }
                        let came = EventMask::CREATE | EventMask::MOVED_TO;
                        if event.mask.intersects(came) && !passed_over(&path) {
                            self.walk(&path)?;
                        }
                    }
                    (self.tell)(News::Changed(path));
                }
            }
            Ok(())
        }

        /// Whether there is something to read.
        fn wait(&self, most: Duration) -> io::Result<bool> {
            let mut ready = libc::pollfd {
                fd: self.inotify.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one descriptor, which is open as long as `self`.
            match unsafe { libc::poll(&mut ready, 1, most.as_millis() as libc::c_int) } {
                -1 => match io::Error::last_os_error() {
                    error if error.kind() == io::ErrorKind::Interrupted => Ok(false),
                    error => Err(error),
                },
                count => Ok(count > 0),
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{
        collections::BTreeSet,
        fs,
        sync::mpsc::{Receiver, channel},
        time::Duration,
    };

    use super::*;

    /// What is told until it is quiet for a moment.
    fn told(news: &Receiver<News>, root: &Path) -> BTreeSet<String> {
        let mut told = BTreeSet::new();
        while let Ok(news) = news.recv_timeout(Duration::from_millis(400)) {
            told.insert(match news {
                News::Lost => "lost".to_owned(),
                News::Changed(path) => {
                    let inside = path.strip_prefix(root).unwrap();
                    inside.to_str().unwrap().to_owned()
                }
            });
        }
        told
    }

    #[test]
    fn only_changes_are_told_and_new_folders_are_watched() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap().join("Films");
        let sheets = root.join("A/a.trickplay/320 - 10x10");
        fs::create_dir_all(&sheets).unwrap();
        fs::write(root.join("A/a.mkv"), "media").unwrap();
        let (tell, news) = channel();
        let tree = Tree::start(std::slice::from_ref(&root), move |change| {
            let _ = tell.send(change);
        })
        .unwrap();
        let set = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
        let none: BTreeSet<String> = BTreeSet::new();

        // Neither reading nor the pictures of the seek bar.
        assert_eq!(told(&news, &root), none);
        fs::read(root.join("A/a.mkv")).unwrap();
        assert_eq!(fs::read_dir(root.join("A")).unwrap().count(), 2);
        fs::write(sheets.join("0.jpg"), "sheet").unwrap();
        assert_eq!(told(&news, &root), none);

        // New rights and times leave the media as they are.
        let open = std::os::unix::fs::PermissionsExt::from_mode(0o777);
        fs::set_permissions(root.join("A/a.mkv"), open).unwrap();
        let open = std::os::unix::fs::PermissionsExt::from_mode(0o777);
        fs::set_permissions(root.join("A"), open).unwrap();
        assert_eq!(told(&news, &root), none);

        fs::write(root.join("A/a.nfo"), "text").unwrap();
        assert_eq!(told(&news, &root), set(&["A/a.nfo"]));
        fs::create_dir_all(root.join("B/Extras")).unwrap();
        assert!(told(&news, &root).contains("B"));
        fs::write(root.join("B/Extras/b.mkv"), "media").unwrap();
        assert_eq!(told(&news, &root), set(&["B/Extras/b.mkv"]));

        // Changes carry the name that the folder has now.
        fs::rename(root.join("B"), root.join("C")).unwrap();
        assert_eq!(told(&news, &root), set(&["B", "C"]));
        fs::write(root.join("C/Extras/c.mkv"), "media").unwrap();
        assert_eq!(told(&news, &root), set(&["C/Extras/c.mkv"]));
        fs::remove_dir_all(root.join("C")).unwrap();
        assert!(told(&news, &root).contains("C"));
        assert!(tree.over().is_none());

        // Another folder under the name of the root needs a new watch.
        fs::rename(&root, root.with_file_name("Aside")).unwrap();
        fs::create_dir(&root).unwrap();
        told(&news, &root);
        assert!(matches!(tree.over(), Some(None)));
        assert!(Tree::start(&[root.join("none")], |_| {}).is_err());
    }
}
