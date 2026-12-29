//! Answers in the two forms that apps read. Both come from one tree, so that
//! XML and JSON never say different things.

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};
use uuid::Uuid;

use super::params::Params;
use crate::http::ApiError;

const VERSION: &str = "1.16.1";

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Value {
    Text(String),
    Number(i64),
    Real(f64),
    Is(bool),
}

macro_rules! values {
    ($($kind:ty => $make:expr),* $(,)?) => {
        $(impl From<$kind> for Value {
            fn from(value: $kind) -> Self {
                $make(value)
            }
        })*
    };
}
values! {
    String => Value::Text,
    &str => |text: &str| Value::Text(text.to_owned()),
    Uuid => |id: Uuid| Value::Text(id.to_string()),
    i64 => Value::Number,
    i32 => |number: i32| Value::Number(number.into()),
    f64 => Value::Real,
    bool => Value::Is,
    crate::Timestamp => |at: crate::Timestamp| {
        Value::Text(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    },
}

impl Value {
    fn text(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Text(text) => text.into(),
            Self::Number(number) => number.to_string().into(),
            Self::Real(number) => number.to_string().into(),
            Self::Is(yes) => yes.to_string().into(),
        }
    }
}

enum Part {
    Value(Value),
    /// In XML the text between the tags, in JSON a field with this name.
    Text(String),
    One(Node),
    /// Always a list in JSON, also when it is empty or has one entry.
    Many(Vec<Node>),
    Texts(Vec<String>),
    Numbers(Vec<i64>),
}

/// One element, or one object.
#[derive(Default)]
pub(super) struct Node(Vec<(&'static str, Part)>);

impl Node {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn set(mut self, name: &'static str, value: impl Into<Value>) -> Self {
        self.0.push((name, Part::Value(value.into())));
        self
    }

    /// Nothing at all when there is no value.
    pub(super) fn maybe(self, name: &'static str, value: Option<impl Into<Value>>) -> Self {
        match value {
            Some(value) => self.set(name, value),
            None => self,
        }
    }

    pub(super) fn text(mut self, name: &'static str, text: String) -> Self {
        self.0.push((name, Part::Text(text)));
        self
    }

    pub(super) fn one(mut self, name: &'static str, node: Node) -> Self {
        self.0.push((name, Part::One(node)));
        self
    }

    pub(super) fn many(mut self, name: &'static str, nodes: Vec<Node>) -> Self {
        self.0.push((name, Part::Many(nodes)));
        self
    }

    pub(super) fn texts(mut self, name: &'static str, texts: Vec<String>) -> Self {
        self.0.push((name, Part::Texts(texts)));
        self
    }

    pub(super) fn numbers(mut self, name: &'static str, numbers: Vec<i64>) -> Self {
        self.0.push((name, Part::Numbers(numbers)));
        self
    }

    fn xml(&self, name: &str, out: &mut String) {
        out.push('<');
        out.push_str(name);
        for (key, part) in &self.0 {
            if let Part::Value(value) = part {
                out.push(' ');
                out.push_str(key);
                out.push_str("=\"");
                escape(&value.text(), out);
                out.push('"');
            }
        }
        out.push('>');
        for (key, part) in &self.0 {
            match part {
                Part::Value(_) => {}
                Part::Text(text) => escape(text, out),
                Part::One(node) => node.xml(key, out),
                Part::Many(nodes) => nodes.iter().for_each(|node| node.xml(key, out)),
                Part::Numbers(numbers) => {
                    for number in numbers {
                        Node::new().text("", number.to_string()).xml(key, out);
                    }
                }
                Part::Texts(texts) => {
                    for text in texts {
                        Node::new().text("", text.clone()).xml(key, out);
                    }
                }
            }
        }
        out.push_str("</");
        out.push_str(name);
        out.push('>');
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, part) in &self.0 {
            match part {
                Part::Value(value) => map.serialize_entry(name, value)?,
                Part::Text(text) => map.serialize_entry(name, text)?,
                Part::One(node) => map.serialize_entry(name, node)?,
                Part::Many(nodes) => map.serialize_entry(name, &List(nodes))?,
                Part::Texts(texts) => map.serialize_entry(name, texts)?,
                Part::Numbers(numbers) => map.serialize_entry(name, numbers)?,
            }
        }
        map.end()
    }
}

struct List<'a>(&'a [Node]);

