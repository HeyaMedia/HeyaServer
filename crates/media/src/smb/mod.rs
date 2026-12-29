//! Native SMB shares of the libraries: their saved settings and credentials.
//! The crate `heya-files` speaks to them.
pub mod secret;
mod server;

pub use heya_files::smb::{
    Error, Location, Password, Purpose, Server, client, forget, is_url, shares,
};
pub use secret::{SCHEME, open, seal, seal_path};
pub use server::load_path;

/// Check the requested directory without scanning or using the client pool.
pub async fn directory(
    location: &Location,
    username: Option<Password>,
    password: Option<Password>,
) -> Result<(), Error> {
    let server = Server {
        id: uuid::Uuid::nil(),
        host: location.host.clone(),
        port: location.port,
        share: location.share.clone(),
        username,
        password,
        blocked: crate::outbound::blocked(&location.host),
        updated_at: chrono::Utc::now(),
    };
    heya_files::smb::directory(server, &location.path).await
}

/// Binds a sealed token to its account. It differs from every SMB scope.
pub fn listenbrainz_scope(account: uuid::Uuid) -> [u8; 29] {
    let mut scope = [0; 29];
    scope[..13].copy_from_slice(b"listenbrainz:");
    scope[13..].copy_from_slice(account.as_bytes());
    scope
}
