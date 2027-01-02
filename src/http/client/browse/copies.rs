//! A browse result groups verified copies within the requested grants. Files,
//! playback history, manual choices and saved IDs stay with their owning item.
use super::*;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub struct Copies {
    aliases: HashMap<Uuid, Uuid>,
    groups: HashMap<Uuid, Vec<Uuid>>,
    libraries: Vec<Uuid>,
    hidden: Vec<Uuid>,
    /// The age limit of the account that the lists are for.
    age: crate::rights::Age,
    /// The albums that the account played, once a shelf has asked, and the
    /// libraries they were read for. It lives as long as the request.
    pub listened: std::sync::Arc<tokio::sync::OnceCell<(Vec<Uuid>, Vec<media::Heard>)>>,
}

impl Copies {
    pub fn with_age(age: crate::rights::Age) -> Self {
        Self {
            age,
            ..Self::default()
        }
    }

    pub async fn load(pool: &PgPool, libs: &[Uuid], request: &Browse) -> Result<Self, ApiError> {
        if libs.is_empty()
            || matches!(request.view, View::Playlist | View::Saved | View::Lists)
            || matches!(request.group.as_deref(), Some("books" | "audiobooks"))
        {
            let mut copies = Self::default();
            copies.limit(pool, libs, request.age).await?;
            return Ok(copies);
        }
        let kinds = match request.group.as_deref() {
            Some("music") => vec!["artist", "album"],
            Some("albums" | "songs") => vec!["artist", "album", "track"],
            Some("movies") => vec!["movie"],
            Some("music_videos") => vec!["music_video"],
            Some("video") => vec!["movie", "series", "season", "episode", "music_video"],
            Some("tv" | "series" | "anime" | "episodes") => vec!["series", "season", "episode"],
            _ if matches!(request.view, View::Music | View::Smart) => {
                vec!["artist", "album", "track"]
            }
            _ => vec![
                "artist",
                "album",
                "track",
                "movie",
                "series",
                "season",
                "episode",
                "music_video",
            ],
        };
        let mut copies = Self::read(pool, libs, &kinds).await?;
        // Old bookmarks still address the exact requested root.
        if let Some(id) = request.id {
            copies.show(id);
        }
        copies.limit(pool, libs, request.age).await?;
        Ok(copies)
    }

