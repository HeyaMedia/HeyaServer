//! Query values. Apps write the names in any case, and give a list either as
//! one value with commas or as the same name several times.

use std::convert::Infallible;

use axum::{extract::FromRequestParts, http::request::Parts};
use percent_encoding::percent_decode_str;
use serde_json::Value;
use uuid::Uuid;

use super::answer::{Answer, Refusal};

#[derive(Clone, Debug, Default)]
pub(super) struct Params(Vec<(String, String)>);

impl<S: Sync> FromRequestParts<S> for Params {
    type Rejection = Infallible;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self::read(parts.uri.query().unwrap_or_default()))
    }
}

pub(super) fn decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

impl Params {
    pub(super) fn read(query: &str) -> Self {
        let decode = |text: &str| decode(&text.replace('+', " "));
        Self(
            query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (decode(name).to_ascii_lowercase(), decode(value))
                })
                .collect(),
        )
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(name, _)| name.as_str())
    }

    /// The plain values of a JSON body, so that a body and an address are read
    /// alike. Some apps send no body at all.
    pub(super) fn body(body: &[u8]) -> Answer<Self> {
        if body.is_empty() {
            return Ok(Self::default());
        }
        let Ok(Value::Object(fields)) = serde_json::from_slice(body) else {
            return Err(Refusal::Invalid("request"));
        };
        Ok(Self(
            fields
                .into_iter()
                .filter_map(|(name, value)| {
                    let value = match value {
                        Value::String(text) => text,
                        Value::Bool(_) | Value::Number(_) => value.to_string(),
                        _ => return None,
                    };
                    Some((name.to_ascii_lowercase(), value))
                })
                .collect(),
        ))
    }

    /// One part of a JSON body with values of its own, or null.
    pub(super) fn nested(body: &[u8], name: &str) -> Value {
        let Ok(Value::Object(fields)) = serde_json::from_slice(body) else {
            return Value::Null;
        };
        let mut fields = fields.into_iter();
        fields
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
            .unwrap_or_default()
    }

    /// These values, and those of `other` for names that are not here.
    pub(super) fn or(mut self, other: Self) -> Self {
        self.0.extend(other.0);
        self
    }

    /// Every value of a name, which is written in lower case here.
    pub(super) fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.as_str())
    }

    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.as_str())
    }

    /// The parts of every value of a name, which commas separate.
    pub(super) fn list<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.all(name)
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|part| !part.is_empty())
    }

    /// The same for names of genres and such, which can contain a comma.
    pub(super) fn piped(&self, name: &str) -> Vec<String> {
        self.all(name)
            .flat_map(|value| value.split('|'))
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn ids(&self, name: &'static str) -> impl Iterator<Item = Answer<Uuid>> {
        self.list(name)
            .map(move |value| Uuid::parse_str(value).map_err(|_| Refusal::Invalid(name)))
    }

    /// Yes or no, or None when it is not said.
    pub(super) fn flag(&self, name: &str) -> Option<bool> {
        self.get(name)
            .map(|value| value.eq_ignore_ascii_case("true"))
    }

    pub(super) fn is(&self, name: &str) -> bool {
        self.all(name)
            .any(|value| value.eq_ignore_ascii_case("true"))
    }

    pub(super) fn id(&self, name: &'static str) -> Answer<Option<Uuid>> {
        self.get(name)
            .map(|value| Uuid::parse_str(value).map_err(|_| Refusal::Invalid(name)))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_have_no_case_and_values_are_decoded() {
        let params =
            Params::read("UserId=00000000000000000000000000000001&searchTerm=a+b%26c&x=&y");
        assert_eq!(params.id("userid").unwrap(), Some(Uuid::from_u128(1)));
        assert_eq!(params.get("searchterm"), Some("a b&c"));
        assert_eq!((params.get("x"), params.get("y")), (None, None));
        assert!(Params::read("userId=xyz").id("userid").is_err());
        let lists = Params::read("fields=Path,%20Genres&fields=Tags&genres=A,b|C&recursive=True");
        assert_eq!(
            lists.list("fields").collect::<Vec<_>>(),
            ["Path", "Genres", "Tags"]
        );
        assert_eq!(lists.piped("genres"), ["A,b", "C"]);
        assert!(lists.is("recursive") && !lists.is("other"));
    }

    #[test]
    fn a_body_goes_before_the_address() {
        let body = br#"{"UserId":"b","Played":false,"Ticks":5,"Queue":[1],"Label":null}"#;
        let said = Params::body(body)
            .unwrap()
            .or(Params::read("userId=a&label=c"));
        assert_eq!(
            (said.get("userid"), said.get("label")),
            (Some("b"), Some("c"))
        );
        assert_eq!((said.flag("played"), said.flag("x")), (Some(false), None));
        assert_eq!((said.get("ticks"), said.get("queue")), (Some("5"), None));
        assert!(Params::body(b"").unwrap().get("x").is_none());
        assert!(Params::body(b"[]").is_err() && Params::body(b"{").is_err());
    }
}
