//! Fetch regular-file attributes in batches on macOS SMB. The directory
//! listing stays authoritative. Missing information falls back to fstatat.
use super::{File, SmbEntry, smb};
use std::{
    ffi::OsStr,
    fs::OpenOptions,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirEntryExt, OpenOptionsExt},
        },
    },
    path::Path,
};

const ATTR_CMN_ERROR: u32 = 0x20000000; // sys/attr.h
const VREG: u32 = 1; // sys/vnode.h
const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
    | ATTR_CMN_ERROR
    | libc::ATTR_CMN_NAME
    | libc::ATTR_CMN_DEVID
    | libc::ATTR_CMN_OBJTYPE
    | libc::ATTR_CMN_CRTIME
    | libc::ATTR_CMN_MODTIME
    | libc::ATTR_CMN_FILEID;

#[derive(Clone, Copy)]
pub(super) struct Attributes {
    device: u64,
    inode: u64,
    birth: i64,
    modified: i64,
    size: i64,
}

impl Attributes {
    pub(super) fn observe(
        self,
        path: String,
        (class, asset): (&'static str, Option<&'static str>),
        mount: &smb::Mounted,
    ) -> File {
        let stamp = super::creation_stamp(
            self.device,
            self.inode,
            self.birth as u128,
            self.size as u64,
            self.modified,
        );
        File {
            path,
            class,
            asset,
            size_bytes: self.size,
            modified_ns: self.modified,
            stamp: mount.stamp_prefix.clone() + &stamp,
            object_key: Some(format!("smb:{}:{}", self.inode, self.birth)),
        }
    }
}

fn bytes<const N: usize>(record: &[u8], at: usize) -> Option<[u8; N]> {
    record.get(at..at + N)?.try_into().ok()
}

fn time(record: &[u8], at: usize) -> Option<i64> {
    let seconds = i64::from_ne_bytes(bytes(record, at)?);
    let ns = i64::from_ne_bytes(bytes(record, at + 8)?);
    if !(0..1_000_000_000).contains(&ns) {
        return None;
    }
    seconds.checked_mul(1_000_000_000)?.checked_add(ns)
}

// Darwin packs these fields in attribute order on four-byte boundaries.
// FSOPT_PACK_INVAL_ATTRS fixes their offsets even for unsupported attributes.
fn regular(record: &[u8]) -> Option<(&OsStr, Attributes)> {
    let word = |at| bytes(record, at).map(u32::from_ne_bytes);
    // Length, attribute_set_t, per-entry error, name reference, device, vtype.
    if word(4)? != COMMON
        || word(16)? != libc::ATTR_FILE_DATALENGTH
        || word(24)? != 0
        || word(40)? != VREG
    {
        return None;
    }
    let start = 28usize.checked_add(word(28)? as usize)?;
    let end = start.checked_add(word(32)? as usize)?;
    let name = OsStr::from_bytes(record.get(start..end)?.strip_suffix(&[0])?);
    let attributes = Attributes {
        device: word(36)? as u64,
        birth: time(record, 44)?,
        modified: time(record, 60)?,
        inode: u64::from_ne_bytes(bytes(record, 76)?),
        size: i64::from_ne_bytes(bytes(record, 84)?),
    };
    (attributes.inode != 0 && attributes.birth > 0 && attributes.size >= 0)
        .then_some((name, attributes))
}

pub(super) fn fill(path: &Path, entries: &mut [SmbEntry], mount: &smb::Mounted) -> Option<()> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: COMMON,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        // The fd stays open. The kernel writes into the supplied byte buffer.
        // Parse only bounded slices, without casting potentially unaligned records.
        let count = unsafe {
            libc::getattrlistbulk(
                dir.as_raw_fd(),
                std::ptr::from_mut(&mut request).cast(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::FSOPT_PACK_INVAL_ATTRS.into(),
            )
        };
        if count <= 0 {
            return (count == 0).then_some(());
        }
        let mut rest = buffer.as_slice();
        for _ in 0..count {
            let length = u32::from_ne_bytes(bytes(rest, 0)?) as usize;
            if length < 4 {
                return None;
            }
            let (record, next) = rest.split_at_checked(length)?;
            rest = next;
            if let Some((name, attributes)) = regular(record)
                && attributes.device == mount.device
                && let Ok(i) = entries.binary_search_by(|e| e.name.as_os_str().cmp(name))
                && entries[i].entry.ino() == attributes.inode
            {
                entries[i].bulk = Some(attributes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::inventory::{entries, observe_file};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn bulk_matches_individual_observations_and_ignores_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for i in 0..520 {
            fs::write(root.join(format!("episode {i} 実.mkv")), b"test").unwrap();
        }
        fs::create_dir(root.join("Specials")).unwrap();
        symlink("episode 1 実.mkv", root.join("link.mkv")).unwrap();
        compare(&root, Some(520));
        for n in 0..100 {
            assert!(regular(&vec![0; n]).is_none());
        }
    }

    fn compare(root: &Path, expected: Option<usize>) {
        let mut listing = entries(root).unwrap();
        let mount = smb::Mounted::fixture(root);
        let mut count = 0;
        let started = std::time::Instant::now();
        fill(root, &mut listing, &mount).unwrap();
        let bulk_time = started.elapsed();
        let started = std::time::Instant::now();
        for row in listing {
            let meta = row.entry.metadata().unwrap();
            if !meta.is_file() {
                assert!(row.bulk.is_none());
                continue;
            }
            let name = row.name.to_string_lossy().to_string();
            let class = ("primary", None);
            let one = observe_file(
                name.clone(),
                &row.entry.path(),
                class,
                &meta,
                &meta,
                Some(&mount),
            )
            .unwrap();
            let many = row
                .bulk
                .expect("missing bulk file")
                .observe(name, class, &mount);
            assert_eq!(many, one);
            count += 1;
        }
        eprintln!(
            "{count} files: bulk {bulk_time:?}, individual {:?}",
            started.elapsed()
        );
        assert!(count > 0);
        if let Some(expected) = expected {
            assert_eq!(count, expected);
        }
    }

    #[test]
    #[ignore = "requires a mounted sample directory"]
    fn compare_mounted_sample() {
        compare(
            Path::new(&std::env::var_os("HEYA_TEST_SMB_DIRECTORY").unwrap()),
            None,
        );
    }
}