    /// Keep what the age limit closes out of the lists. Films and shows are
    /// hidden by ID, which the lists leave out already; seasons and episodes
    /// have the age of their show.
    async fn limit(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        age: crate::rights::Age,
    ) -> Result<(), ApiError> {
        self.age = age;
        if age.max_age.is_none() {
            return Ok(());
        }
        let closed: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT b.id FROM entities b WHERE b.available AND b.library_id=ANY($1)
             AND b.kind IN ('movie','series') AND NOT (true{})",
            age.condition("b")
        )))
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.show_allowed(pool, age).await?;
        self.hidden.extend(closed);
        Ok(())
    }

    /// Where the limit closes the copy that was picked, show one that it lets
    /// through, so that the title does not drop out of the lists.
    async fn show_allowed(
        &mut self,
        pool: &PgPool,
        age: crate::rights::Age,
    ) -> Result<(), ApiError> {
        if self.groups.is_empty() {
            return Ok(());
        }
        let members: Vec<Uuid> = self.groups.values().flatten().copied().collect();
        let closed: HashSet<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT b.id FROM entities b WHERE b.id=ANY($1) AND NOT (true{})",
            age.condition("b")
        )))
        .bind(members)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        let allowed: Vec<Uuid> = self
            .groups
            .iter()
            .filter(|(shown, _)| closed.contains(shown))
            .filter_map(|(_, ids)| ids.iter().copied().find(|id| !closed.contains(id)))
            .collect();
        for id in allowed {
            self.show(id);
        }
        Ok(())
    }

    /// The age limit as a condition on `item`, for a list that is put
    /// together. It is empty without a limit.
    pub fn age_condition(&self, item: &str) -> String {
        self.age.condition(item)
    }

    pub fn age_limited(&self) -> bool {
        self.age.max_age.is_some()
    }

    pub fn age(&self) -> crate::rights::Age {
        self.age
    }

    /// Show this copy in place of the one that was picked for its group.
    fn show(&mut self, id: Uuid) {
        let Some(shown) = self.aliases.remove(&id) else {
            return;
        };
        let ids = self.groups.remove(&shown).unwrap_or_default();
        for other in ids.iter().filter(|other| **other != id) {
            self.aliases.insert(*other, id);
        }
        for hidden in &mut self.hidden {
            if *hidden == id {
                *hidden = shown;
            }
        }
        self.groups.insert(id, ids);
    }

    async fn read(pool: &PgPool, libs: &[Uuid], kinds: &[&str]) -> Result<Self, ApiError> {
        let mut copies = Self {
            libraries: libs.to_vec(),
            ..Self::default()
        };
        let groups: Vec<(String, Vec<Uuid>)> = sqlx::query_as(
            "SELECT kind,array_agg(entity_id ORDER BY lossless DESC,documented DESC,entity_id)
             FROM entity_copies WHERE available AND library_id=ANY($1) AND kind=ANY($2)
             GROUP BY group_id,kind HAVING count(*)>1",
        )
        .bind(libs)
        .bind(kinds)
        .fetch_all(pool)
        .await?;
        for (_, ids) in groups {
            // Playing a song finds its best copy by itself.
            let selected = ids[0];
            for id in ids.iter().copied().filter(|id| *id != selected) {
                copies.aliases.insert(id, selected);
                copies.hidden.push(id);
            }
            copies.groups.insert(selected, ids);
        }
        Ok(copies)
    }

    pub fn primary(&self, id: Uuid) -> Uuid {
        self.aliases.get(&id).copied().unwrap_or(id)
    }

    pub fn members(&self, id: Uuid) -> Vec<Uuid> {
        self.groups
            .get(&self.primary(id))
            .cloned()
            .unwrap_or_else(|| vec![id])
    }

    pub fn hidden(&self) -> &[Uuid] {
        &self.hidden
    }

    /// Each copy that is not shown, and the title that is shown in its place.
    /// A count in SQL joins these so that it counts shown titles.
    pub fn pairs(&self) -> (Vec<Uuid>, Vec<Uuid>) {
        let shown = self.hidden.iter().map(|id| self.primary(*id)).collect();
        (self.hidden.clone(), shown)
    }

    /// The rule for every list and total: a title counts once, however many
    /// copies the account's libraries hold. Takes a whole list in order, copies
    /// included, and returns one page of it with the length of the list.
    pub fn page(&self, mut ids: Vec<Uuid>, offset: i64, limit: i64) -> (Vec<Uuid>, i64) {
        self.unique(&mut ids);
        let total = ids.len() as i64;
        let page = ids
            .into_iter()
            .skip(offset.max(0) as usize)
            .take(limit.max(0) as usize)
            .collect();
        (page, total)
    }

    pub fn unique(&self, ids: &mut Vec<Uuid>) {
        if self.aliases.is_empty() {
            return;
        }
        let mut seen = HashSet::new();
        ids.retain_mut(|id| {
            *id = self.primary(*id);
            seen.insert(*id)
        });
    }

    pub(super) async fn update(&self, pool: &PgPool, items: &mut Vec<Item>) -> sqlx::Result<()> {
        if self.aliases.is_empty() {
            return Ok(());
        }
        items.retain(|item| !self.aliases.contains_key(&item.id));
        // A title has the children of all its copies, each counted once. An album
        // can also hold one song twice, so this is not only about copied titles.
        let (mut owners, mut members) = (Vec::new(), Vec::new());
        for item in items.iter().filter(|item| {
            matches!(
                item.kind.as_str(),
                "tv" | "anime" | "season" | "artist" | "album"
            )
        }) {
            for member in self.members(item.id) {
                owners.push(item.id);
                members.push(member);
            }
        }
        let counts: HashMap<Uuid, i64> = sqlx::query_as(
            "SELECT p.owner,sum(c.children)::bigint FROM unnest($1::uuid[],$2::uuid[]) p(owner,member)
             CROSS JOIN LATERAL (SELECT count(*) AS children FROM entities e WHERE e.parent_id=p.member
                 AND e.available AND e.library_id=ANY($3) AND e.id NOT IN (SELECT unnest($4::uuid[]))) c GROUP BY p.owner",
        )
        .bind(owners)
        .bind(members)
        .bind(&self.libraries)
        .bind(&self.hidden)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        for item in items {
            item.parent_id = item.parent_id.map(|id| self.primary(id));
            if let Some(count) = counts.get(&item.id) {
                item.children = *count;
            }
        }
        Ok(())
    }

    // Match filters and alternate titles on every copy, then page the winning
    // IDs. Unfiltered library pages can simply skip the losing IDs by index.
    pub fn group_matches(
        &self,
        sql: &mut QueryBuilder<Postgres>,
        search: bool,
        year: bool,
        sequence: bool,
    ) {
        let (copies, shown) = self.pairs();
        sql.push(", aliases AS (SELECT * FROM unnest(")
            .push_bind(copies).push("::uuid[],").push_bind(shown)
            .push("::uuid[]) AS link(id,winner)), ")
            .push(if search { "hits" } else { "matches" })
            .push(" AS (SELECT DISTINCT ON (coalesce(a.winner,r.id)) coalesce(a.winner,r.id) AS id,r.sort_key");
        if search {
            sql.push(",r.rank");
        }
        if year {
            sql.push(",r.year");
        }
        if sequence {
            sql.push(",r.parent_id,r.disc,r.number");
        }
        sql.push(" FROM raw_matches r LEFT JOIN aliases a ON a.id=r.id ORDER BY coalesce(a.winner,r.id),");
        if search {
            sql.push("r.rank,");
        }
        sql.push("a.winner IS NULL DESC,r.id)");
    }
}

