//! The only place that writes into a library. It adds files, and it replaces,
//! moves and removes those that still are as Heya wrote them. A file of
//! somebody else is only ever moved, into the trash of its library and back,
//! and removed only from there.
//!
//! Every folder on the way is opened from the one above it without following a
//! link, so a name can never lead out of the library. A file is complete under
//! its name or not there: it is written beside its place and then moved.
use std::{
    ffi::{CStr, CString, OsStr},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

/// What Heya wrote, to know the file again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) size: u64,
    pub(crate) sha256: [u8; 32],
}

impl Mark {
    pub(crate) fn of(data: &[u8]) -> Self {
        Self {
            size: data.len() as u64,
            sha256: Sha256::digest(data).into(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Refused {
    /// The name leads through a link, or is none inside the library.
    Outside,
    /// Something is there that Heya did not write, or that somebody changed.
    Foreign,
    /// The disk is full, only readable, or does not let Heya write here.
    Storage(io::Error),
    Io(io::Error),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Outside => write!(f, "the path leaves the library or follows a link"),
            Self::Foreign => write!(f, "the file there is not the one that Heya wrote"),
            Self::Storage(error) => write!(f, "cannot write in this library: {error}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Refused {}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        use io::ErrorKind::{PermissionDenied, QuotaExceeded, ReadOnlyFilesystem, StorageFull};
        match error.raw_os_error() {
            // A link where a folder or a file was expected.
            Some(libc::ELOOP | libc::ENOTDIR) => Self::Outside,
            Some(libc::EEXIST) => Self::Foreign,
            _ if matches!(
                error.kind(),
                PermissionDenied | QuotaExceeded | ReadOnlyFilesystem | StorageFull
            ) =>
            {
                Self::Storage(error)
            }
            _ => Self::Io(error),
        }
    }
}

fn name(name: &OsStr) -> Result<CString, Refused> {
    CString::new(name.as_bytes()).map_err(|_| Refused::Outside)
}

fn done(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// An open folder of a library.
struct Folder(File);

impl Folder {
    /// Open the folder of a library itself.
    fn root(root: &Path) -> Result<Self, Refused> {
        if !root.is_absolute() {
            return Err(Refused::Outside);
        }
        let path = name(root.as_os_str())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `path` ends with a zero and outlives the call.
        let fd = done(unsafe { libc::open(path.as_ptr(), flags) })?;
        // SAFETY: `fd` was just opened and has no other owner.
        Ok(Self(unsafe { File::from_raw_fd(fd) }))
    }

    fn open(&self, at: &CStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<File> {
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: the folder is open and `at` ends with a zero.
        let fd = done(unsafe { libc::openat(self.0.as_raw_fd(), at.as_ptr(), flags, mode) })?;
        // SAFETY: `fd` was just opened and has no other owner.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// The rights of this folder. What is made in it gets no wider ones, and
    /// whoever may change the folder may change that too.
    fn mode(&self) -> io::Result<u32> {
        Ok(self.0.metadata()?.mode() & 0o777)
    }

    fn allow(file: &File, mode: u32) -> io::Result<()> {
        // SAFETY: the file is open.
        done(unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) }).map(|_| ())
    }

    fn child(&self, at: &OsStr, create: bool) -> Result<Self, Refused> {
        let at = name(at)?;
        match self.open(&at, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                // SAFETY: the folder is open and `at` ends with a zero.
                let made = done(unsafe { libc::mkdirat(self.0.as_raw_fd(), at.as_ptr(), 0o700) });
                let fresh = match made {
                    Ok(_) => true,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                    Err(error) => return Err(error.into()),
                };
                let folder = self.open(&at, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
                if fresh {
                    Self::allow(&folder, self.mode()?)?;
                }
                Ok(Self(folder))
            }
            found => Ok(Self(found?)),
        }
    }

    /// The folder of a file, and the name of the file in it. Missing folders
    /// are made below `home` only.
    fn of<'a>(
        root: &Path,
        path: &'a Path,
        home: Option<&Path>,
    ) -> Result<(Self, &'a OsStr), Refused> {
        let there = match home {
            Some(home) if path.starts_with(home) => home.components().count(),
            Some(_) => return Err(Refused::Outside),
            None => usize::MAX,
        };
        let mut depth = 0;
        let mut folder = Self::root(root)?;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(part) = part else {
                return Err(Refused::Outside);
            };
            if parts.peek().is_none() {
                return Ok((folder, part));
            }
            folder = folder.child(part, depth >= there)?;
            depth += 1;
        }
        Err(Refused::Outside)
    }

    /// What is there under this name. `None` when there is nothing.
    fn read(&self, at: &CStr, most: u64) -> Result<Option<Vec<u8>>, Refused> {
        // Without waiting, because the name could be a pipe.
        let file = match self.open(at, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            found => found?,
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > most {
            return Err(Refused::Foreign);
        }
        let mut data = Vec::new();
        file.take(most.saturating_add(1)).read_to_end(&mut data)?;
        Ok(Some(data))
    }

    /// Refuse unless the file there is the one that Heya wrote.
    fn ours(&self, at: &CStr, known: Mark) -> Result<bool, Refused> {
        match self.read(at, known.size)?.map(|data| Mark::of(&data)) {
            None => Ok(false),
            Some(found) if found == known => Ok(true),
            Some(_) => Err(Refused::Foreign),
        }
    }

    /// Fill the new file and give it its name.
    fn fill(
        &self,
        file: &mut File,
        part: &CStr,
        at: &CStr,
        data: &[u8],
        replaces: bool,
    ) -> Result<(), Refused> {
        file.write_all(data)?;
        Self::allow(file, self.mode()? & 0o666)?;
        file.sync_all()?;
        if replaces {
            let here = self.0.as_raw_fd();
            // SAFETY: the folder is open and both names end with a zero.
            done(unsafe { libc::renameat(here, part.as_ptr(), here, at.as_ptr()) })?;
        } else {
            self.link(part, self, at)?;
            self.unlink(part, false)?;
        }
        Ok(())
    }

    fn unlink(&self, at: &CStr, folder: bool) -> io::Result<()> {
        let flags = if folder { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: the folder is open and `at` ends with a zero.
        done(unsafe { libc::unlinkat(self.0.as_raw_fd(), at.as_ptr(), flags) }).map(|_| ())
    }

    fn stat(&self, at: &CStr) -> io::Result<Option<libc::stat>> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the folder is open, `at` ends with a zero and `stat` is large
        // enough.
        let found = done(unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                at.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        });
        match found {
            // SAFETY: the call succeeded, so it filled `stat`.
            Ok(_) => Ok(Some(unsafe { stat.assume_init() })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Give a file another name. Fails when that name is taken.
    ///
    /// Linux allows a second name only for a file of the same owner, so the
    /// file is renamed at once where the file system can do that.
    fn shift(&self, from: &CStr, to: &Self, at: &CStr) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let (here, there) = (self.0.as_raw_fd(), to.0.as_raw_fd());
            // SAFETY: both folders are open and both names end with a zero.
            let moved = done(unsafe {
                libc::renameat2(
                    here,
                    from.as_ptr(),
                    there,
                    at.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            });
            match moved {
                Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) => {
                }
                done => return done.map(|_| ()),
            }
        }
        self.link(from, to, at)?;
        self.unlink(from, false)
    }

    /// A second name for a file. Fails when the name is taken.
    fn link(&self, from: &CStr, to: &Self, at: &CStr) -> io::Result<()> {
        let (here, there) = (self.0.as_raw_fd(), to.0.as_raw_fd());
        // SAFETY: both folders are open and both names end with a zero.
        done(unsafe { libc::linkat(here, from.as_ptr(), there, at.as_ptr(), 0) }).map(|_| ())
    }
}

/// What is there now, up to `most` bytes. `None` when there is nothing.
pub(crate) fn read(root: &Path, path: &Path, most: u64) -> Result<Option<Vec<u8>>, Refused> {
    let (folder, at) = match Folder::of(root, path, None) {
        Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        found => found?,
    };
    folder.read(&name(at)?, most)
}

/// Write a file. `home` is the folder of the media and has to be there: a title
/// that moved away meanwhile must not come back as an empty folder. `known` is what Heya wrote there before: only that is
/// replaced. Without it the name has to be free, also for a file with the same
/// content, because that one belongs to somebody else.
pub(crate) fn put(
    root: &Path,
    home: &Path,
    path: &Path,
    data: &[u8],
    known: Option<Mark>,
) -> Result<Mark, Refused> {
    let (folder, at) = Folder::of(root, path, Some(home))?;
    let at = name(at)?;
    let mark = Mark::of(data);
    let replaces = match known {
        Some(known) => folder.ours(&at, known)?,
        None => false,
    };
    if replaces && known == Some(mark) {
        return Ok(mark);
    }
    // The scan passes over names that start with a dot.
    let part = name(format!(".heya-{}.part", Uuid::new_v4().simple()).as_ref())?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    let mut file = folder.open(&part, flags, 0o600)?;
    let written = folder.fill(&mut file, &part, &at, data, replaces);
    if written.is_err() {
        let _ = folder.unlink(&part, false);
    }
    written?;
    folder.0.sync_all()?;
    Ok(mark)
}

/// Move a file that Heya wrote to `home`, where its video is now. `false` when it is not
/// there any more.
pub(crate) fn rename(
    root: &Path,
    from: &Path,
    home: &Path,
    to: &Path,
    known: Mark,
) -> Result<bool, Refused> {
    let (old, name_old) = match Folder::of(root, from, None) {
        Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    let name_old = name(name_old)?;
    if !old.ours(&name_old, known)? {
        return Ok(false);
    }
    let (new, name_new) = Folder::of(root, to, Some(home))?;
    old.link(&name_old, &new, &name(name_new)?)?;
    new.0.sync_all()?;
    old.unlink(&name_old, false)?;
    old.0.sync_all()?;
    Ok(true)
}

/// Remove a file that Heya wrote. `false` when it is not there any more.
pub(crate) fn remove(root: &Path, path: &Path, known: Mark) -> Result<bool, Refused> {
    let (folder, at) = match Folder::of(root, path, None) {
        Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    let at = name(at)?;
    if !folder.ours(&at, known)? {
        return Ok(false);
    }
    folder.unlink(&at, false)?;
    folder.0.sync_all()?;
    Ok(true)
}

/// A file as the scan saw it. Heya did not write it, and it can be large, so
/// its content is not compared.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seen {
    pub(crate) size: u64,
    pub(crate) modified_us: i64,
}

impl Seen {
    fn is(&self, stat: &libc::stat) -> bool {
        let modified = stat.st_mtime * 1_000_000 + stat.st_mtime_nsec / 1_000;
        // A share and a local folder round the time in different ways.
        stat.st_size as u64 == self.size && modified.abs_diff(self.modified_us) <= 1_000
    }
}

/// Move a file of somebody else within the library. `false` when it is not
/// there any more. Nothing at the new place is ever replaced.
pub(crate) fn relocate(root: &Path, from: &Path, to: &Path, seen: Seen) -> Result<bool, Refused> {
    let (old, name_old) = match Folder::of(root, from, None) {
        Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    let name_old = name(name_old)?;
    let Some(stat) = old.stat(&name_old)? else {
        return Ok(false);
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG || !seen.is(&stat) {
        return Err(Refused::Foreign);
    }
    let (new, name_new) = Folder::of(root, to, Some(Path::new("")))?;
    old.shift(&name_old, &new, &name(name_new)?)?;
    new.0.sync_all()?;
    old.0.sync_all()?;
    Ok(true)
}

/// Delete a file of somebody else for good, below the folder `trash` only.
/// `false` when it is not there any more.
pub(crate) fn discard(root: &Path, trash: &Path, path: &Path, seen: Seen) -> Result<bool, Refused> {
    if trash.as_os_str().is_empty() || !path.starts_with(trash) {
        return Err(Refused::Outside);
    }
    let (folder, at) = match Folder::of(root, path, None) {
        Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    let at = name(at)?;
    let Some(stat) = folder.stat(&at)? else {
        return Ok(false);
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG || !seen.is(&stat) {
        return Err(Refused::Foreign);
    }
    folder.unlink(&at, false)?;
    folder.0.sync_all()?;
    Ok(true)
}

/// Whether a file of this size and time is there.
pub(crate) fn is_there(root: &Path, path: &Path, seen: Seen) -> Result<bool, Refused> {
    let (folder, at) = match Folder::of(root, path, None) {
        Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    Ok(folder.stat(&name(at)?)?.is_some_and(|stat| seen.is(&stat)))
}

/// Remove the folders above a file that has left, as long as they are empty.
pub(crate) fn remove_empty(root: &Path, file: &Path) -> Result<(), Refused> {
    for folder in file.ancestors().skip(1) {
        if folder.as_os_str().is_empty() {
            break;
        }
        match remove_folder(root, folder) {
            Ok(true) => {}
            Err(Refused::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(false) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Remove a folder that Heya made, when nothing is left in it.
pub(crate) fn remove_folder(root: &Path, path: &Path) -> Result<bool, Refused> {
    let (folder, at) = Folder::of(root, path, None)?;
    match folder.unlink(&name(at)?, true) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOTEMPTY | libc::EEXIST | libc::ENOENT)
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    use super::*;

    /// Write below the folder that the path starts with.
    fn put(root: &Path, path: &Path, data: &[u8], known: Option<Mark>) -> Result<Mark, Refused> {
        let home = path.iter().next().map_or(Path::new(""), Path::new);
        let home = if path.iter().count() > 1 {
            home
        } else {
            Path::new("")
        };
        super::put(root, home, path, data, known)
    }

    fn rename(root: &Path, from: &Path, to: &Path, known: Mark) -> Result<bool, Refused> {
        super::rename(root, from, to.parent().unwrap(), to, known)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn only_files_that_heya_wrote_are_replaced_moved_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = Path::new("Film (2024)/movie.nfo");
        // No folder of a title comes to be by a write.
        assert!(matches!(
            put(&root, path, b"first", None),
            Err(Refused::Io(_))
        ));
        assert!(names(&root).is_empty());
        fs::create_dir(root.join("Film (2024)")).unwrap();
        let sheet = Path::new("Film (2024)/a.trickplay/320 - 10x10/0.jpg");
        let made = put(&root, sheet, b"sheet", None).unwrap();
        assert!(remove(&root, sheet, made).unwrap());
        for folder in ["a.trickplay/320 - 10x10", "a.trickplay"] {
            assert!(remove_folder(&root, &Path::new("Film (2024)").join(folder)).unwrap());
        }
        let first = put(&root, path, b"first", None).unwrap();
        assert_eq!(fs::read(root.join(path)).unwrap(), b"first");
        assert_eq!(put(&root, path, b"first", Some(first)).unwrap(), first);
        // The same content of somebody else does not become a file of Heya.
        let second = put(&root, path, b"second", Some(first)).unwrap();
        assert!(matches!(
            put(&root, path, b"third", None),
            Err(Refused::Foreign)
        ));
        assert!(matches!(
            put(&root, path, b"third", Some(first)),
            Err(Refused::Foreign)
        ));

        fs::write(root.join(path), "by hand").unwrap();
        for refused in [
            put(&root, path, b"third", Some(second)).map(|_| true),
            remove(&root, path, second),
            rename(&root, path, Path::new("New/movie.nfo"), second),
        ] {
            assert!(matches!(refused, Err(Refused::Foreign)));
        }
        assert_eq!(fs::read(root.join(path)).unwrap(), b"by hand");
        // Nothing half made stays behind.
        assert_eq!(names(&root.join("Film (2024)")), ["movie.nfo"]);
    }

    #[test]
    fn a_file_of_somebody_else_moves_only_as_it_was_seen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("Band/Album")).unwrap();
        let (old, new) = (
            Path::new("Band/Album/1.flac"),
            Path::new(".bin/a/Band/1.flac"),
        );
        fs::write(root.join(old), "song").unwrap();
        let meta = fs::metadata(root.join(old)).unwrap();
        let seen = Seen {
            size: 4,
            modified_us: meta.mtime() * 1_000_000 + meta.mtime_nsec() / 1_000,
        };
        let changed = [
            Seen { size: 5, ..seen },
            Seen {
                modified_us: seen.modified_us - 2_000_000,
                ..seen
            },
        ];
        for other in changed {
            assert!(matches!(
                relocate(&root, old, new, other),
                Err(Refused::Foreign)
            ));
        }
        assert!(!root.join(".bin").exists());
        assert!(relocate(&root, old, new, seen).unwrap());
        remove_empty(&root, old).unwrap();
        assert_eq!(names(&root), [".bin"]);
        assert!(is_there(&root, new, seen).unwrap());
        assert!(!relocate(&root, old, new, seen).unwrap());

        // Another file has the place meanwhile.
        fs::create_dir_all(root.join("Band/Album")).unwrap();
        fs::write(root.join(old), "other").unwrap();
        assert!(matches!(
            relocate(&root, new, old, seen),
            Err(Refused::Foreign)
        ));
        assert_eq!(fs::read(root.join(old)).unwrap(), b"other");
        assert!(is_there(&root, new, seen).unwrap());
        // Only what lies in the trash and is unchanged can be deleted.
        let bin = Path::new(".bin");
        let out = Path::new(".bin/../Band/Album/1.flac");
        for (trash, path) in [(bin, old), (bin, out), (Path::new(""), old)] {
            assert!(matches!(
                discard(&root, trash, path, Seen { size: 5, ..seen }),
                Err(Refused::Outside)
            ));
        }
        assert!(matches!(
            discard(&root, bin, new, changed[0]),
            Err(Refused::Foreign)
        ));
        assert!(root.join(old).exists() && root.join(new).exists());
        fs::remove_file(root.join(old)).unwrap();
        assert!(relocate(&root, new, old, seen).unwrap());
        assert_eq!(fs::read(root.join(old)).unwrap(), b"song");

        symlink(root.join(old), root.join("link.flac")).unwrap();
        let link = Path::new("link.flac");
        assert!(relocate(&root, link, new, seen).is_err());
        assert!(relocate(&root, old, Path::new("../1.flac"), seen).is_err());
        assert!(relocate(&root, old, new, seen).unwrap());
        symlink(root.join(new), root.join(".bin/link.flac")).unwrap();
        assert!(discard(&root, bin, Path::new(".bin/link.flac"), seen).is_err());
        assert!(discard(&root, bin, new, seen).unwrap());
        assert!(!discard(&root, bin, new, seen).unwrap());
    }

    #[test]
    fn a_file_follows_its_video_but_takes_no_place_of_another() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (old, new) = (Path::new("Old/a.nfo"), Path::new("New/b.nfo"));
        fs::create_dir(root.join("Old")).unwrap();
        let mark = put(&root, old, b"ours", None).unwrap();
        fs::create_dir(root.join("New")).unwrap();
        fs::write(root.join(new), "theirs").unwrap();
        assert!(matches!(
            rename(&root, old, new, mark),
            Err(Refused::Foreign)
        ));
        assert!(root.join(old).exists());
        fs::remove_file(root.join(new)).unwrap();
        assert!(rename(&root, old, new, mark).unwrap());
        assert_eq!(fs::read(root.join(new)).unwrap(), b"ours");
        assert!(!rename(&root, old, new, mark).unwrap());
        assert!(remove_folder(&root, Path::new("Old")).unwrap());
        assert!(!remove_folder(&root, Path::new("New")).unwrap());
        assert!(remove(&root, new, mark).unwrap());
    }

    #[test]
    fn no_name_leads_out_of_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, other) = (base.join("library"), base.join("other"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        symlink(&other, root.join("Linked")).unwrap();
        fs::write(other.join("theirs.nfo"), "theirs").unwrap();
        symlink(other.join("theirs.nfo"), root.join("a.nfo")).unwrap();
        for path in ["Linked/b.nfo", "../other/b.nfo", "/etc/b.nfo", "", "."] {
            let refused = put(&root, Path::new(path), b"x", None);
            assert!(
                matches!(refused, Err(Refused::Outside)),
                "{path}: {refused:?}"
            );
        }
        assert!(put(&root, Path::new("a.nfo"), b"x", None).is_err());
        let theirs = Mark::of(b"theirs");
        assert!(put(&root, Path::new("a.nfo"), b"x", Some(theirs)).is_err());
        assert!(remove(&root, Path::new("a.nfo"), theirs).is_err());
        assert_eq!(fs::read(other.join("theirs.nfo")).unwrap(), b"theirs");
        assert_eq!(names(&other), ["theirs.nfo"]);
    }

    #[test]
    fn new_files_take_the_rights_of_their_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mode = |path: &str| fs::metadata(root.join(path)).unwrap().mode() & 0o777;
        for (rights, folder, file) in [(0o777, 0o777, 0o666), (0o750, 0o750, 0o640)] {
            fs::set_permissions(&root, fs::Permissions::from_mode(rights)).unwrap();
            let path = format!("{rights:o}/0.jpg");
            super::put(&root, Path::new(""), Path::new(&path), b"x", None).unwrap();
            assert_eq!((mode(&format!("{rights:o}")), mode(&path)), (folder, file));
        }
        // A folder that cannot be written is a fault of the storage.
        let closed = root.join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = put(&root, Path::new("closed/a.nfo"), b"x", None);
        // An administrator of the system may write everywhere.
        assert!(
            matches!(refused, Ok(_) | Err(Refused::Storage(_))),
            "{refused:?}"
        );
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
