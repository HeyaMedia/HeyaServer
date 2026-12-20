use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

const PREFIX: &str = "smb1:";
const UNAVAILABLE: &str = "library root requires the configured read-only SMB mount";
const INVALID: &str =
    "expected smb://HOST/SHARE[/DIRECTORY] without credentials, query, or fragment";

struct Url {
    host: String,
    share: String,
    directory: Vec<String>,
}

impl Url {
    fn parse(value: &str) -> Result<Self> {
        ensure!(
            value.len() <= 4096 && !value.contains(['?', '#']),
            "{INVALID}"
        );
        let (scheme, tail) = value.split_once("://").context(INVALID)?;
        ensure!(scheme.eq_ignore_ascii_case("smb"), "{INVALID}");
        let mut parts = tail.strip_suffix('/').unwrap_or(tail).split('/');
        let host = parts.next().context(INVALID)?;
        ensure!(
            host.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }),
            "{INVALID}"
        );
        let share = component(parts.next().context(INVALID)?).context(INVALID)?;
        let directory = parts
            .map(component)
            .collect::<Option<_>>()
            .context(INVALID)?;
        Ok(Self {
            host: host.to_ascii_lowercase(),
            share,
            directory,
        })
    }

    fn matches_share(&self, other: &Self) -> bool {
        self.host == other.host && self.share.eq_ignore_ascii_case(&other.share)
    }

    fn canonical(&self) -> String {
        let mut url = format!("smb://{}", self.host);
        for part in
            std::iter::once(self.share.as_str()).chain(self.directory.iter().map(String::as_str))
        {
            url.push('/');
            for byte in part.bytes() {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    url.push(char::from(byte));
                } else {
                    use std::fmt::Write;
                    let _ = write!(url, "%{byte:02X}");
                }
            }
        }
        url
    }
}

fn component(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        };
        decoded.push(byte);
    }
    let value = String::from_utf8(decoded).ok()?;
    safe_component(&value).then_some(value)
}

fn safe_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && !value.contains(['/', '\\'])
        && !value.chars().any(char::is_control)
}

pub(crate) fn is_url(input: &str) -> bool {
    input
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("smb"))
}

pub(super) fn case_key(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy().to_lowercase()
}

pub(super) fn reconnecting(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
}

