use super::openapi::TICKET_SECURITY;
use super::openapi::{media_types, request_header, response_header};
use axum::body::Bytes;

use super::*;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
pub mod browse;
pub use ::server::http::client::*;
use aide::axum::{
    ApiRouter,
    routing::{delete_with, get_with, post_with, put_with},
};
use axum::Json;
use sqlx::PgPool;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().merge(browse::routes()).merge(artwork::routes()).merge(music_people::routes()).merge(music_files::routes())
        .api_route("/v1/sessions",post_with(login,|op|{
            use super::admin::errors;
            let op=errors::<400>(op,&["invalid_input"]);
            let op=errors::<401>(op,&["invalid_credentials"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("login").tag("Sessions").summary("Sign in for 30 days").response::<200,Json<Login>>()
        }))
        .api_route("/v1/sessions/current",get_with(profile,|op|protected(op).id("currentSession").tag("Sessions")
            .summary("Identify the signed-in user and server role").response::<200,Json<Profile>>()))
        .api_route("/v1/sessions/current",delete_with(logout,|op|signed_in(op).id("logout").tag("Sessions")
            .summary("Revoke this session and its file tickets").response::<204,()>()))
        .api_route("/v1/sessions/others",delete_with(sign_out_others,|op|signed_in(op).id("signOutOtherSessions").tag("Sessions")
            .summary("Revoke every other session of this account and their file tickets").response::<200,Json<SignedOut>>()))
        .api_route("/v1/account/password",put_with(change_password,|op|{
            use super::admin::errors;
            let op=errors::<400>(protected(op),&["invalid_input"]);
            let op=errors::<403>(op,&["sign_in_required","wrong_password"]);
            let op=errors::<429>(op,&["busy","too_many_attempts"]);
            errors::<503>(op,&["service_unavailable"]).id("changeOwnPassword").tag("Sessions")
                .summary("Change your own password and end your other sign-ins").response::<204,()>()
        }))
        .api_route("/v1/libraries",get_with(libraries,|op|protected(op).id("libraries").tag("Library")
            .summary("List libraries this user can read").response::<200,Json<Vec<Library>>>()))
        .api_route("/v1/items",get_with(items,|op|protected(op).id("items").tag("Library")
            .summary("Browse roots or children and search accessible items").response::<200,Json<Vec<Item>>>()))
        .api_route("/v1/items/{id}",get_with(detail,|op|protected(op).id("item").tag("Library")
            .summary("Get an item, its metadata and playback sources").response::<200,Json<Detail>>()))
        .api_route("/v1/items/{id}/lyrics",get_with(lyrics::read,|op|protected(op).id("trackLyrics").tag("Playback")
            .summary("Read lyrics for a granted track: its own, else found online")
            .response::<200,Json<Vec<lyrics::LyricLine>>>().response::<409,Json<Problem>>().response::<422,Json<Problem>>()))
        .api_route("/v1/items/{id}/lyrics/sheet",get_with(lyrics::sheet,|op|protected(op).id("songLyrics").tag("Playback")
            .summary("Read the lyrics of a granted track with word times, thanks and what else there is")
            .response::<200,Json<lyrics::Sheet>>().response::<409,Json<Problem>>().response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/lyrics/choice",put_with(lyrics::choose,|op|protected(op).id("chooseSongLyrics").tag("Playback")
            .summary("Choose, hide or shift the lyrics of a track for this account")
            .response::<200,Json<lyrics::Sheet>>().response::<400,Json<Problem>>().response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/share",get_with(share::read,|op|protected(op).id("shareLink").tag("Library")
            .summary("Read the public address of music, a film or a part of a series at heya.media")
            .response::<200,Json<share::ShareLink>>().response::<404,Json<Problem>>()))
        .api_route("/v1/items/{id}/waveform",get_with(waveform::read,|op|protected(op).id("trackWaveform").tag("Playback")
            .summary("Read the loudness shape of a granted track; 202 while the server reads it")
            .response::<200,Json<waveform::Waveform>>().response::<202,Json<waveform::Waveform>>().response::<404,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/catalog",get_with(music_artist::read,|op|protected(op).id("musicArtistCatalog").tag("Library")
            .summary("Match an artist's popular songs and releases to the library")
            .response::<200,Json<music_artist::ArtistCatalog>>()))
        .api_route("/v1/music/releases",get_with(music_releases::read,|op|protected(op).id("musicReleases").tag("Library")
            .summary("Read new and coming releases of the artists that this account plays or loves")
            .response::<200,Json<music_releases::MusicReleases>>()))
        .api_route("/v1/music/artists/{id}/members",get_with(music_lookup::members,|op|protected(op).id("musicArtistMembers").tag("Library")
            .summary("Read an artist's band members and groups")
            .description("Asks the metadata service on first use and keeps the answer. Send the request again while `state` is `pending`.")
            .response::<200,Json<music_lookup::ArtistBand>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/biography",get_with(biography::read,|op|protected(op).id("musicArtistBiography").tag("Library")
            .summary("Read an artist's biography in one language")
            .description("Ask beside the artist's page when `overview_language` is another language than the reader's. Without a `text` the one of the page stays. Send the request again after a few seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<biography::Biography>>()
            .response::<400,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/concerts",get_with(concerts::read,|op|protected(op).id("musicArtistConcerts").tag("Library")
            .summary("Read an artist's concerts")
            .description("Coming concerts, and what was played at past ones with the library's own songs. Ask only when somebody opens the artist. Send the request again after a few seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<concerts::Concerts>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/facts",get_with(facts::read,|op|protected(op).id("itemFacts").tag("Library")
            .summary("Read what links an item to others")
            .description("Film and series facts include soundtracks, prizes, source works and places. Music facts include credits, labels, studios, song families and memberships. Ask beside the page. A group without entries is left out. Send the request again after `retry_after` seconds while `state` is `pending`, a few times at most.")
            .response::<200,Json<facts::Facts>>()
            .response::<404,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/people/{id}/facts",get_with(facts::person,|op|protected(op).id("personFacts").tag("Library")
            .summary("Read the prizes of a person")
            .description("With the titles of the library that they were for. It is the answer of `/v1/items/{id}/facts` and works like it.")
            .response::<200,Json<facts::Facts>>()
            .response::<404,Json<Problem>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/news",get_with(concerts::news,|op|protected(op).id("musicArtistNews").tag("Library")
            .summary("Read titles of music papers about an artist")
            .description("Stories of the last 30 days. Ask only when somebody opens the artist.")
            .response::<200,Json<concerts::News>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/music/artists/{id}/videos",get_with(music_lookup::videos,|op|protected(op).id("musicArtistVideos").tag("Library")
            .summary("Read an artist's official videos")
            .description("Asks the metadata service on first use and keeps the answer. Send the request again while `state` is `pending`.")
            .response::<200,Json<music_lookup::MusicVideos>>()
            .response::<503,Json<Problem>>()))
        .api_route("/v1/items/{id}/chapters",get_with(reading::chapters,|op|protected(op).id("audiobookChapters").tag("Library")
            .summary("Read a page of audiobook chapters and account progress")
            .response::<200,Json<reading::ChapterPage>>().response::<404,Json<Problem>>()))
        .api_route("/v1/listens",put_with(progress::listens::save,|op|protected(op).id("reportListens").tag("Playback")
            .summary("Report plays of songs, such as ones made without the server").response::<200,Json<progress::listens::ListenResults>>()))
        .api_route("/v1/items/{id}/progress",put_with(progress::save,|op|protected(op).id("progress").tag("Playback")
            .summary("Save the current user's playback or reading position").response::<200,Json<Item>>().response::<204,()>().response::<400,Json<Problem>>()))
        .api_route("/v1/files/{id}/artwork", get_with(files::artwork, |op| {
            protected(op).id("localArtwork").tag("Library")
                .summary("Read an image from a granted library")
                .response_with::<200, Bytes, _>(|r| {
                    media_types(r, &["image/jpeg", "image/png", "image/webp", "image/gif"])
                })
                .response::<409, Json<Problem>>()
                .response::<503, Json<Problem>>()
        }))
        .api_route("/v1/files/{id}/ticket",post_with(files::ticket,|op|protected(op).id("ticket").tag("Playback")
            .summary("Create a URL for a player that cannot set authorization headers").response::<200,Json<files::Ticket>>()))
        .api_route("/v1/files/{id}/ticket",delete_with(files::release,|op|protected(op).id("releaseTicket").tag("Playback")
            .summary("End a file ticket of this sign-in before it expires").response::<204,()>()))
        .api_route("/v1/files/{id}/content", get_with(files::content, |op| {
            request_header(op, "Range", "A single byte range, for example bytes=0-4095.")
                .with(protected)
                .security_requirement(TICKET_SECURITY)
                .id("content").tag("Playback")
                .summary("Stream a local file or a single byte range")
                .description("GET and HEAD support Range. A file ticket takes precedence over a bearer token when both are supplied. The response media type depends on the file.")
                .response_with::<200, Bytes, _>(|r| {
                    response_header(media_types(r, &["*/*"]), "Accept-Ranges", "bytes")
                })
                .response_with::<206, Bytes, _>(|r| {
                    response_header(media_types(r, &["*/*"]), "Accept-Ranges", "bytes")
                        .with(|r| response_header(r, "Content-Range", "The served byte range and full file length."))
                })
                .response::<409, Json<Problem>>()
                .response_with::<416, (), _>(|r| {
                    response_header(r, "Content-Range", "The full file length, in the form bytes */length.")
                        .description("Invalid or unsatisfiable byte range")
                })
                .response::<503, Json<Problem>>()
        }))
}
