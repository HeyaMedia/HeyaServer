//! The only place that writes into a library. It adds files, and it replaces,
//! moves and removes those that still are as Heya wrote them.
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
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "moved videos come with the queue")
)]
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
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "moved videos come with the queue")
)]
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

/// Remove a folder that Heya made, when nothing is left in it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "moved videos come with the queue")
)]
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
