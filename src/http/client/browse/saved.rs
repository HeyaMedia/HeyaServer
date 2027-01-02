//! List membership comes from the owner's profile. Only visible catalog roots reach a page.
use super::*;

pub const ROOTS: &[&str] = &["movie", "tv", "anime", "artist", "book", "audiobook"];

/// The group of a saved member. A season or an episode belongs with its series.
pub const KIND: &str = "CASE
    WHEN b.kind IN ('series','season','episode') THEN
        CASE WHEN EXISTS (SELECT FROM entity_specs s WHERE s.kind='series' AND s.anime AND s.id=CASE b.kind
            WHEN 'series' THEN b.id WHEN 'season' THEN b.parent_id
            ELSE (SELECT parent_id FROM entities WHERE id=b.parent_id) END)
        THEN 'anime' ELSE 'tv' END
    ELSE b.kind END";

/// The title whose artwork stands for a member `b`: the series of a season or episode.
macro_rules! cover_id {
    () => {
        "CASE b.kind WHEN 'season' THEN b.parent_id
         WHEN 'episode' THEN (SELECT parent_id FROM entities WHERE id=b.parent_id)
         ELSE b.id END"
    };
}
pub const COVER: &str = cover_id!();
const GROUPS: &[(&str, &str, &str)] = &[
    ("movies", "Movies", "movie"),
    ("music_videos", "Music videos", "music_video"),
    ("series", "TV", "tv"),
    ("anime", "Anime", "anime"),
    ("music", "Music", "artist"),
    ("books", "Books", "book"),
    ("audiobooks", "Audiobooks", "audiobook"),
];
const SORTS: &[(&str, &str)] = &[
    ("manual", "List order"),
    ("newest", "Year, newest"),
    ("oldest", "Year, oldest"),
    ("title", "Title A–Z"),
    ("added", "Recently added"),
    ("rating", "Rating"),
];

