// Computing the layout of a playlist sync future needs more than 128 queries.
#![recursion_limit = "256"]

use heya_base::{addresses, db, environment as runtime, outbound};
use heya_server_media::{http, library, rights, smb};
pub mod scrobble;
pub mod services;