/// What browsing each of these libraries on its own leaves out as a copy of
/// another of its titles. A count of one library takes these off. An age limit
/// picks the copy as the lists do, so the title counts if any copy is open.
pub async fn left_out(
    pool: &PgPool,
    libraries: &[Uuid],
    age: crate::rights::Age,
) -> Result<Vec<Uuid>, ApiError> {
    const KINDS: [&str; 8] = [
        "artist",
        "album",
        "track",
        "movie",
        "series",
        "season",
        "episode",
        "music_video",
    ];
    left_out_of(pool, libraries, age, &KINDS).await
}

/// The same for the titles at the top of a library alone, which are all that a
/// count of titles takes away. Songs and episodes are most of the copies.
pub async fn left_out_titles(
    pool: &PgPool,
    libraries: &[Uuid],
    age: crate::rights::Age,
) -> Result<Vec<Uuid>, ApiError> {
    left_out_of(pool, libraries, age, &["artist", "movie", "series"]).await
}

async fn left_out_of(
    pool: &PgPool,
    libraries: &[Uuid],
    age: crate::rights::Age,
    kinds: &[&str],
) -> Result<Vec<Uuid>, ApiError> {
    // Without an age limit one question answers for all of them: the copies of
    // a library are grouped within it.
    if age.max_age.is_none() {
        return Ok(sqlx::query_scalar(
            "SELECT unnest(ids[2:]) FROM (
                SELECT array_agg(entity_id ORDER BY lossless DESC,documented DESC,entity_id) AS ids
                FROM entity_copies WHERE available AND library_id=ANY($1) AND kind=ANY($2)
                GROUP BY library_id,group_id,kind HAVING count(*)>1) copies",
        )
        .bind(libraries)
        .bind(kinds)
        .fetch_all(pool)
        .await?);
    }
    let mut left_out = Vec::new();
    for library in libraries {
        let mut copies = Copies::read(pool, &[*library], kinds).await?;
        copies.limit(pool, &[*library], age).await?;
        left_out.extend(copies.hidden);
    }
    Ok(left_out)
}