impl Serialize for List<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut list = serializer.serialize_seq(Some(self.0.len()))?;
        for node in self.0 {
            list.serialize_element(node)?;
        }
        list.end()
    }
}

/// Names of songs can hold characters that XML 1.0 has no way to write.
fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\u{0}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
}

/// The form of an answer. XML is the usual one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Form {
    Xml,
    Json,
}

impl Form {
    pub(super) fn of(params: &Params) -> Self {
        match params.get("f") {
            // An answer that runs as a script in any page is not offered, so
            // an app that asks for it gets JSON.
            Some("json" | "jsonp") => Self::Json,
            _ => Self::Xml,
        }
    }

    pub(super) fn write(self, content: Node) -> Response {
        self.envelope("ok", content)
    }

    fn envelope(self, status: &str, content: Node) -> Response {
        let mut all = Node::new()
            .set("status", status)
            .set("version", VERSION)
            .set("type", "heya")
            .set("serverVersion", ::server::VERSION)
            .set("openSubsonic", true);
        all.0.extend(content.0);
        let (kind, body) = match self {
            Self::Json => {
                #[derive(Serialize)]
                struct Outer {
                    #[serde(rename = "subsonic-response")]
                    response: Node,
                }
                let text = serde_json::to_string(&Outer { response: all })
                    .expect("text, numbers and lists");
                ("application/json; charset=utf-8", text)
            }
            Self::Xml => {
                let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
                Node::new()
                    .set("xmlns", "http://subsonic.org/restapi")
                    .joined(all)
                    .xml("subsonic-response", &mut out);
                ("application/xml; charset=utf-8", out)
            }
        };
        let mut response = Response::new(Body::from(body));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
        response
    }
}

impl Node {
    fn joined(mut self, other: Node) -> Self {
        self.0.extend(other.0);
        self
    }
}

