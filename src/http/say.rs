//! What an English sentence of an answer says, for a client that shows it in
//! another language. The sentence itself stays beside it.

use schemars::JsonSchema;
use serde::Serialize;
use std::{borrow::Cow, collections::BTreeMap};

/// A sentence as a code and what stands inside it. It is null for a sentence
/// without a value, and for one that was saved before its values were.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct Say {
    pub(crate) code: &'static str,
    /// By name, such as `artist` or `genre`.
    pub(crate) values: BTreeMap<&'static str, SayValue>,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum SayValue {
    Number(i64),
    Text(String),
}

impl From<i64> for SayValue {
    fn from(value: i64) -> Self {
        Self::Number(value)
    }
}

impl From<&str> for SayValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl Say {
    /// A sentence without a value.
    pub(crate) fn plain(code: &'static str) -> Self {
        Self {
            code,
            values: BTreeMap::new(),
        }
    }

    /// The same sentence with one more value.
    pub(crate) fn with(mut self, name: &'static str, value: impl Into<SayValue>) -> Self {
        self.values.insert(name, value.into());
        self
    }

    /// A sentence with one value inside.
    pub(crate) fn one(code: &'static str, name: &'static str, value: impl Into<SayValue>) -> Self {
        Self {
            code,
            values: BTreeMap::from([(name, value.into())]),
        }
    }
}

/// A title in English and what it says.
#[derive(Clone, Debug)]
pub(crate) struct Heading {
    pub(crate) title: Cow<'static, str>,
    pub(crate) say: Option<Say>,
}

impl Heading {
    /// A title with one value inside.
    pub(crate) fn one(
        title: String,
        code: &'static str,
        name: &'static str,
        value: impl Into<SayValue>,
    ) -> Self {
        Self {
            title: title.into(),
            say: Some(Say::one(code, name, value)),
        }
    }

    /// A name that somebody gave, which no language changes.
    pub(crate) fn name(name: &str) -> Self {
        Self::one(name.to_owned(), "name", "name", name)
    }
}

/// A title without a value inside: the English text is enough to know it by.
impl From<&'static str> for Heading {
    fn from(title: &'static str) -> Self {
        Self {
            title: title.into(),
            say: None,
        }
    }
}
