//! The part of the Subsonic API, with OpenSubsonic's additions, that music apps
//! need, so that they can use Heya.
//!
//! It is off by default and separate from Heya's own API. Rights come from
//! `crate::rights` alone. A call that Heya does not have is refused as such.

mod answer;
mod lists;
mod marks;
mod media;
mod params;
pub(super) mod password;
mod playlists;
mod server;
mod session;
mod songs;

use axum::{
    Router,
    body::Bytes,
    extract::{FromRequest, Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use sqlx::PgPool;

use super::{ApiError, apps::Switch, sign_in::Peer};
use answer::{Answer, Form, Node, Refusal};
use params::Params;
use session::Caller;

pub(super) const SWITCH: Switch = Switch {
    setting: "subsonic_api",
    app: "subsonic",
};

/// The account that the values of a call name, or its key, before they are checked.
pub(super) fn asker(text: &str) -> (Option<String>, Option<Vec<u8>>) {
    let params = Params::read(text);
    let key = params.get("apiKey");
    (
        params
            .get("u")
            .filter(|name| !name.contains('\0'))
            .map(str::to_owned),
        key.map(|key| crate::account::App::Subsonic.digest(key)),
    )
}

/// The calls below `/rest/` while the setting is on, and `others` for the rest.
pub(super) fn or(pool: PgPool, others: Router) -> Router {
    others.layer(middleware::from_fn_with_state(pool, gate))
}

async fn gate(State(pool): State<PgPool>, peer: Peer, request: Request, next: Next) -> Response {
    let call = match request.uri().path().strip_prefix("/rest/") {
        Some(call) if !call.contains('/') => call.to_owned(),
        _ => return next.run(request).await,
    };
    match SWITCH.enabled(&pool).await {
        Ok(true) => {}
        Ok(false) => return next.run(request).await,
        Err(error) => return ApiError::unavailable(error).into_response(),
    }
    let call = call.strip_suffix(".view").unwrap_or(&call).to_owned();
    let mut params = Params::read(request.uri().query().unwrap_or_default());
    let headers = request.headers().clone();
    // The answer to a form that cannot be read still has the form that was asked for.
    let result = match read_form(request).await {
        Ok(form) => {
            params.add(form);
            answer(&pool, &call, &peer, &params, &headers).await
        }
        Err(refusal) => Err(refusal),
    };
    let mut response = result.unwrap_or_else(|refusal| refusal.answer(Form::of(&params)));
    let headers = response.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("private, no-store"));
    // The address holds the proof of the password.
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Apps may send the values as a form, which keeps them out of the address.
async fn read_form(request: Request) -> Answer<Params> {
    let form = request.method() == Method::POST
        && request
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|kind| {
                kind.as_bytes()
                    .to_ascii_lowercase()
                    .starts_with(b"application/x-www-form-urlencoded")
            });
    if !form {
        return Ok(Params::default());
    }
    let body = Bytes::from_request(request, &())
        .await
        .map_err(|_| Refusal::Invalid("The form is too long."))?;
    let text = std::str::from_utf8(&body).map_err(|_| Refusal::Invalid("The form is not text."))?;
    Ok(Params::read(text))
}

async fn answer(
    pool: &PgPool,
    call: &str,
    peer: &Peer,
    params: &Params,
    headers: &HeaderMap,
) -> Answer<Response> {
    let form = Form::of(params);
    // An app asks this before it knows how to sign in.
    if call == "getOpenSubsonicExtensions" {
        return Ok(form.write(server::extensions()));
    }
    let caller = Caller::find(pool, peer, params).await?;
    let node = match call {
        "stream" => return media::stream(pool, &caller, params, headers).await,
        "download" => return media::download(pool, &caller, params, headers).await,
        "getCoverArt" => return media::cover(pool, &caller, params, headers).await,
        "ping" => Node::new(),
        "getLicense" => server::license(),
        "getUser" => server::user(pool, &caller, params).await?,
        "getScanStatus" | "startScan" => server::scan(pool, &caller).await?,
        "tokenInfo" => server::token_info(&caller),
        "getMusicFolders" => lists::folders(pool, &caller).await?,
        "getArtists" => lists::artists(pool, &caller, params).await?,
        "getIndexes" => lists::indexes(pool, &caller, params).await?,
        "getArtist" => lists::artist(pool, &caller, params).await?,
        "getAlbum" => lists::album(pool, &caller, params).await?,
        "getSong" => lists::song(pool, &caller, params).await?,
        "getLyricsBySongId" => lists::lyrics(pool, &caller, params).await?,
        "getMusicDirectory" => lists::directory(pool, &caller, params).await?,
        "getGenres" => lists::genres(pool, &caller, params).await?,
        "getAlbumList2" => lists::album_list(pool, &caller, params, true).await?,
        "getAlbumList" => lists::album_list(pool, &caller, params, false).await?,
        "getRandomSongs" => lists::random_songs(pool, &caller, params).await?,
        "getSongsByGenre" => lists::songs_by_genre(pool, &caller, params).await?,
        "search3" => lists::search(pool, &caller, params, true).await?,
        "search2" => lists::search(pool, &caller, params, false).await?,
        "getStarred2" => marks::starred(pool, &caller, params, true).await?,
        "getStarred" => marks::starred(pool, &caller, params, false).await?,
        "star" => marks::star(pool, &caller, params, true).await?,
        "unstar" => marks::star(pool, &caller, params, false).await?,
        "scrobble" => marks::scrobble(pool, &caller, params).await?,
        "getPlaylists" => playlists::all(pool, &caller, params).await?,
        "getPlaylist" => playlists::one(pool, &caller, params).await?,
        "createPlaylist" => playlists::create(pool, &caller, params).await?,
        "updatePlaylist" => playlists::update(pool, &caller, params).await?,
        "deletePlaylist" => playlists::delete(pool, &caller, params).await?,
        _ => return Err(Refusal::Unsupported),
    };
    Ok(form.write(node))
}
