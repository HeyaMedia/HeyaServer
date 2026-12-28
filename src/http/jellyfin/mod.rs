//! The part of Jellyfin's API that its apps need, so that they can use Heya.
//!
//! It is off by default and separate from Heya's own API. Rights come from
//! `crate::rights` alone. A route that Heya does not have answers 501.

mod address;
mod answer;
mod around;
mod conversion;
mod images;
mod item;
mod lists;
mod log;
mod marks;
mod media;
mod music;
mod near;
mod params;
mod playback;
mod playlists;
mod profile;
pub(super) mod quick;
mod remote;
mod reports;
mod server;
mod session;
mod settings;
mod socket;
mod speed;
mod stream;
mod subtitles;
mod trickplay;

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
};
use sqlx::PgPool;

use super::{ApiError, Web, apps::Switch};
use answer::Refusal;

pub(super) const SWITCH: Switch = Switch {
    setting: "jellyfin_api",
    app: "jellyfin",
};

/// The ID that the apps know this server by.
pub(super) fn server_id() -> Option<String> {
    server::id().ok()
}

/// First parts of the addresses that Jellyfin's apps ask for.
const FAMILIES: [&str; 51] = [
    "albums",
    "artists",
    "audio",
    "auth",
    "backup",
    "branding",
    "channels",
    "clientlog",
    "collections",
    "devices",
    "displaypreferences",
    "environment",
    "fallbackfont",
    "genres",
    "getutctime",
    "items",
    "libraries",
    "library",
    "livestreams",
    "livetv",
    "localization",
    "mediasegments",
    "movies",
    "musicgenres",
    "packages",
    "persons",
    "playback",
    "playlists",
    "plugins",
    "providers",
    "quickconnect",
    "repositories",
    "scheduledtasks",
    "search",
    "sessions",
    "shows",
    "socket",
    "songs",
    "startup",
    "studios",
    "syncplay",
    "system",
    "trailers",
    "userfavoriteitems",
    "userimage",
    "useritems",
    "userplayeditems",
    "users",
    "userviews",
    "videos",
    "years",
];

