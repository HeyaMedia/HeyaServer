// Computing the layout of the Jellyfin suggestions future needs more than 128 queries.
#![recursion_limit = "256"]

use ::server::*;
pub mod http;