#[derive(Deserialize)]
pub struct GroupCount {
    kind: String,
    total: i64,
    cover: Uuid,
    has_year: bool,
    has_rating: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct Saved {
    title: String,
    group: String,
    sort: String,
    sorts: Vec<SortChoice>,
    filters: Vec<SavedGroup>,
    sections: Vec<SavedGroup>,
    empty: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
struct SortChoice {
    id: String,
    label: String,
}

#[derive(Serialize, JsonSchema)]
struct SavedGroup {
    id: String,
    title: String,
    total: i64,
    cover_item_id: Option<Uuid>,
    shelf: Option<&'static str>,
    #[schemars(with = "Browse")]
    more: Value,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ListCard {
    id: Option<String>,
    title: String,
    total: i64,
    cover_item_id: Option<Uuid>,
    #[schemars(with = "Browse")]
    more: Value,
}

#[derive(sqlx::FromRow)]
pub struct Named {
    id: Uuid,
    name: String,
}

pub async fn named_list(pool: &PgPool, user: Uuid, f: &Browse) -> Result<Option<Named>, ApiError> {
    let Some(list) = &f.list else { return Ok(None) };
    let id = crate::http::profile::named_id(list, "list").ok_or_else(invalid)?;
    let row = sqlx::query_as(
        "SELECT id,coalesce(name,'List') AS name FROM lists
         WHERE origin='saved' AND account_id=$1 AND type='list' AND id=$2 AND rules IS NULL",
    )
    .bind(user)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(hidden)?;
    Ok(Some(row))
}

pub fn members(sql: &mut QueryBuilder<Postgres>, user: Uuid, named: Option<&Named>) {
    sql.push(
        "saved_members AS (SELECT m.entity_id AS id,min(m.position) AS position
              FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id WHERE l.account_id=",
    )
    .push_bind(user);
    if let Some(list) = named {
        sql.push(" AND l.type='list' AND l.id=").push_bind(list.id);
    } else {
        sql.push(" AND l.type='saved'");
    }
    sql.push(" GROUP BY m.entity_id), ");
}

// Carry every facet, order and random seed forward. Omit absent parameters on the wire.
fn destination(f: &Browse, group: &str, sort: &str) -> Value {
    let mut next = f.clone();
    next.view = View::Saved;
    next.group = Some(group.into());
    next.sort = Some(sort.into());
    next.limit = Some(f.limit.unwrap_or(60).clamp(1, 100));
    next.offset = 0;
    next.after = None;
    let mut query = serde_json::json!(next);
    if let Some(fields) = query.as_object_mut() {
        fields.retain(|key, v| key != "offset" && !v.is_null() && v.as_str() != Some(""));
    }
    query
}

pub fn layout(
    page: &Page,
    f: &Browse,
    named: Option<Named>,
    counts: Vec<GroupCount>,
    sort: &str,
    no_grants: bool,
) -> Saved {
    let selected = f.group.as_deref().unwrap_or("all");
    let total = page.total.unwrap_or_default();
    let cover = page.shelves["results"].first().copied();
    let group = |id: &str, label: &str, n, item| SavedGroup {
        id: id.into(),
        title: label.into(),
        total: n,
        cover_item_id: item,
        shelf: None,
        more: destination(f, id, sort),
    };
    let summary = counts.iter().find(|g| g.kind == "all");
    let all = summary.map_or(0, |g| g.total);
    let mut filters = vec![group("all", "All", all, summary.map(|g| g.cover))];
    if selected == "tv" {
        filters.push(group("tv", "TV and anime", total, cover));
    }
    for &(id, label, kind) in GROUPS {
        let row = counts.iter().find(|g| g.kind == kind);
        if row.is_some() || selected == id {
            filters.push(group(
                id,
                label,
                row.map_or(0, |g| g.total),
                row.map(|g| g.cover),
            ));
        }
    }
    let title = named
        .as_ref()
        .map_or_else(|| "My list".into(), |l| l.name.clone());
    let mut sorts: Vec<_> = SORTS
        .iter()
        .filter(|(id, _)| {
            *id == sort
                || match *id {
                    "manual" => named.is_some(),
                    "oldest" | "newest" => summary.is_some_and(|g| g.has_year),
                    "rating" => summary.is_some_and(|g| g.has_rating),
                    _ => true,
                }
        })
        .map(|(id, label)| SortChoice {
            id: (*id).into(),
            label: (*label).into(),
        })
        .collect();
    if !sorts.iter().any(|s| s.id == sort) {
        sorts.push(SortChoice {
            id: sort.into(),
            label: sort.replace('_', " "),
        });
    }
    let empty = if no_grants {
        Some("no_grants")
    } else if total > 0 {
        None
    } else if selected != "all" || all > 0 {
        Some("no_matches")
    } else {
        Some("empty")
    };
    let mut section = group(selected, &title, total, cover);
    section.shelf = Some("results");
    Saved {
        title,
        group: selected.into(),
        sort: sort.into(),
        sorts,
        filters,
        sections: vec![section],
        empty,
    }
}

impl Page {
    pub async fn list_cards(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        // Cards carry the ID that the profile uses for the same list.
        // Keep empty lists. Page owned lists before looking up their visible members.
        type Card = (
            Option<String>,
            String,
            i64,
            Option<Uuid>,
            i64,
            Option<SqlJson<SmartRules>>,
        );
        let mut rows: Vec<Card> = sqlx::query_as(
            concat!("WITH directory AS (
                SELECT NULL::uuid AS id,'My list' AS name,NULL::jsonb AS rules
                UNION ALL SELECT id,coalesce(name,'List'),rules FROM lists
                    WHERE origin='saved' AND account_id=$1 AND type='list'
            ), cards AS (
                SELECT *,count(*) OVER () AS total FROM directory
                ORDER BY id IS NOT NULL,lower(name),id LIMIT $3 OFFSET $4
            )
            SELECT 'list-'||c.id,c.name,m.n,m.cover,c.total,c.rules FROM cards c
            CROSS JOIN LATERAL (
                SELECT count(*) n,(array_agg(", cover_id!(), " ORDER BY a.position,", "b.year", " DESC NULLS LAST,b.id DESC))[1] AS cover
                FROM (
                    SELECT i.entity_id,min(CASE WHEN c.id IS NOT NULL THEN i.position END) AS position
                    FROM lists l JOIN list_items i ON l.origin='saved' AND i.origin='saved' AND i.list_id=l.id
                    WHERE l.account_id=$1 AND ((c.id IS NULL AND l.type='saved') OR l.id=c.id)
                    GROUP BY i.entity_id
                ) a JOIN entities b ON b.id=a.entity_id
                WHERE b.available AND b.library_id=ANY($2)
                    AND b.kind IN ('movie','series','season','episode','artist','book','audiobook')", age_open!("b", "$1"), "
            ) m ORDER BY c.id IS NOT NULL,lower(c.name),c.id"),
        )
        .bind(user).bind(libs).bind(i64::from(limit)).bind(i64::from(f.offset))
        .fetch_all(pool).await?;
        // Rules pick the titles of a smart list, so it counts what they find.
        if rows.iter().any(|row| row.5.is_some()) {
            let request = Browse {
                group: Some("video".into()),
                age: f.age,
                ..Browse::default()
            };
            let copies = copies::Copies::load(pool, libs, &request).await?;
            for row in &mut rows {
                if let Some(rules) = &row.5 {
                    let ids = rules.titles(pool, user, libs, &copies, Vec::new()).await?;
                    row.2 = ids.len() as i64;
                    row.3 = ids.first().copied();
                }
            }
        }
        self.total = rows.first().map(|r| r.4);
        self.next_offset = (i64::from(f.offset + limit) < self.total.unwrap_or_default())
            .then_some(f.offset + limit);
        self.put("covers", rows.iter().filter_map(|r| r.3).collect());
        self.lists = Some(
            rows.into_iter()
                .map(|(id, title, total, cover_item_id, _, rules)| {
                    let mut more = destination(
                        &Browse {
                            list: id.clone(),
                            library_id: f.library_id,
                            ..Browse::default()
                        },
                        "all",
                        if id.is_some() { "manual" } else { "newest" },
                    );
                    if rules.is_some()
                        && let Some(fields) = more.as_object_mut()
                    {
                        fields.insert("view".into(), "smart".into());
                        fields.remove("group");
                        fields.remove("sort");
                    }
                    ListCard {
                        id,
                        title,
                        total,
                        cover_item_id,
                        more,
                    }
                })
                .collect(),
        );
        Ok(())
    }
}