/// Why a request gets no result.
#[derive(Debug, PartialEq)]
pub(super) enum Refusal {
    /// The name or the password is not right, or was revoked. The answer never
    /// says which.
    SignedOut,
    /// An API key that opens nothing.
    Key,
    /// Two ways to sign in at once.
    TwoWays,
    /// A value is missing that the call needs.
    Lacking(&'static str),
    Invalid(&'static str),
    /// The account may not do this.
    Forbidden(&'static str),
    /// Unknown, or not open to the account. Both look the same.
    Missing,
    /// Heya does not offer this call.
    Unsupported,
    Unavailable,
}

impl Refusal {
    /// Errors have the status 200, because apps read the code in the answer.
    /// Only a call that Heya lacks, or a server in trouble, says so itself.
    pub(super) fn answer(self, form: Form) -> Response {
        let (code, text) = match self {
            Self::SignedOut => (
                40,
                "Wrong name or password. Use an app password from Heya, not your Heya password.",
            ),
            Self::Key => (
                44,
                "The API key is not valid. Make a new app password in Heya.",
            ),
            Self::TwoWays => (43, "Send either an API key or a name with a password."),
            Self::Lacking(name) => {
                let text = format!("The value {name} is missing.");
                return Self::write(form, 10, text, StatusCode::OK);
            }
            Self::Invalid(text) => (0, text),
            Self::Forbidden(text) => (50, text),
            Self::Missing => (70, "Not found."),
            Self::Unsupported => {
                let text = "Heya does not support this call.".to_owned();
                return Self::write(form, 0, text, StatusCode::NOT_IMPLEMENTED);
            }
            Self::Unavailable => {
                let text = "Heya cannot answer now. Try again later.".to_owned();
                return Self::write(form, 0, text, StatusCode::SERVICE_UNAVAILABLE);
            }
        };
        Self::write(form, code, text.to_owned(), StatusCode::OK)
    }

    fn write(form: Form, code: i64, message: String, status: StatusCode) -> Response {
        let error = Node::new().set("code", code).set("message", message);
        let mut response = form.envelope("failed", Node::new().one("error", error));
        *response.status_mut() = status;
        response
    }
}

impl From<sqlx::Error> for Refusal {
    fn from(error: sqlx::Error) -> Self {
        tracing::error!(target: "heya::http::subsonic::answer", %error, "a Subsonic request failed");
        Self::Unavailable
    }
}

/// A refusal by a function behind Heya's own routes.
impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        let (status, problem) = error.into_problem();
        match (status, problem.code) {
            (_, "stream_limit") => {
                Self::Forbidden("Too many devices play at once with this account.")
            }
            (_, "quality_not_allowed") => {
                Self::Forbidden("The file is above the music quality of this account.")
            }
            (_, "download_not_allowed") => Self::Forbidden("This account cannot download."),
            (_, "name_taken") => Self::Invalid("Another playlist has this name."),
            (_, "invalid_name") => Self::Invalid("Heya does not take this name."),
            (StatusCode::CONFLICT, _) => Self::Invalid("Something else changed it. Try again."),
            (StatusCode::UNAUTHORIZED, _) => Self::SignedOut,
            (StatusCode::FORBIDDEN, _) => Self::Forbidden("This account cannot do that."),
            (StatusCode::NOT_FOUND, _) => Self::Missing,
            (StatusCode::BAD_REQUEST, _) => Self::Invalid("The request is not valid."),
            _ => Self::Unavailable,
        }
    }
}

pub(super) type Answer<T> = Result<T, Refusal>;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Node {
        Node::new().many(
            "genre",
            vec![
                Node::new()
                    .set("songCount", 2)
                    .text("value", "R&B <\"new\">\u{1}".into()),
            ],
        )
    }

    #[test]
    fn xml_and_json_say_the_same() {
        let mut out = String::new();
        Node::new().one("genres", sample()).xml("a", &mut out);
        assert_eq!(
            out,
            "<a><genres><genre songCount=\"2\">R&amp;B &lt;&quot;new&quot;&gt;</genre></genres></a>"
        );
        assert_eq!(
            serde_json::to_value(sample()).unwrap(),
            serde_json::json!({"genre": [{"songCount": 2, "value": "R&B <\"new\">\u{1}"}]})
        );
        let empty = Node::new().many("song", vec![]).texts("moods", vec![]);
        assert_eq!(
            serde_json::to_value(&empty).unwrap(),
            serde_json::json!({"song": [], "moods": []})
        );
        let texts = Node::new().texts("isrc", vec!["a".into(), "b".into()]);
        let mut out = String::new();
        texts.xml("song", &mut out);
        assert_eq!(out, "<song><isrc>a</isrc><isrc>b</isrc></song>");
    }

    #[test]
    fn line_breaks_in_a_name_survive_in_an_attribute() {
        let mut out = String::new();
        Node::new().set("title", "a\nb").xml("song", &mut out);
        assert_eq!(out, "<song title=\"a&#10;b\"></song>");
    }

    #[test]
    fn only_a_call_that_heya_lacks_has_another_status() {
        for refusal in [Refusal::SignedOut, Refusal::Missing, Refusal::Lacking("id")] {
            assert_eq!(refusal.answer(Form::Xml).status(), 200);
        }
        assert_eq!(Refusal::Unsupported.answer(Form::Json).status(), 501);
        assert_eq!(Form::of(&Params::read("f=json")), Form::Json);
        assert_eq!(Form::of(&Params::read("f=xml")), Form::Xml);
        assert_eq!(Form::of(&Params::default()), Form::Xml);
    }
}
