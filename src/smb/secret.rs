//! Stored secrets are sealed with AES-256-GCM under `keys/smb.key` in the
//! data directory. Each ciphertext is bound to a scope: an SMB credential to its
//! library and path IDs, another secret to what its owner passes.
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    sync::OnceLock,
};

use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, Nonce, Payload},
};
use anyhow::{Context, Result, anyhow, ensure};
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Deserializer};
use sha2::Sha256;
use uuid::Uuid;
use zeroize::Zeroizing;

const KEY: &str = "smb.key";

/// Write-only. Never serialized, logged or shown by `Debug`, and wiped on drop.
#[derive(Clone)]
pub(crate) struct Password(Zeroizing<String>);

impl Password {
    pub(crate) fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub(super) fn expose(&self) -> &str {
        &self.0
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn contains_nul(&self) -> bool {
        self.0.contains('\0')
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(redacted)")
    }
}

impl<'de> Deserialize<'de> for Password {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::new)
    }
}

pub(crate) const SCHEME: &str = "aes-256-gcm-v1";

fn path_scope(library_id: Uuid, path_id: Uuid) -> [u8; 32] {
    let mut scope = [0; 32];
    scope[..16].copy_from_slice(library_id.as_bytes());
    scope[16..].copy_from_slice(path_id.as_bytes());
    scope
}

/// Encode the nonce and the encrypted value together as hex text. `what` names
/// the secret in errors.
pub(crate) fn seal(scope: &[u8], plain: &[u8], what: &str) -> Result<String> {
    seal_bytes(cipher()?, scope, plain, what)
}

pub(crate) fn open(scope: &[u8], text: &str, what: &str) -> Result<Zeroizing<Vec<u8>>> {
    open_bytes(cipher()?, scope, text, what)
}

fn seal_bytes(cipher: &Aes256Gcm, scope: &[u8], plain: &[u8], what: &str) -> Result<String> {
    let mut nonce = [0; 12];
    OsRng.fill_bytes(&mut nonce);
    let sealed = cipher
        .encrypt(
            &Nonce::<Aes256Gcm>::from(nonce),
            Payload {
                msg: plain,
                aad: scope,
            },
        )
        .map_err(|_| anyhow!("encrypt {what}"))?;
    let mut encoded = hex::encode(nonce);
    encoded.push_str(&hex::encode(sealed));
    Ok(encoded)
}

fn open_bytes(
    cipher: &Aes256Gcm,
    scope: &[u8],
    text: &str,
    what: &str,
) -> Result<Zeroizing<Vec<u8>>> {
    let invalid = || anyhow!("invalid {what}");
    let bytes = hex::decode(text).map_err(|_| invalid())?;
    let (nonce, sealed) = bytes.split_at_checked(12).ok_or_else(invalid)?;
    let nonce: [u8; 12] = nonce.try_into().map_err(|_| invalid())?;
    let plain = cipher
        .decrypt(
            &Nonce::<Aes256Gcm>::from(nonce),
            Payload {
                msg: sealed,
                aad: scope,
            },
        )
        .map_err(|_| {
            anyhow!("decrypt {what}. Restore keys/{KEY} from the data directory backup")
        })?;
    Ok(Zeroizing::new(plain))
}

/// Encode the nonce and the encrypted username/password together as hex text.
pub(crate) fn seal_path(
    library_id: Uuid,
    path_id: Uuid,
    username: &Password,
    password: &Password,
) -> Result<String> {
    seal_with(cipher()?, library_id, path_id, username, password)
}

fn seal_with(
    cipher: &Aes256Gcm,
    library_id: Uuid,
    path_id: Uuid,
    username: &Password,
    password: &Password,
) -> Result<String> {
    let mut plain = Zeroizing::new(Vec::new());
    plain.extend_from_slice(username.expose().as_bytes());
    plain.push(0);
    plain.extend_from_slice(password.expose().as_bytes());
    seal_bytes(
        cipher,
        &path_scope(library_id, path_id),
        &plain,
        "SMB credential",
    )
}

pub(super) fn open_path(
    library_id: Uuid,
    path_id: Uuid,
    text: &str,
) -> Result<(Password, Password)> {
    open_with(cipher()?, library_id, path_id, text)
}

fn open_with(
    cipher: &Aes256Gcm,
    library_id: Uuid,
    path_id: Uuid,
    text: &str,
) -> Result<(Password, Password)> {
    let invalid = || anyhow!("invalid SMB credential");
    let plain = open_bytes(
        cipher,
        &path_scope(library_id, path_id),
        text,
        "SMB credential",
    )?;
    let plain = std::str::from_utf8(&plain).map_err(|_| invalid())?;
    let (username, password) = plain.split_once('\0').ok_or_else(invalid)?;
    ensure!(
        !username.is_empty() && !password.contains('\0'),
        "invalid SMB credential"
    );
    Ok((
        Password::new(username.to_owned()),
        Password::new(password.to_owned()),
    ))
}

/// Sign `message` with a key that is derived from the server's for this
/// `purpose` alone. The same input gives the same result in this data directory.
pub(crate) fn mac(purpose: &str, message: &[u8]) -> Result<[u8; 32]> {
    Ok(mac_with(server_key()?, purpose, message))
}

fn mac_with(key: &[u8; 32], purpose: &str, message: &[u8]) -> [u8; 32] {
    let sign = |key: &[u8], text: &[u8]| -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("any key length");
        mac.update(text);
        mac.finalize().into_bytes().into()
    };
    sign(&*Zeroizing::new(sign(key, purpose.as_bytes())), message)
}

fn server_key() -> Result<&'static [u8; 32]> {
    static SERVER: OnceLock<Zeroizing<[u8; 32]>> = OnceLock::new();
    if let Some(key) = SERVER.get() {
        return Ok(key);
    }
    let key = key(&crate::storage::dir("keys"))?;
    Ok(SERVER.get_or_init(|| key))
}

