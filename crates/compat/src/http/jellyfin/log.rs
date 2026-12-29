//! One log line for each request of an app: what it asked for and what it got.
//!
//! A line names the route, the parameters and the app. It never holds a value
//! from the address or the body: these can be tokens, titles or names of people.

use axum::{
    extract::{MatchedPath, Request},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::Next,
    response::Response,
};

use super::{params::Params, session};

/// The field that made a request invalid, for the log.
#[derive(Clone, Copy)]
pub(super) struct Field(pub(super) &'static str);

/// Families whose second part can be a name, such as `/persons/{name}`.
const BY_NAME: [&str; 9] = [
    "artists",
    "displaypreferences",
    "genres",
    "musicgenres",
    "packages",
    "persons",
    "studios",
    "users",
    "years",
];

fn word(text: &str) -> bool {
    (1..=24).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphabetic())
}

/// An address that no route has, with `{value}` for all that is not a plain word.
fn shape(path: &str) -> String {
    let mut before = "";
    let mut shape = String::new();
    for part in path.split('/').skip(1).take(8) {
        let named = BY_NAME.iter().any(|name| before.eq_ignore_ascii_case(name));
        shape.push('/');
        shape.push_str(if word(part) && !named {
            part
        } else {
            "{value}"
        });
        before = part;
    }
    shape
}

/// The names of the parameters without their values.
fn names(query: &str) -> String {
    let params = Params::read(query);
    let names: Vec<&str> = params
        .names()
        .filter(|name| word(&name.replace('_', "")))
        .take(40)
        .collect();
    names.join(",")
}

/// The program and its version, such as `Infuse/8.1`.
fn agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.split_whitespace().next())
        .unwrap_or("-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "/.-_".contains(*c))
        .take(40)
        .collect()
}

/// What a line says of a request, read before the request is answered.
pub(super) struct Asked {
    method: Method,
    route: String,
    parameters: String,
    agent: String,
    with_token: bool,
}

impl Asked {
    fn read(route: String, method: &Method, uri: &Uri, headers: &HeaderMap) -> Self {
        let query = uri.query();
        Self {
            method: method.clone(),
            route,
            parameters: names(query.unwrap_or_default()),
            agent: agent(headers),
            with_token: session::has_token(query, headers),
        }
    }

    /// A request outside of Jellyfin's addresses that an app of it sent all the
    /// same, such as one with another first part.
    pub(super) fn elsewhere(request: &Request) -> Option<Self> {
        let headers = request.headers();
        let app = session::names_app(headers)
            || agent(headers).to_ascii_lowercase().starts_with("infuse");
        let route = || shape(request.uri().path());
        (app && request.uri().path() != "/")
            .then(|| Self::read(route(), request.method(), request.uri(), headers))
    }

    pub(super) fn answered(self, status: StatusCode, field: &str) {
        let Self {
            method,
            route,
            parameters,
            agent,
            with_token,
        } = self;
        tracing::info!(target: "heya::http::jellyfin::log", %method, route, status = status.as_u16(), field, parameters, with_token,
            agent, "request of a Jellyfin app");
    }
}

/// Around the routes, so that the pattern of the route is known here.
pub(super) async fn write(request: Request, next: Next) -> Response {
    let route = request.extensions().get::<MatchedPath>().map_or_else(
        || shape(request.uri().path()),
        |path| path.as_str().to_owned(),
    );
    let asked = Asked::read(route, request.method(), request.uri(), request.headers());
    let response = next.run(request).await;
    let field = response.extensions().get::<Field>().map_or("-", |f| f.0);
    asked.answered(response.status(), field);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_words_and_no_values() {
        for (path, expected) in [
            (
                "/Items/0123456789abcdef0123456789abcdef/Foo",
                "/Items/{value}/Foo",
            ),
            ("/Persons/Someone/Items", "/Persons/{value}/Items"),
            ("/users/someone", "/users/{value}"),
            ("/videos/1/stream.mkv", "/videos/{value}/{value}"),
            ("/emby/System/Info/Public", "/emby/System/Info/Public"),
            ("/genres/Science%20Fiction", "/genres/{value}"),
        ] {
            assert_eq!(shape(path), expected);
        }
        assert_eq!(
            names("SearchTerm=secret&api_key=0f&a%20b=1&Limit=5&0f3a"),
            "searchterm,api_key,limit"
        );
    }

    #[test]
    fn a_program_is_named_without_the_rest_of_its_text() {
        assert_eq!(agent(&HeaderMap::new()), "-");
        let request = |agent: &str| {
            Request::get("/emby/System/Ping?x=1")
                .header(header::USER_AGENT, agent)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let asked = Asked::elsewhere(&request("Infuse-Direct/8.1 (Somebody's TV)")).unwrap();
        assert_eq!(asked.agent, "Infuse-Direct/8.1");
        assert_eq!(asked.route, "/emby/System/Ping");
        assert!(!asked.with_token);
        assert!(Asked::elsewhere(&Request::default()).is_none());
        assert!(Asked::elsewhere(&request("Mozilla/5.0 (Macintosh)")).is_none());
    }
}
