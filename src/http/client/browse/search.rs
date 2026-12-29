//! The search response and the related-title lookup used by item details.
use super::*;

#[derive(Clone, Copy, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SearchLayout {
    Posters,
    Artists,
    Albums,
    Audiobooks,
    Episodes,
    Tracks,
    People,
    Collections,
}

#[derive(Clone, Copy, Serialize, JsonSchema)]
pub struct SearchFilter {
    pub id: &'static str,
    pub title: &'static str,
}

#[derive(Serialize, JsonSchema)]
pub struct Search {
    pub group: String,
    pub total: i64,
    /// A section stopped counting: there are at least `total` results.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub total_capped: bool,
    pub sections: Vec<SearchSection>,
    pub filters: Vec<SearchFilter>,
    /// Nothing holds the words as typed: every result is a close spelling.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_only: bool,
    /// The one result to show first: the best name that fits the question. Only
    /// a search over all groups has one, and only when a name fits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top: Option<TopHit>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<CollectionHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlists: Option<PlaylistResults>,
}

#[derive(Serialize, JsonSchema)]
pub struct PlaylistResults {
    pub total: i64,
    pub items: Vec<PlaylistHit>,
    pub more: Option<SearchDestination>,
    /// As the score of a section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i32>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct PlaylistHit {
    pub id: Uuid,
    pub name: String,
    /// The songs in the playlist. A smart playlist has none until it is read.
    pub count: i64,
    /// Rules pick the songs: read them with view=smart.
    pub smart: bool,
    pub cover_item_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct CollectionHit {
    pub id: String,
    pub name: String,
    pub count: i64,
    pub cover_item_id: Uuid,
    pub more: CollectionDestination,
}

#[derive(Deserialize)]
pub struct CollectionRow {
    pub id: String,
    pub family: String,
    pub name: String,
    pub count: i64,
    pub cover: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct CollectionDestination {
    #[schemars(extend("const" = "library"))]
    pub view: &'static str,
    pub group: String,
    pub collection: String,
    pub sort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct SearchSection {
    #[serde(flatten)]
    pub filter: SearchFilter,
    pub layout: SearchLayout,
    pub shelf: Option<&'static str>,
    pub total: i64,
    /// The section has more than `total` hits, which were not all counted.
    /// Show `total` as "500+". Later pages count them all.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub total_capped: bool,
    pub more: Option<SearchDestination>,
    /// How well the best name of the group fits the question; more is better.
    /// A group without it has hits through other text only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i32>,
}

#[derive(Serialize, JsonSchema)]
pub struct SearchDestination {
    #[schemars(extend("const" = "search"))]
    pub view: &'static str,
    pub group: &'static str,
    pub q: String,
    pub sort: String,
    pub limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, Clone)]
pub struct TopHit {
    /// The group of the result, as in the sections.
    pub group: &'static str,
    /// The item, the person, the collection or the playlist. An item is also in
    /// the shelf `top`.
    pub id: String,
    pub score: i32,
}

/// Only used when there are no catalog recommendations. Never send the
/// seed to the text encoder or require a model download on a detail read.
pub async fn similar(
    pool: &PgPool,
    libs: &[Uuid],
    request: &Browse,
    id: Uuid,
    kind: &str,
) -> Vec<Uuid> {
    let mut sql = QueryBuilder::new(
        "SELECT b.id FROM video_embeddings seed JOIN video_embeddings v ON v.model=seed.model
         JOIN entities b ON b.id=v.entity_id",
    );
    scope(
        &mut sql,
        libs,
        if kind == "movie" {
            &["movie"]
        } else {
            &["tv", "anime"]
        },
        &request.copies,
    );
    sql.push(" AND seed.entity_id=")
        .push_bind(id)
        .push(" AND seed.model=")
        .push_bind(crate::sonic::video_search::VERSION)
        .push(" AND b.id<>ALL(")
        .push_bind(request.copies.members(id))
        .push("::uuid[])")
        .push(" AND b.id<>ALL(")
        .push_bind(request.copies.hidden().to_vec())
        .push("::uuid[])")
        .push(" ORDER BY v.embedding::public.vector(384) OPERATOR(public.<=>) seed.embedding::public.vector(384), b.id LIMIT 16");
    tokio::time::timeout(
        std::time::Duration::from_millis(300),
        sql.build_query_scalar().fetch_all(pool),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
}
