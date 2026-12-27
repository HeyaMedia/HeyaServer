//! Native SMB shares of the libraries: their saved settings and credentials.
//! The crate `heya-files` speaks to them.
pub(crate) mod secret;
mod server;

pub(crate) use heya_files::smb::{
    Error, Location, Password, Purpose, Server, client, forget, is_url, shares,
};
pub(crate) use secret::{SCHEME, open, seal, seal_path};
pub(crate) use server::load_path;

/// Check the requested directory without scanning or using the client pool.
pub(crate) async fn directory(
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
