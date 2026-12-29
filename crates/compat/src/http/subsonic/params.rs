//! The values of a request, from its address and from a form.

use percent_encoding::percent_decode_str;
use uuid::Uuid;

use super::answer::{Answer, Refusal};

#[derive(Default)]
pub(super) struct Params(Vec<(String, String)>);

impl Params {
    pub(super) fn read(text: &str) -> Self {
        let decode = |text: &str| {
            percent_decode_str(&text.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned()
        };
        Self(
            text.split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| {
                    let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                    (decode(name), decode(value))
                })
                .collect(),
        )
    }

    pub(super) fn add(&mut self, more: Self) {
        self.0.extend(more.0);
    }

    /// The first value with this name that is not empty.
    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.all(name).find(|value| !value.is_empty())
    }

    pub(super) fn all(&self, name: &str) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The only value with this name. Two different ones are refused, because
    /// it would not be clear which one counts.
    pub(super) fn only(&self, name: &str) -> Answer<Option<&str>> {
        let first = self.get(name);
        if self
            .all(name)
            .any(|value| !value.is_empty() && Some(value) != first)
        {
            return Err(Refusal::Invalid("A value is given twice."));
        }
        Ok(first)
    }

    pub(super) fn need(&self, name: &'static str) -> Answer<&str> {
        self.get(name).ok_or(Refusal::Lacking(name))
    }

    /// The ID of something in Heya. Any other text names nothing.
    pub(super) fn id(&self, name: &'static str) -> Answer<Uuid> {
        Uuid::parse_str(self.need(name)?).map_err(|_| Refusal::Missing)
    }

    /// Every ID with this name.
    pub(super) fn ids(&self, name: &str) -> Answer<Vec<Uuid>> {
        self.all(name)
            .filter(|value| !value.is_empty())
            .map(|value| Uuid::parse_str(value).map_err(|_| Refusal::Missing))
            .collect()
    }

    pub(super) fn flag(&self, name: &str, usual: bool) -> bool {
        self.get(name)
            .map_or(usual, |value| value.eq_ignore_ascii_case("true"))
    }

    /// A number within these bounds, or `usual` when there is none.
    pub(super) fn number(&self, name: &str, usual: i64, most: i64) -> Answer<i64> {
        match self.get(name) {
            None => Ok(usual),
            Some(text) => text
                .parse::<i64>()
                .map(|number| number.clamp(0, most))
                .map_err(|_| Refusal::Invalid("A number is not valid.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_from_the_address_and_the_form() {
        let mut params = Params::read("u=a%20b&id=&id=x&size=900&offset=-1&count=many");
        params.add(Params::read("t=1%2B1&u=a+b"));
        assert_eq!(params.only("u").unwrap(), Some("a b"));
        assert_eq!(params.get("id"), Some("x"));
        assert_eq!(params.get("t"), Some("1+1"));
        assert_eq!(params.number("size", 10, 500).unwrap(), 500);
        assert_eq!(params.number("offset", 0, i64::MAX).unwrap(), 0);
        assert_eq!(params.number("other", 10, 500).unwrap(), 10);
        assert!(params.number("count", 10, 500).is_err());
        params.add(Params::read("u=c"));
        assert!(params.only("u").is_err());
    }
}
