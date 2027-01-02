//! One log line for each request: what was asked, by what kind of app, and what
//! it got. A line can name an item by its ID. It never holds an account, an
//! address, a title, a search or a key.
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use std::time::Duration;

/// An answer that takes this long is worth a look.
const SLOW: Duration = Duration::from_secs(1);

/// The app and its version, such as `Infuse/8.1`. Browsers all count as one.
pub(super) fn app(headers: &HeaderMap) -> String {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if agent.starts_with("Mozilla/") {
        return "browser".into();
    }
    let name: String = agent
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "/.-_".contains(*c))
        .take(40)
        .collect();
    if name.is_empty() {
        "unnamed".into()
    } else {
        name
    }
}

/// The ID of an item says which page is meant. Elsewhere a path can hold a
/// secret, so only its route is named.
fn place<'a>(route: &'a str, uri: &'a Uri) -> &'a str {
    if route.starts_with("/v1/items/{id}") {
        uri.path()
    } else {
        route
    }
}

pub(super) struct Line<'a> {
    pub id: &'a str,
    pub method: &'a Method,
    pub route: &'a str,
    pub uri: &'a Uri,
    pub app: &'a str,
    pub status: StatusCode,
    pub took: Duration,
}

impl Line<'_> {
    /// Apps read all the time. A read that went well and fast is of use only to
    /// somebody who looks for a fault; a change says what people do.
    pub(super) fn write(&self) {
        let (status, ms) = (self.status.as_u16(), self.took.as_millis() as u64);
        let (method, place) = (self.method, place(self.route, self.uri));
        // The ID finds the answer that a person reports. It is of use for a fault.
        let id = (status >= 400).then_some(self.id);
        macro_rules! line {
            ($level:ident) => {
                tracing::$level!(target: "heya::http", app = self.app, id,
                    "{method} {place} {status} {ms} ms")
            };
        }
        if status >= 500 {
            line!(warn);
        } else if status >= 400 || self.took >= SLOW || !self.method.is_safe() {
            line!(info);
        } else {
            line!(debug);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_named_and_a_browser_is_a_browser() {
        let by = |agent: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, agent.parse().unwrap());
            app(&headers)
        };
        assert_eq!(app(&HeaderMap::new()), "unnamed");
        assert_eq!(by("Infuse/8.1 (iOS)"), "Infuse/8.1");
        assert_eq!(by("Mozilla/5.0 (Macintosh) Safari/605.1.15"), "browser");
    }

    #[test]
    fn only_items_show_their_address() {
        let uri: Uri = "/v1/items/7/tracks?q=words".parse().unwrap();
        assert_eq!(place("/v1/items/{id}/tracks", &uri), "/v1/items/7/tracks");
        let uri: Uri = "/v1/guest/secret".parse().unwrap();
        assert_eq!(place("/v1/guest/{secret}", &uri), "/v1/guest/{secret}");
    }
}