fn cipher() -> Result<&'static Aes256Gcm> {
    static CIPHER: OnceLock<Aes256Gcm> = OnceLock::new();
    if let Some(cipher) = CIPHER.get() {
        return Ok(cipher);
    }
    let cipher = Aes256Gcm::new_from_slice(server_key()?).expect("32-byte key");
    Ok(CIPHER.get_or_init(|| cipher))
}

/// Read the key, or create it once. Another process may create it at the same
/// time, so a new key is written privately and then linked into place.
fn key(dir: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let path = dir.join(KEY);
    match read(&path) {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
        result => return result,
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            return Err(error).with_context(|| format!("create {}", dir.display()));
        }
        _ => {}
    }
    let mut key = Zeroizing::new([0; 32]);
    OsRng.fill_bytes(&mut key[..]);
    let temp = dir.join(format!(".{KEY}.{}", Uuid::new_v4()));
    let written = write(&temp, &key[..]).and_then(|()| fs::hard_link(&temp, &path));
    let _ = fs::remove_file(&temp);
    match written {
        Ok(()) => {
            #[cfg(unix)]
            fs::File::open(dir)?.sync_all()?;
            tracing::info!(path = %path.display(), "created the SMB credential key. Back it up with the data directory");
            Ok(key)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read(&path),
        Err(error) => Err(error).with_context(|| format!("create {}", path.display())),
    }
}

fn write(path: &Path, key: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(key)?;
    file.sync_all()
}

fn read(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let link = fs::symlink_metadata(path)?;
    ensure!(link.is_file(), "{} must be a regular file", path.display());
    let mut file = fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata()?.permissions().mode();
        ensure!(
            mode & 0o077 == 0,
            "{} is readable by other users. Run chmod 600 on it",
            path.display()
        );
    }
    let mut key = Zeroizing::new([0; 32]);
    file.read_exact(&mut key[..])
        .with_context(|| format!("{} must hold 32 bytes", path.display()))?;
    ensure!(
        file.read(&mut [0])? == 0,
        "{} must hold 32 bytes",
        path.display()
    );
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher(key: &[u8; 32]) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(key).unwrap()
    }

    #[test]
    fn round_trips_and_binds_to_the_library_and_path() {
        let cipher = cipher(&[7; 32]);
        let library = Uuid::new_v4();
        let path = Uuid::new_v4();
        let username = Password::new("media\\reader".into());
        let password = Password::new("correct horse".into());
        let sealed = seal_with(&cipher, library, path, &username, &password).unwrap();
        let (user, pass) = open_with(&cipher, library, path, &sealed).unwrap();
        assert_eq!(user.expose(), username.expose());
        assert_eq!(pass.expose(), password.expose());
        assert!(open_with(&cipher, Uuid::new_v4(), path, &sealed).is_err());
        assert!(open_with(&cipher, library, Uuid::new_v4(), &sealed).is_err());
        assert!(open_with(&self::cipher(&[8; 32]), library, path, &sealed).is_err());
        assert_ne!(
            seal_with(&cipher, library, path, &username, &password).unwrap(),
            sealed
        );
    }

    #[test]
    fn binds_other_secrets_to_their_scope() {
        let cipher = cipher(&[7; 32]);
        let account = Uuid::new_v4();
        let scope = crate::scrobble::scope(account);
        let sealed = seal_bytes(&cipher, &scope, b"token", "test").unwrap();
        assert_eq!(
            *open_bytes(&cipher, &scope, &sealed, "test").unwrap(),
            b"token"
        );
        let other = crate::scrobble::scope(Uuid::new_v4());
        assert!(open_bytes(&cipher, &other, &sealed, "test").is_err());
        assert!(open_bytes(&cipher, account.as_bytes(), &sealed, "test").is_err());
    }

    /// Sealed by the release before `seal_bytes` existed.
    #[test]
    fn opens_earlier_smb_ciphertext() {
        let cipher = cipher(&[7; 32]);
        let id = Uuid::from_bytes([1; 16]);
        let sealed =
            "000102030405060708090a0b6ae48814787bd93a12d197f996d6355ca7d70d348a3f2e77c7521ea165";
        let (user, pass) = open_with(&cipher, id, id, sealed).unwrap();
        assert_eq!((user.expose(), pass.expose()), ("reader", "secret"));
    }

    #[test]
    fn a_signature_depends_on_the_key_the_purpose_and_the_message() {
        let first = mac_with(&[7; 32], "one", b"text");
        assert_eq!(first, mac_with(&[7; 32], "one", b"text"));
        assert_ne!(first, mac_with(&[8; 32], "one", b"text"));
        assert_ne!(first, mac_with(&[7; 32], "two", b"text"));
        assert_ne!(first, mac_with(&[7; 32], "one", b"other"));
    }

    #[test]
    fn redacts_passwords() {
        let password: Password = serde_json::from_str("\"hunter2\"").unwrap();
        assert_eq!(format!("{password:?}"), "Password(redacted)");
        assert!(!format!("{:?}", Some(&password)).contains("hunter2"));
    }

    #[test]
    fn creates_one_private_key() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("keys");
        let first = key(&dir).unwrap();
        assert_eq!(*key(&dir).unwrap(), *first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join(KEY)), 0o600);
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_loose_or_damaged_keys() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("keys");
        key(&dir).unwrap();
        let path = dir.join(KEY);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(key(&dir).unwrap_err().to_string().contains("chmod 600"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, [1; 31]).unwrap();
        assert!(key(&dir).is_err());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(root.path(), &path).unwrap();
        assert!(key(&dir).is_err());
    }
}
