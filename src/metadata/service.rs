//! Where the metadata service is, and who this server is there. The service is
//! open to everybody: nobody signs up, and it learns nothing about the server.
use anyhow::{Context, Result};
use heya_metadata_client::Client;
use reqwest::Url;

const PUBLIC: &str = "https://heya.media";
const LOCAL: &str = "http://127.0.0.1:3071";

fn setting(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The address of the service. None when `HEYA_METADATA_URL` is `off`, and in a
/// development build that names neither an address nor a token.
fn address() -> Option<String> {
    chosen(
        setting("HEYA_METADATA_URL"),
        setting("HEYA_METADATA_TOKEN").is_some(),
        cfg!(debug_assertions),
    )
}

fn chosen(address: Option<String>, token: bool, debug: bool) -> Option<String> {
    match address {
        Some(address) => (!address.eq_ignore_ascii_case("off")).then_some(address),
        None if !debug => Some(PUBLIC.into()),
        None => token.then(|| LOCAL.into()),
    }
}

/// The token that an operator gave out, or else a random identity that belongs
/// to the key of this server. It stays the same, and says nothing about it.
fn token() -> Result<String> {
    if let Some(token) = crate::first_start::secret("HEYA_METADATA_TOKEN")? {
        return Ok(token);
    }
    let own = crate::smb::secret::mac("heya.metadata.identity", &[])?;
    Ok(format!("open_{}", hex::encode(own)))
}

/// Whether this server asks a metadata service at all.
pub(crate) fn configured() -> bool {
    address().is_some_and(|address| {
        Url::parse(&address)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| !crate::outbound::blocked(&host))
    })
}

/// None when no service is to be asked.
pub(crate) fn client() -> Result<Option<Client>> {
    if !configured() {
        return Ok(None);
    }
    address().as_deref().map(client_at).transpose()
}

pub(crate) fn client_at(address: &str) -> Result<Client> {
    Ok(crate::outbound::metadata(address, &token()?)?)
}

/// For what cannot be done without the service.
pub(crate) fn required() -> Result<Client> {
    client()?.context("no metadata service is configured")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_asks_the_public_service_unless_it_is_told_otherwise() {
        let own = Some("http://metadata.example:3071".to_owned());
        for debug in [true, false] {
            assert_eq!(chosen(own.clone(), false, debug), own);
            assert_eq!(chosen(Some("OFF".into()), true, debug), None);
        }
        assert_eq!(chosen(None, false, false).as_deref(), Some(PUBLIC));
        assert_eq!(chosen(None, true, false).as_deref(), Some(PUBLIC));
        // A development build and its tests ask nobody by themselves.
        assert_eq!(chosen(None, false, true), None);
        assert_eq!(chosen(None, true, true).as_deref(), Some(LOCAL));
    }
}
