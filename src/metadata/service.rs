//! Where the metadata service is. Only its address is needed.
use anyhow::{Context, Result};
use heya_metadata_client::Client;
use reqwest::Url;

const PUBLIC: &str = "https://heya.media";

fn setting(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Debug builds use a service only when one is explicitly configured.
fn address() -> Option<String> {
    chosen(setting("HEYA_METADATA_URL"), cfg!(debug_assertions))
}

fn chosen(address: Option<String>, debug: bool) -> Option<String> {
    match address {
        Some(address) => (!address.eq_ignore_ascii_case("off")).then_some(address),
        None => (!debug).then(|| PUBLIC.into()),
    }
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
    Ok(crate::outbound::metadata(address)?)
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
            assert_eq!(chosen(own.clone(), debug), own);
            assert_eq!(chosen(Some("OFF".into()), debug), None);
        }
        assert_eq!(chosen(None, false).as_deref(), Some(PUBLIC));
        // A development build and its tests ask nobody by themselves.
        assert_eq!(chosen(None, true), None);
    }
}
