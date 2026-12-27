//! Stored secrets are sealed under `keys/smb.key` in the data directory. Each
//! ciphertext is bound to a scope: an SMB credential to its library and path
//! IDs, another secret to what its owner passes.
use std::sync::OnceLock;

use anyhow::{Result, anyhow, ensure};
use heya_keys::Keys;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::Password;

pub(crate) use heya_keys::SCHEME;

const WHAT: &str = "SMB credential";

fn keys() -> Result<&'static Keys> {
    static KEYS: OnceLock<Keys> = OnceLock::new();
    if let Some(keys) = KEYS.get() {
        return Ok(keys);
    }
    let keys = Keys::load(&crate::storage::dir("keys"), "smb.key")?;
    Ok(KEYS.get_or_init(|| keys))
}

/// Encode the nonce and the encrypted value together as hex text. `what` names
/// the secret in errors.
pub(crate) fn seal(scope: &[u8], plain: &[u8], what: &str) -> Result<String> {
    keys()?.seal(scope, plain, what)
}

pub(crate) fn open(scope: &[u8], text: &str, what: &str) -> Result<Zeroizing<Vec<u8>>> {
    keys()?.open(scope, text, what)
}

/// Sign `message` with a key that is derived from the server's for this
/// `purpose` alone. The same input gives the same result in this data directory.
pub(crate) fn mac(purpose: &str, message: &[u8]) -> Result<[u8; 32]> {
    Ok(keys()?.mac(purpose, message))
}

fn path_scope(library_id: Uuid, path_id: Uuid) -> [u8; 32] {
    let mut scope = [0; 32];
    scope[..16].copy_from_slice(library_id.as_bytes());
    scope[16..].copy_from_slice(path_id.as_bytes());
    scope
}

/// Encode the nonce and the encrypted username/password together as hex text.
pub(crate) fn seal_path(
    library_id: Uuid,
    path_id: Uuid,
    username: &Password,
    password: &Password,
) -> Result<String> {
    seal_with(keys()?, library_id, path_id, username, password)
}

fn seal_with(
    keys: &Keys,
    library_id: Uuid,
    path_id: Uuid,
    username: &Password,
    password: &Password,
) -> Result<String> {
    let mut plain = Zeroizing::new(Vec::new());
    plain.extend_from_slice(username.expose().as_bytes());
    plain.push(0);
    plain.extend_from_slice(password.expose().as_bytes());
    keys.seal(&path_scope(library_id, path_id), &plain, WHAT)
}

pub(super) fn open_path(
    library_id: Uuid,
    path_id: Uuid,
    text: &str,
) -> Result<(Password, Password)> {
    open_with(keys()?, library_id, path_id, text)
}

fn open_with(
    keys: &Keys,
    library_id: Uuid,
    path_id: Uuid,
    text: &str,
) -> Result<(Password, Password)> {
    let invalid = || anyhow!("invalid SMB credential");
    let plain = keys.open(&path_scope(library_id, path_id), text, WHAT)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys of a data directory with this key.
    fn keys(key: [u8; 32]) -> Keys {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("keys");
        Keys::load(&folder, "smb.key").unwrap();
        std::fs::write(folder.join("smb.key"), key).unwrap();
        Keys::load(&folder, "smb.key").unwrap()
    }

    #[test]
    fn round_trips_and_binds_to_the_library_and_path() {
        let ours = keys([7; 32]);
        let library = Uuid::new_v4();
        let path = Uuid::new_v4();
        let username = Password::new("media\\reader".into());
        let password = Password::new("correct horse".into());
        let sealed = seal_with(&ours, library, path, &username, &password).unwrap();
        let (user, pass) = open_with(&ours, library, path, &sealed).unwrap();
        assert_eq!(user.expose(), username.expose());
        assert_eq!(pass.expose(), password.expose());
        assert!(open_with(&ours, Uuid::new_v4(), path, &sealed).is_err());
        assert!(open_with(&ours, library, Uuid::new_v4(), &sealed).is_err());
        assert!(open_with(&keys([8; 32]), library, path, &sealed).is_err());
    }

    #[test]
    fn binds_other_secrets_to_their_scope() {
        let keys = keys([7; 32]);
        let account = Uuid::new_v4();
        let scope = crate::scrobble::scope(account);
        let sealed = keys.seal(&scope, b"token", "test").unwrap();
        assert_eq!(*keys.open(&scope, &sealed, "test").unwrap(), b"token");
        let other = crate::scrobble::scope(Uuid::new_v4());
        assert!(keys.open(&other, &sealed, "test").is_err());
        assert!(keys.open(account.as_bytes(), &sealed, "test").is_err());
    }

    /// Sealed by an early release.
    #[test]
    fn opens_earlier_smb_ciphertext() {
        let id = Uuid::from_bytes([1; 16]);
        let sealed =
            "000102030405060708090a0b6ae48814787bd93a12d197f996d6355ca7d70d348a3f2e77c7521ea165";
        let (user, pass) = open_with(&keys([7; 32]), id, id, sealed).unwrap();
        assert_eq!((user.expose(), pass.expose()), ("reader", "secret"));
    }

    /// The signatures name this server to apps and to the metadata service, so
    /// they stay the same in every version.
    #[test]
    fn signatures_stay_the_same() {
        assert_eq!(
            hex::encode(keys([7; 32]).mac("heya.server.id", &[])),
            "943e5e24751d0931feb8fbc8aadefc2d85022e6460298d052e41b2d778e7ef3e"
        );
    }
}
