//! Query values. Apps write the names in any case, and give a list either as
//! one value with commas or as the same name several times.

use std::convert::Infallible;

use axum::{extract::FromRequestParts, http::request::Parts};
use percent_encoding::percent_decode_str;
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

    /// Every value of a name, which is written in lower case here.
    pub(super) fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.as_str())
    }

    pub(super) fn get<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        self.all(name).next()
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
}
