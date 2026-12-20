//! List membership comes from the owner's profile. Only visible catalog roots reach a page.
use super::*;

pub(super) const ROOTS: &[&str] = &["movie", "tv", "anime", "artist", "book", "audiobook"];
const GROUPS: &[(&str, &str, &str)] = &[
    ("movies", "Movies", "movie"),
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
pub(super) struct GroupCount {
    kind: String,
    total: i64,
    cover: Uuid,
    has_year: bool,
    has_rating: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Saved {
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
    more: Value,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ListCard {
    id: Option<String>,
    title: String,
    total: i64,
    cover_item_id: Option<Uuid>,
    more: Value,
}

#[derive(sqlx::FromRow)]
pub(super) struct Named {
    name: String,
    items: SqlJson<Vec<Uuid>>,
}

pub(super) async fn named_list(
    pool: &PgPool, user: Uuid, f: &Browse,
) -> Result<Option<Named>, ApiError> {
    let Some(list) = &f.list else { return Ok(None) };
    if list.is_empty() || list.len() > 128 {
        return Err(invalid());
    }
    let row = sqlx::query_as(
        "SELECT value->>'name' AS name,value->'items' AS items FROM profile_entry
         WHERE account_id=$1 AND section='lists' AND key=$2",
    )
    .bind(user).bind(list).fetch_optional(pool).await?.ok_or_else(hidden)?;
    Ok(Some(row))
}

pub(super) fn members(sql: &mut QueryBuilder<Postgres>, user: Uuid, named: Option<&Named>) {
    if let Some(list) = named {
        sql.push("members AS (SELECT id,min(n) AS position FROM unnest(")
            .push_bind(&list.items.0)
            .push("::uuid[]) WITH ORDINALITY AS m(id,n) GROUP BY id), ");
    } else {
        sql.push("members AS (SELECT DISTINCT item_id AS id FROM profile_entry WHERE account_id=")
            .push_bind(user).push(" AND section='saved'), ");
    }
}

// Carry every facet, order and random seed forward. Omit absent parameters on the wire.
fn destination(f: &Browse, group: &str, sort: &str) -> Value {
    let mut next = f.clone();
    next.view = View::Saved;
    next.group = Some(group.into());
    next.sort = Some(sort.into());
    next.limit = Some(f.limit.unwrap_or(60).clamp(1, 100));
    next.offset = 0;
    let mut query = serde_json::json!(next);
    if let Some(fields) = query.as_object_mut() {
        fields.retain(|key, v| key != "offset" && !v.is_null() && v.as_str() != Some(""));
    }
    query
}

pub(super) fn layout(
    page: &Page, f: &Browse, named: Option<Named>, counts: Vec<GroupCount>, sort: &str, no_grants: bool,
) -> Saved {
    let selected = f.group.as_deref().unwrap_or("all");
    let total = page.total.unwrap_or_default();
    let cover = page.shelves["results"].first().copied();
    let group = |id: &str, label: &str, n, item| SavedGroup {
        id: id.into(), title: label.into(), total: n, cover_item_id: item,
        shelf: None, more: destination(f, id, sort),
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
            filters.push(group(id, label, row.map_or(0, |g| g.total), row.map(|g| g.cover)));
        }
    }
    let title = named.as_ref().map_or_else(|| "My list".into(), |l| l.name.clone());
    let mut sorts: Vec<_> = SORTS.iter()
        .filter(|(id, _)| *id == sort || match *id {
            "manual" => named.is_some(),
            "oldest" | "newest" => summary.is_some_and(|g| g.has_year),
            "rating" => summary.is_some_and(|g| g.has_rating),
            _ => true,
        })
        .map(|(id, label)| SortChoice { id: (*id).into(), label: (*label).into() })
        .collect();
    if !sorts.iter().any(|s| s.id == sort) {
        sorts.push(SortChoice { id: sort.into(), label: sort.replace('_', " ") });
    }
    let empty = if no_grants { Some("no_grants") } else if total > 0 { None }
        else if selected != "all" || all > 0 { Some("no_matches") } else { Some("empty") };
    let mut section = group(selected, &title, total, cover);
    section.shelf = Some("results");
    Saved {
        title, group: selected.into(), sort: sort.into(), sorts, filters,
        sections: vec![section], empty,
    }
}

impl Page {
    pub(super) async fn list_cards(
        &mut self, pool: &PgPool, user: Uuid, libs: &[Uuid], f: &Browse,
    ) -> Result<(), ApiError> {
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        // Keep empty lists. Page owned lists before expanding the bounded arrays of IDs.
        let rows: Vec<(Option<String>, String, i64, Option<Uuid>, i64)> = sqlx::query_as(
            "WITH directory AS (
                SELECT NULL::text AS key,'My list' AS name,NULL::jsonb AS items
                UNION ALL SELECT key,value->>'name',value->'items' FROM profile_entry
                    WHERE account_id=$1 AND section='lists'
            ), cards AS (
                SELECT *,count(*) OVER () AS total FROM directory
                ORDER BY key IS NOT NULL,lower(name),key LIMIT $4 OFFSET $5
            )
            SELECT c.key,c.name,m.n,m.cover,c.total FROM cards c
            CROSS JOIN LATERAL (
                SELECT count(*) n,(array_agg(b.id ORDER BY a.position,b.year DESC NULLS LAST,b.id DESC))[1] AS cover
                FROM (
                    SELECT DISTINCT item_id AS id,NULL::bigint AS position FROM profile_entry
                    WHERE c.key IS NULL AND account_id=$1 AND section='saved'
                    UNION ALL SELECT item::uuid,min(ord) FROM jsonb_array_elements_text(c.items)
                      WITH ORDINALITY AS x(item,ord) GROUP BY item::uuid
                ) a JOIN browse_item b ON b.id=a.id
                WHERE b.library_id=ANY($2) AND b.kind=ANY($3)
            ) m ORDER BY c.key IS NOT NULL,lower(c.name),c.key",
        )
        .bind(user).bind(libs).bind(ROOTS).bind(i64::from(limit)).bind(i64::from(f.offset))
        .fetch_all(pool).await?;
        self.total = rows.first().map(|r| r.4);
        self.next_offset = (i64::from(f.offset + limit) < self.total.unwrap_or_default())
            .then_some(f.offset + limit);
        self.put("covers", rows.iter().filter_map(|r| r.3).collect());
        self.lists = Some(rows.into_iter().map(|(id, title, total, cover_item_id, _)| {
            let more = destination(&Browse {
                list: id.clone(), library_id: f.library_id, ..Browse::default()
            }, "all", if id.is_some() { "manual" } else { "newest" });
            ListCard { id, title, total, cover_item_id, more }
        }).collect());
        Ok(())
    }
}
