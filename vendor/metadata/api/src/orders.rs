use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// All collections with viewing orders, in one answer.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViewingOrders {
    pub collections: Vec<OrderedCollection>,
}

/// A franchise across movies and series, such as Star Wars.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OrderedCollection {
    /// The collection's catalog record. The change feed names it.
    pub id: Uuid,
    pub name: String,
    /// The first order is the default.
    pub orders: Vec<ViewingOrder>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViewingOrder {
    /// Unique in the collection, such as `Release order`.
    pub name: String,
    pub description: Option<String>,
    /// In watching order. An order may leave out titles of the collection.
    pub items: Vec<OrderedTitle>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OrderedTitle {
    /// The catalog record of the movie, show or season.
    pub id: Uuid,
    pub kind: OrderedKind,
    /// A season is named with its show, such as `Arrow: Season 3`.
    pub title: String,
    pub year: Option<i32>,
    /// Only some episodes of a season. No last episode means the rest of it.
    pub first_episode: Option<i32>,
    pub last_episode: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrderedKind {
    Movie,
    Show,
    Season,
}