fn routes() -> Router<PgPool> {
    // The gate writes the path in lower case, because apps differ in it.
    Router::new()
        .route("/system/info/public", get(server::public_info))
        .route("/system/info", get(server::info))
        .route("/system/endpoint", get(server::endpoint))
        .route("/system/configuration", get(server::not_shown))
        .route("/system/ping", get(server::ping).post(server::ping))
        .route("/branding/configuration", get(server::branding))
        .route("/quickconnect/enabled", get(quick::enabled))
        .route("/quickconnect/initiate", post(quick::start))
        .route("/quickconnect/connect", get(quick::state))
        .route("/users/authenticatewithquickconnect", post(quick::sign_in))
        .route("/plugins", get(server::none))
        .route("/packages", get(server::none))
        .route("/users/public", get(server::no_accounts))
        .route("/users/authenticatebyname", post(session::sign_in))
        .route("/users/me", get(session::me))
        .route("/users/{id}", get(session::by_id))
        .route("/sessions/logout", post(session::sign_out))
        .route("/sessions/capabilities", post(remote::capabilities))
        .route("/sessions/capabilities/full", post(remote::capabilities))
        .route("/userviews", get(lists::views))
        .route("/users/{user}/views", get(lists::views))
        .route("/userviews/groupingoptions", get(lists::grouping))
        .route("/users/{user}/groupingoptions", get(lists::grouping))
        .route("/library/virtualfolders", get(lists::folders))
        .route("/items", get(lists::items))
        .route("/users/{user}/items", get(lists::items))
        .route("/items/latest", get(lists::latest))
        .route("/items/suggestions", get(around::suggestions))
        .route("/items/filters", get(around::filters))
        .route("/items/filters2", get(around::filters2))
        .route("/items/{item}/similar", get(around::similar))
        .route("/items/{item}/ancestors", get(around::ancestors))
        .route("/items/{item}/collections", get(around::no_list))
        .route("/items/{item}/themesongs", get(around::theme))
        .route("/items/{item}/themevideos", get(around::theme))
        .route("/items/{item}/thememedia", get(around::themes))
        .route("/movies/{item}/similar", get(around::similar))
        .route("/shows/{item}/similar", get(around::similar))
        .route("/shows/upcoming", get(around::upcoming))
        .route("/movies/recommendations", get(around::no_recommendations))
        .route("/genres", get(around::genres))
        .route("/years", get(around::all_years))
        .route("/studios", get(around::studios))
        .route("/localization/cultures", get(around::languages))
        .route("/getutctime", get(around::clock))
        .route("/branding/splashscreen", get(around::no_picture))
        .route("/userimage", get(around::no_picture))
        .route("/users/{user}/images/{kind}", get(around::no_picture))
        .route(
            "/users/{user}/images/{kind}/{index}",
            get(around::no_picture),
        )
        .route("/livetv/channels", get(around::no_channels))
        .route(
            "/livetv/programs",
            get(around::no_channels).post(around::no_channels),
        )
        .route("/livetv/programs/recommended", get(around::no_channels))
        .route("/livetv/recordings", get(around::no_channels))
        .route("/livestreams/close", post(session::nothing))
        .route("/sessions", get(remote::sessions))
        .route("/sessions/{session}/playing", post(remote::play))
        .route("/sessions/{session}/playing/{order}", post(remote::order))
        .route("/sessions/{session}/command", post(remote::command))
        .route("/sessions/{session}/command/{name}", post(remote::command))
        .route("/socket", get(socket::open))
        .route("/users/{user}/items/latest", get(lists::latest))
        .route("/useritems/resume", get(lists::resume))
        .route("/users/{user}/items/resume", get(lists::resume))
        .route("/items/{item}", get(lists::one).delete(playlists::delete))
        .route("/users/{user}/items/{item}", get(lists::one))
        .route("/items/{item}/localtrailers", get(lists::no_extras))
        .route("/items/{item}/specialfeatures", get(lists::no_extras))
        .route("/items/{item}/intros", get(lists::no_intros))
        .route("/users/{user}/items/{item}/intros", get(lists::no_intros))
        .route(
            "/items/{item}/playbackinfo",
            get(playback::info).post(playback::info),
        )
        .route("/playback/bitratetest", get(speed::read))
        .route("/items/{item}/download", get(stream::download))
        .route("/items/{item}/file", get(music::file))
        .route("/audio/{item}/lyrics", get(music::lyrics))
        .route("/audio/{item}/{name}", get(music::stream))
        .route("/artists", get(music::artists))
        .route("/artists/albumartists", get(music::album_artists))
        .route("/artists/{item}/similar", get(around::similar))
        .route("/albums/{item}/similar", get(around::similar))
        .route("/items/{item}/instantmix", get(music::mix))
        .route("/songs/{item}/instantmix", get(music::mix))
        .route("/albums/{item}/instantmix", get(music::mix))
        .route("/artists/{item}/instantmix", get(music::mix))
        .route("/musicgenres", get(around::all_music_genres))
        .route("/playlists", post(playlists::create))
        .route(
            "/playlists/{item}",
            get(playlists::one).post(playlists::change),
        )
        .route(
            "/playlists/{item}/items",
            get(playlists::songs)
                .post(playlists::add)
                .delete(playlists::remove),
        )
        .route(
            "/playlists/{item}/items/{entry}/move/{place}",
            post(playlists::shift),
        )
        .route("/playlists/{item}/users", get(playlists::users))
        .route("/playlists/{item}/users/{user}", get(playlists::user))
        .route("/videos/{item}/additionalparts", get(lists::further_parts))
        .route("/videos/activeencodings", delete(conversion::stopped))
        .route(
            "/videos/{item}/trickplay/{width}/{sheet}",
            get(trickplay::sheet),
        )
        .route("/videos/{item}/{name}", get(stream::stream))
        .route(
            "/videos/{item}/{source}/subtitles/{index}/{name}",
            get(subtitles::read),
        )
        .route(
            "/videos/{item}/{source}/subtitles/{index}/{start}/{name}",
            get(subtitles::read),
        )
        .route("/items/{item}/images/{kind}", get(images::read))
        .route("/items/{item}/images/{kind}/{index}", get(images::read))
        .route("/shows/nextup", get(lists::next_up))
        .route("/shows/{item}/seasons", get(lists::seasons))
        .route("/shows/{item}/episodes", get(lists::episodes))
        .route("/persons", get(lists::persons))
        .route("/mediasegments/{item}", get(lists::segments))
        .route(
            "/displaypreferences/{name}",
            get(settings::read).post(settings::keep),
        )
        .route(
            "/userplayeditems/{item}",
            post(marks::watched).delete(marks::not_watched),
        )
        .route(
            "/users/{user}/playeditems/{item}",
            post(marks::watched).delete(marks::not_watched),
        )
        .route(
            "/userfavoriteitems/{item}",
            post(marks::saved).delete(marks::not_saved),
        )
        .route(
            "/users/{user}/favoriteitems/{item}",
            post(marks::saved).delete(marks::not_saved),
        )
        .route(
            "/useritems/{item}/userdata",
            get(marks::read).post(marks::change),
        )
        .route(
            "/users/{user}/items/{item}/userdata",
            get(marks::read).post(marks::change),
        )
        .route("/clientlog/document", post(reports::keep))
        .route("/sessions/playing", post(marks::started))
        .route("/sessions/playing/progress", post(marks::moved))
        .route("/sessions/playing/stopped", post(marks::stopped))
        .route("/sessions/playing/ping", post(marks::still_there))
        .route(
            "/users/{user}/playingitems/{item}",
            post(marks::started).delete(marks::stopped),
        )
        .route(
            "/users/{user}/playingitems/{item}/progress",
            post(marks::moved),
        )
        .method_not_allowed_fallback(unsupported)
        .fallback(unsupported)
        .layer(middleware::from_fn(log::write))
}

