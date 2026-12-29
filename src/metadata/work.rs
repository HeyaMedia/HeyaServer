use heya_metadata_client::Error;
/// Libraries that have metadata lookups on, as `l`.
pub const ACTIVE_LIBRARIES: &str = "libraries l
    JOIN libraries_config cfg ON cfg.library_id=l.id AND cfg.library_path_id IS NULL
      AND cfg.key='metadata_lookups' AND cfg.value='true' AND l.removed_at IS NULL";

pub const ACTIVE: &str = "JOIN entities e ON e.id=m.entity_id
    JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
    JOIN libraries_config cfg ON cfg.library_id=l.id AND cfg.library_path_id IS NULL
      AND cfg.key='metadata_lookups' AND cfg.value='true'";

pub fn code(err: &Error) -> &str {
    match err {
        Error::Service { code, .. } => code,
        Error::Protocol => "invalid_response",
        Error::Timeout(_) => "timeout",
        Error::Transport(_) => "service_unavailable",
        _ => "configuration_error",
    }
}