pub(super) fn retry_io<T>(mut read: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    use std::{io::ErrorKind, thread, time::Duration};
    for delay_ms in [25, 100, 250] {
        match read() {
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    read()
}

struct Config {
    share: Url,
    mount: PathBuf,
}

impl Config {
    fn load() -> Result<Self> {
        let share = Url::parse(&std::env::var("HEYA_SMB_SHARE").context("set HEYA_SMB_SHARE")?)?;
        ensure!(
            share.directory.is_empty(),
            "HEYA_SMB_SHARE must name a share root"
        );
        let mount = PathBuf::from(std::env::var("HEYA_SMB_MOUNT").context("set HEYA_SMB_MOUNT")?);
        ensure!(
            mount.is_absolute()
                && mount.parent().is_some()
                && !mount.to_string_lossy().chars().any(char::is_control),
            "HEYA_SMB_MOUNT must be an absolute mount directory"
        );
        Ok(Self { share, mount })
    }

    fn stamp_prefix(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.share.canonical());
        digest.update([0]);
        digest.update(self.mount.as_os_str().as_encoded_bytes());
        format!("{PREFIX}{}:", hex::encode(digest.finalize()))
    }

    fn open(&self) -> Result<Mounted> {
        ensure!(mounted(&self.share, &self.mount)?, "{UNAVAILABLE}");
        let meta = fs::symlink_metadata(&self.mount).context(UNAVAILABLE)?;
        ensure!(
            meta.is_dir() && self.mount.canonicalize().context(UNAVAILABLE)? == self.mount,
            "HEYA_SMB_MOUNT must be a canonical mount directory"
        );
        // Check the mount table before and after the stat to catch an unmount in between.
        ensure!(mounted(&self.share, &self.mount)?, "{UNAVAILABLE}");
        Ok(Mounted {
            path: self.mount.clone(),
            stamp_prefix: self.stamp_prefix(),
            device: device(&meta),
        })
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct Mounted {
    path: PathBuf,
    pub(super) stamp_prefix: String,
    pub(super) device: u64,
}

impl Mounted {
    pub(super) fn contains(&self, path: &Path, meta: &fs::Metadata) -> bool {
        device(meta) == self.device && path.starts_with(&self.path)
    }

    #[cfg(test)]
    pub(super) fn fixture(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            stamp_prefix: "smb1:fixture:".to_owned(),
            device: device(&path.metadata().unwrap()),
        }
    }
}

#[cfg(unix)]
fn device(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.dev()
}

#[cfg(not(unix))]
fn device(_: &fs::Metadata) -> u64 {
    0
}

fn resolve(input: &str) -> Result<(Url, PathBuf, Mounted)> {
    let mut url = Url::parse(input)?;
    let config = Config::load()?;
    ensure!(
        url.matches_share(&config.share),
        "SMB URL is outside HEYA_SMB_SHARE"
    );
    url.share = config.share.share.clone();
    let mounted = config.open()?;
    let mut path = config.mount;
    for part in &url.directory {
        let expected = case_key(part.as_ref());
        let matching = retry_io(|| {
            let mut matching = 0;
            for entry in fs::read_dir(&path)? {
                if case_key(&entry?.file_name()) == expected {
                    matching += 1;
                }
            }
            Ok(matching)
        })
        .context("read SMB library parent directory")?;
        ensure!(
            matching == 1,
            "SMB library directory is missing or has a case-colliding name"
        );
        path.push(part);
        let meta =
            retry_io(|| fs::symlink_metadata(&path)).context("open SMB library directory")?;
        ensure!(
            meta.is_dir() && mounted.contains(&path, &meta),
            "SMB library path leaves the mounted share"
        );
    }
    ensure!(
        path.canonicalize()? == path,
        "SMB library path must use its canonical name"
    );
    Ok((url, path, mounted))
}

pub(crate) async fn registration(input: String) -> Result<(String, String)> {
    tokio::task::spawn_blocking(move || {
        let (url, path, _) = resolve(&input)?;
        Ok((
            url.canonical(),
            path.to_str().context("mount path is not UTF-8")?.to_owned(),
        ))
    })
    .await?
}

// Administration accepts approved absolute paths as well as SMB URLs.
// Never register a directory inside the configured mount as local storage.
pub(crate) async fn mounted_url(path: &Path) -> Result<Option<String>> {
    let Some(mount) = std::env::var_os("HEYA_SMB_MOUNT").filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let Ok(relative) = path.strip_prefix(Path::new(&mount)) else {
        return Ok(None);
    };
    let mut url = Config::load()?.share;
    for entry in relative.components() {
        let name = entry.as_os_str().to_str().context(INVALID)?;
        ensure!(safe_component(name), "{INVALID}");
        url.directory.push(name.to_owned());
    }
    let (canonical, resolved) = registration(url.canonical()).await?;
    ensure!(Path::new(&resolved) == path, "{UNAVAILABLE}");
    Ok(Some(canonical))
}

pub(super) fn scan_mount(url: &str, registered_root: &Path) -> Result<Mounted> {
    let (_, path, mount) = resolve(url).context(UNAVAILABLE)?;
    ensure!(
        path == registered_root,
        "library root differs from the registered SMB mount path"
    );
    Ok(mount)
}

pub(super) async fn probe_mount(url: &str, registered_root: &str) -> Result<Mounted> {
    let url = Url::parse(url)?;
    let registered_root = PathBuf::from(registered_root);
    tokio::task::spawn_blocking(move || {
        let config = Config::load().context(UNAVAILABLE)?;
        let mut path = config.mount.clone();
        path.extend(&url.directory);
        ensure!(
            url.matches_share(&config.share) && path == registered_root,
            "{UNAVAILABLE}"
        );
        let mount = config.open().context(UNAVAILABLE)?;
        let meta = retry_io(|| fs::symlink_metadata(&path)).context(UNAVAILABLE)?;
        ensure!(
            meta.is_dir()
                && mount.contains(&path, &meta)
                && retry_io(|| path.canonicalize()).context(UNAVAILABLE)? == path,
            "{UNAVAILABLE}"
        );
        Ok(mount)
    })
    .await?
}

pub(super) fn stamp_parts(stamp: &str) -> Option<(&str, &str)> {
    stamp.strip_prefix(PREFIX)?.split_once(':')
}

fn check_stamp_mount(path: &Path, stamp: &str) -> Result<()> {
    let config = Config::load()?;
    ensure!(
        path.starts_with(&config.mount) && stamp.starts_with(&config.stamp_prefix()),
        "{UNAVAILABLE}"
    );
    ensure!(mounted(&config.share, &config.mount)?, "{UNAVAILABLE}");
    Ok(())
}

pub(super) fn file_on_mount(path: &Path, stamp: &str) -> bool {
    check_stamp_mount(path, stamp).is_ok()
}

pub(crate) async fn check_before_open(root: &str, stamp: &str) -> Result<()> {
    if !stamp.starts_with(PREFIX) {
        return Ok(());
    }
    let root = PathBuf::from(root);
    let stamp = stamp.to_owned();
    tokio::task::spawn_blocking(move || check_stamp_mount(&root, &stamp)).await?
}

// Kernel mount sources can contain a username on macOS. Strip it without logging it.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn matches_source(share: &Url, source: &str, escaped: bool) -> bool {
    let Some(source) = source.strip_prefix("//") else {
        return false;
    };
    let Some((host, name)) = source.split_once('/') else {
        return false;
    };
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    if !host.eq_ignore_ascii_case(&share.host) || !safe_component(name) {
        return false;
    }
    if name.eq_ignore_ascii_case(&share.share) {
        return true;
    }
    escaped && component(name).is_some_and(|name| name.eq_ignore_ascii_case(&share.share))
}

#[cfg(target_os = "macos")]
fn mounted(share: &Url, path: &Path) -> Result<bool> {
    use std::{ffi::OsStr, mem::MaybeUninit, os::unix::ffi::OsStrExt, ptr};

    // MNT_NOWAIT returns cached kernel data. The mount utility also queries volume attributes.
    // A null buffer with size zero asks the kernel for the current number of entries.
    let count = unsafe { libc::getfsstat(ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    ensure!(count > 0, "read SMB mount table");
    let mut buffer = vec![MaybeUninit::<libc::statfs>::uninit(); count as usize + 8];
    let size = std::mem::size_of_val(buffer.as_slice()).try_into()?;
    // The buffer has `size` writable bytes. The kernel initializes the returned entries.
    let count = unsafe { libc::getfsstat(buffer.as_mut_ptr().cast(), size, libc::MNT_NOWAIT) };
    ensure!(
        count > 0 && (count as usize) < buffer.len(),
        "read SMB mount table"
    );
    let entries = buffer[..count as usize].iter().map(|entry| {
        // `getfsstat` succeeded and returned this entry within the allocated buffer.
        let entry = unsafe { entry.assume_init_ref() };
        let name = |field: &[libc::c_char]| {
            field
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect::<Vec<_>>()
        };
        (
            PathBuf::from(OsStr::from_bytes(&name(&entry.f_mntonname))),
            String::from_utf8(name(&entry.f_mntfromname)).unwrap_or_default(),
            name(&entry.f_fstypename) == b"smbfs",
            entry.f_flags & libc::MNT_RDONLY as u32 != 0,
        )
    });
    Ok(macos_mount(entries, share, path))
}

#[cfg(any(target_os = "macos", test))]
fn macos_mount(
    entries: impl IntoIterator<Item = (PathBuf, String, bool, bool)>,
    share: &Url,
    path: &Path,
) -> bool {
    let mut found = false;
    for (target, source, smbfs, read_only) in entries {
        if target == path {
            if found || !read_only || !smbfs || !matches_source(share, &source, true) {
                return false;
            }
            found = true;
        } else if target.starts_with(path) {
            return false;
        }
    }
    found
}

#[cfg(target_os = "linux")]
fn mounted(share: &Url, path: &Path) -> Result<bool> {
    let table = fs::read("/proc/self/mountinfo").context("read SMB mount table")?;
    Ok(linux_mount(&table, share, path))
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn linux_mount(table: &[u8], share: &Url, path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let mut found = false;
    for line in table.split(|&b| b == b'\n') {
        let mut fields = line.split(|&b| b == b' ');
        let Some(root) = fields.nth(3) else { continue };
        let Some(target) = fields.next().and_then(mount_field) else {
            continue;
        };
        let target = Path::new(std::ffi::OsStr::from_bytes(&target));
        if target != path {
            if target.starts_with(path) {
                return false;
            }
            continue;
        }
        let Some(options) = fields.next() else {
            return false;
        };
        let Some(kind) = fields.find(|f| *f == b"-").and_then(|_| fields.next()) else {
            return false;
        };
        let source = fields.next().and_then(mount_field);
        let super_options = fields.next().unwrap_or_default();
        if found
            || root != b"/"
            || !matches!(kind, b"cifs" | b"smb3")
            || !options.split(|&b| b == b',').any(|opt| opt == b"ro")
            || super_options
                .split(|&b| b == b',')
                .any(|opt| opt.starts_with(b"prefixpath="))
            || !source
                .as_deref()
                .and_then(|s| std::str::from_utf8(s).ok())
                .is_some_and(|s| matches_source(share, s, false))
        {
            return false;
        }
        found = true;
    }
    found
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn mount_field(field: &[u8]) -> Option<Vec<u8>> {
    let mut field = field.iter().copied();
    let mut decoded = Vec::new();
    while let Some(byte) = field.next() {
        let byte = if byte == b'\\' {
            match [field.next()?, field.next()?, field.next()?] {
                [b'0', b'4', b'0'] => b' ',
                [b'0', b'1', b'1'] => b'\t',
                [b'0', b'1', b'2'] => b'\n',
                [b'1', b'3', b'4'] => b'\\',
                _ => return None,
            }
        } else {
            byte
        };
        decoded.push(byte);
    }
    Some(decoded)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mounted(_: &Url, _: &Path) -> Result<bool> {
    anyhow::bail!("SMB library mounts require macOS or Linux")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_spaces_and_rejects_unsafe_urls() {
        let url = Url::parse("SMB://MEDIA.local/Shared%20Media/TV/Foreign Series/").unwrap();
        assert_eq!(
            url.canonical(),
            "smb://media.local/Shared%20Media/TV/Foreign%20Series"
        );
        assert_eq!(url.directory, ["TV", "Foreign Series"]);
        for input in [
            "smb://alice:example@media.local/storage",
            "smb://alice%40media.local/storage",
            "smb://media.local:445/storage",
            "smb://media.local/",
            "smb://media.local/storage//TV",
            "smb://media.local/storage/../TV",
            "smb://media.local/storage/%2E%2e/TV",
            "smb://media.local/storage/one%2ftwo",
            "smb://media.local/storage/one%5ctwo",
            "smb://media.local/storage/%00",
            "smb://media.local/storage/%C0%AF",
            "smb://media.local/storage?query",
            "smb://media.local/storage#fragment",
        ] {
            let Err(error) = Url::parse(input) else {
                panic!("accepted {input}")
            };
            assert_eq!(error.to_string(), INVALID);
        }
    }

    #[test]
    fn macos_requires_an_exact_read_only_smb_mount() {
        let share = Url::parse("smb://media.local/Shared%20Media").unwrap();
        let path = Path::new("/tmp/Heya Media");
        let valid = (
            path.to_path_buf(),
            "//guest@media.local/Shared%20Media".to_owned(),
            true,
            true,
        );
        assert!(macos_mount([valid.clone()], &share, path));
        for bad in [
            (valid.0.clone(), valid.1.clone(), true, false),
            (valid.0.clone(), valid.1.clone(), false, true),
            (
                valid.0.clone(),
                valid.1.replace("media.local", "other.local"),
                true,
                true,
            ),
            (
                valid.0.clone(),
                valid.1.replace("Shared%20Media", "Other"),
                true,
                true,
            ),
            (
                PathBuf::from("/tmp/Heya Media Extra"),
                valid.1.clone(),
                true,
                true,
            ),
        ] {
            assert!(!macos_mount([bad], &share, path));
        }
        assert!(!macos_mount([valid.clone(), valid.clone()], &share, path));
        let nested = (path.join("Nested"), String::new(), false, true);
        assert!(!macos_mount([valid, nested], &share, path));
    }

    #[cfg(unix)]
    #[test]
    fn linux_requires_the_root_of_a_read_only_cifs_mount() {
        let share = Url::parse("smb://media.local/Shared%20Media").unwrap();
        let path = Path::new("/mnt/Heya Media");
        let valid = "36 35 0:44 / /mnt/Heya\\040Media ro,nosuid shared:1 - cifs //media.local/Shared\\040Media ro,vers=3.1.1\n";
        assert!(linux_mount(valid.as_bytes(), &share, path));
        assert!(linux_mount(
            valid.replace("cifs", "smb3").as_bytes(),
            &share,
            path
        ));
        for bad in [
            valid.replace(" ro,nosuid", " rw,nosuid"),
            valid.replace(" / /mnt/", " /Subset /mnt/"),
            valid.replace("vers=3.1.1", "vers=3.1.1,prefixpath=Subset"),
            valid.replace("media.local", "other.local"),
            valid.replace("cifs", "nfs"),
            valid.replace("/mnt/Heya\\040Media", "/mnt/Heya\\040MediaExtra"),
            format!("{valid}{valid}"),
            format!(
                "{valid}37 36 0:44 /Subset /mnt/Heya\\040Media/Nested ro - cifs //media.local/Shared\\040Media ro\n"
            ),
        ] {
            assert!(!linux_mount(bad.as_bytes(), &share, path));
        }
    }
}