/// What the server stores of the token in a request, before it is checked.
pub(super) fn asker(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> Option<Vec<u8>> {
    session::token(method, &path.to_ascii_lowercase(), query, headers)
        .map(|token| crate::account::App::Jellyfin.digest(&token))
}

/// Asked only of someone who is signed in, so that a stranger learns nothing.
async fn unsupported(_: session::Caller) -> Refusal {
    Refusal::Unsupported
}

#[derive(Clone)]
struct Gate {
    pool: PgPool,
    web: Option<Web>,
}

/// Every address that Heya's own API does not have: the apps' requests while
/// the setting is on, and the browser client for all others.
pub(super) fn or_web(pool: PgPool, web: Option<Web>) -> Router {
    Router::new()
        .fallback_service(routes().with_state(pool.clone()))
        .layer(middleware::from_fn_with_state(Gate { pool, web }, gate))
}

async fn gate(State(gate): State<Gate>, mut request: Request, next: Next) -> Response {
    let ours = match claimed(&request) {
        Some(uri) => match SWITCH.enabled(&gate.pool).await {
            Ok(true) => Some(uri),
            Ok(false) => None,
            Err(error) => return ApiError::unavailable(error).into_response(),
        },
        None => None,
    };
    let Some(uri) = ours else {
        // An app takes the page of the browser client for a broken answer, such
        // as when Infuse looks for its plug-in.
        if let Some(asked) = log::Asked::elsewhere(&request) {
            asked.answered(StatusCode::NOT_FOUND, "not_for_apps");
            return ApiError::new(StatusCode::NOT_FOUND, "route_not_found").into_response();
        }
        return match gate.web {
            Some(web) => web.serve(request).await,
            None if request.uri().path() == "/" => Redirect::temporary("/docs").into_response(),
            None => ApiError::new(StatusCode::NOT_FOUND, "route_not_found").into_response(),
        };
    };
    *request.uri_mut() = uri;
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("private, no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// The address in lower case when it can be one of an app. A browser that opens
/// a page asks for HTML, and gets Heya's own client.
fn claimed(request: &Request) -> Option<Uri> {
    let path = request.uri().path().to_ascii_lowercase();
    let family = path.split('/').nth(1)?;
    let page = request.method() == Method::GET
        && request
            .headers()
            .get(header::ACCEPT)
            .is_some_and(|accept| accept.as_bytes().starts_with(b"text/html"));
    if page || !FAMILIES.contains(&family) {
        return None;
    }
    let path = path.trim_end_matches('/');
    match request.uri().query() {
        Some(query) => format!("{path}?{query}").parse().ok(),
        None => path.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    fn ask(path: &str, accept: &str) -> Option<String> {
        let request = Request::get(path).header("accept", accept);
        claimed(&request.body(Body::empty()).unwrap()).map(|uri| uri.to_string())
    }

    #[test]
    fn only_addresses_of_the_apps_are_claimed() {
        assert_eq!(
            ask("/Users/Me/?UserId=A%20b", "*/*").as_deref(),
            Some("/users/me?UserId=A%20b")
        );
        assert_eq!(ask("/movies", "text/html,*/*"), None);
        assert_eq!(ask("/", "*/*"), None);
        assert_eq!(ask("/index.html", "*/*"), None);
        assert_eq!(ask("/v1/items", "*/*"), None);
        assert!(FAMILIES.is_sorted());
    }
}
