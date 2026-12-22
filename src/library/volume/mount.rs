//! What the filesystem under a local library root can be trusted to report.
use std::path::Path;

/// Unknown filesystems count as local.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Mount {
    /// A server owns the files. Change time and the device number can move
    /// while the content stays the same.
    pub(super) network: bool,
    /// Names that differ only in case open one file, although the server can
    /// list both.
    pub(super) folds: bool,
}

#[cfg(target_os = "macos")]
pub(super) fn detect(root: &Path) -> Mount {
    use std::{ffi::CStr, ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let Ok(path) = CString::new(root.as_os_str().as_bytes()) else {
        return Mount::default();
    };
    let mut fs = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the path is NUL terminated and `fs` is a statfs to fill.
    if unsafe { libc::statfs(path.as_ptr(), fs.as_mut_ptr()) } != 0 {
        return Mount::default();
    }
    // SAFETY: statfs succeeded and terminates the type name.
    let name = unsafe { CStr::from_ptr(fs.assume_init_ref().f_fstypename.as_ptr()) };
    let network = matches!(name.to_bytes(), b"smbfs" | b"nfs" | b"afpfs" | b"webdav");
    // SAFETY: the path is NUL terminated.
    let folds = network && unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) } == 0;
    Mount { network, folds }
}

// statfs cannot name a FUSE filesystem, so read the mount table.
#[cfg(target_os = "linux")]
pub(super) fn detect(root: &Path) -> Mount {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let table = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let (kind, options) = table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ').skip(1);
            let point = fields.next()?.replace("\\040", " ").replace("\\011", "\t");
            let kind = fields.next()?;
            let options = fields.next().unwrap_or_default();
            root.starts_with(&point)
                .then_some((point.len(), (kind, options)))
        })
        // The longest mount point holds the root. A later entry covers an earlier one.
        .max_by_key(|&(length, _)| length)
        .map_or(("", ""), |(_, found)| found);
    let smb = matches!(kind, "cifs" | "smb3" | "smbfs");
    Mount {
        network: smb
            || matches!(
                kind,
                "nfs"
                    | "nfs4"
                    | "davfs"
                    | "fuse.sshfs"
                    | "fuse.rclone"
                    | "fuse.davfs"
                    | "fuse.s3fs"
            ),
        // Linux asks the server for the exact name unless told otherwise.
        folds: smb && options.split(',').any(|option| option == "nocase"),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn detect(_: &Path) -> Mount {
    Mount::default()
}

fn numbers<const N: usize>(value: &str) -> Option<[&str; N]> {
    let fields: [&str; N] = value.split(':').collect::<Vec<_>>().try_into().ok()?;
    fields
        .iter()
        .all(|field| field.parse::<i128>().is_ok())
        .then_some(fields)
}

/// The stamp of a file on a network mount. It leaves out change time and the device.
pub(super) fn network_stamp(file_id: u64, size: u64, modified_ns: i64) -> String {
    format!("net:{file_id}:{size}:{modified_ns}")
}

/// The network form of a saved stamp that holds the device and change time.
pub(crate) fn portable_stamp(saved: &str) -> Option<String> {
    let [_device, id, _seconds, _nanos, size, modified] = numbers(saved)?;
    Some(format!("net:{id}:{size}:{modified}"))
}

/// The network form of a saved object key. A remount changes the device.
pub(crate) fn portable_key(saved: &str) -> Option<String> {
    let [_device, id, born] = numbers(saved)?;
    Some(format!("0:{id}:{born}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_stamps_match_when_only_change_time_or_device_moved() {
        let live = network_stamp(7, 9, 1_700_000_000_000_000_000);
        for saved in [
            "1:7:100:5:9:1700000000000000000",
            "2:7:200:0:9:1700000000000000000",
        ] {
            assert_eq!(portable_stamp(saved), Some(live.clone()));
        }
        for changed in [
            "1:8:100:5:9:1700000000000000000",
            "1:7:100:5:10:1700000000000000000",
            "1:7:100:5:9:1700000000000000001",
        ] {
            assert_ne!(portable_stamp(changed), Some(live.clone()));
        }
        assert_eq!(portable_stamp(&live), None);
        assert_eq!(portable_key("1:7:50").as_deref(), Some("0:7:50"));
    }
}
