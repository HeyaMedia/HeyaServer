use super::*;

/// Resolve the same album and recording IDs for playback as for browsing.
pub(in crate::http) async fn album_copies(
    pool: &PgPool,
    user: Uuid,
    album: Uuid,
) -> Result<(Vec<Uuid>, Vec<Uuid>), ApiError> {
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL AND l.kind='music'",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    let request = Browse {
        view: View::Detail,
        id: Some(album),
        ..Browse::default()
    };
    let copies = copies::Copies::load(pool, &libraries, &request).await?;
    Ok((copies.members(album), copies.hidden().to_vec()))
}

/// Only the song views that issue a next offset can become queue cursors.
/// Do not persist a general browse request, a library grant, or resolved IDs.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::http) struct SongPage {
    pub(super) view: String,
    pub(super) group: String,
    pub(super) library_id: Option<Uuid>,
    pub(super) id: Option<Uuid>,
    pub(super) list: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) mood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) bpm_from: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) bpm_to: Option<i32>,
    pub(super) sort: Option<String>,
    pub(super) order: Option<String>,
    pub(super) limit: u32,
    pub(super) offset: u32,
}

/// A saved shuffle keeps its seed in the sort, as `shuffle:42`, so its next
/// pages continue the same random order.
pub(super) fn shuffle_seed(sort: &str) -> Option<i64> {
    sort.strip_prefix("shuffle:")?
        .parse()
        .ok()
        .filter(|seed| (0..1 << 53).contains(seed))
}

impl SongPage {
    pub(in crate::http) fn bounded(&self, remaining: u32) -> Self {
        Self {
            limit: self.limit.min(remaining),
            ..self.clone()
        }
    }

    pub(in crate::http) fn valid(&self) -> bool {
        self.group == "songs"
            && (1..=100).contains(&self.limit)
            && (1..=10_000_000).contains(&self.offset)
            && self.sort.as_ref().is_none_or(|s| {
                s.len() <= 40
                    && (s != "shuffle")
                    && (!s.starts_with("shuffle:") || shuffle_seed(s).is_some())
            })
            && self
                .order
                .as_deref()
                .is_none_or(|s| matches!(s, "asc" | "desc"))
            && match self.view.as_str() {
                "playlist" => {
                    self.list
                        .as_ref()
                        .is_some_and(|s| !s.is_empty() && s.len() <= 160)
                        && self.id.is_none()
                        && self.genre.is_none()
                        && self.mood.is_none()
                        && self.bpm_from.is_none()
                        && self.bpm_to.is_none()
                }
                "library" => {
                    self.list.is_none()
                        && self
                            .genre
                            .as_ref()
                            .is_none_or(|s| !s.is_empty() && s.len() <= 256)
                        && sound_values(self.mood.as_deref(), self.bpm_from, self.bpm_to)
                }
                _ => false,
            }
    }
}

#[cfg(test)]
mod song_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn song_queue_round_trips_genre_and_sort() {
        let parse = |value| serde_json::from_value::<SongPage>(value).unwrap();
        let query = json!({
            "view": "library", "group": "songs", "genre": "Pop Rock", "sort": "album",
            "order": "desc", "limit": 60, "offset": 60,
        });
        let cursor = parse(query.clone());
        assert!(cursor.valid());
        let input: Browse =
            serde_json::from_value(serde_json::to_value(cursor.bounded(20)).unwrap()).unwrap();
        assert_eq!(input.genre.as_deref(), Some("Pop Rock"));
        assert_eq!(input.sort.as_deref(), Some("album"));
        assert_eq!(input.order.map(Direction::sql), Some(" DESC"));
        assert_eq!((input.limit, input.offset), (Some(20), 60));

        let mut playlist = query;
        playlist["view"] = json!("playlist");
        playlist["list"] = json!("loved");
        assert!(!parse(playlist.clone()).valid());
        playlist.as_object_mut().unwrap().remove("genre");
        assert!(parse(playlist.clone()).valid());
        for (sort, valid) in [
            ("shuffle:42", true),
            ("shuffle", false),
            ("shuffle:", false),
            ("shuffle:-1", false),
            ("shuffle:x", false),
        ] {
            playlist["sort"] = json!(sort);
            assert_eq!(parse(playlist.clone()).valid(), valid, "{sort}");
        }
    }

    #[test]
    fn song_sort_accepts_the_six_column_keys() {
        for (sort, order) in [
            ("title", " ASC"),
            ("artist", " ASC"),
            ("album", " ASC"),
            ("year", " DESC"),
            ("duration", " DESC"),
            ("added", " DESC"),
        ] {
            assert!(song_sort(sort).is_some(), "{sort}");
            assert_eq!(song_order(sort).sql(), order, "{sort}");
        }
        assert!(song_sort("shuffle").is_none());
        assert!(song_sort("sequence").is_none());
    }
}

pub(in crate::http) async fn queue_page(
    pool: &PgPool,
    user: Uuid,
    cursor: &SongPage,
) -> Result<(Vec<Uuid>, Option<SongPage>), ApiError> {
    if !cursor.valid() {
        return Err(invalid());
    }
    let mut input: Browse =
        serde_json::from_value(serde_json::to_value(cursor).map_err(ApiError::unavailable)?)
            .map_err(|_| invalid())?;
    let libraries: Vec<Uuid> = sqlx::query_scalar(
        "SELECT g.library_id FROM library_access g JOIN libraries l ON l.id=g.library_id
         WHERE g.account_id=$1 AND l.removed_at IS NULL AND l.kind='music' AND ($2::uuid IS NULL OR g.library_id=$2)",
    )
    .bind(user)
    .bind(cursor.library_id)
    .fetch_all(pool)
    .await?;
    if libraries.is_empty() {
        return Err(hidden());
    }
    if let Some(id) = cursor.id {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM entities WHERE id=$1 AND available
            AND kind IN ('artist','album') AND library_id=ANY($2)",
        )
        .bind(id)
        .bind(&libraries)
        .fetch_one(pool)
        .await?;
    }
    let mut page = Page::default();
    input.seed = input.sort.as_deref().and_then(shuffle_seed);
    if input.seed.is_some() {
        if matches!(input.view, View::Library) {
            input.view = View::Shuffle;
            input.sort = None;
        } else {
            input.sort = Some("shuffle".into());
        }
    }
    input.copies = copies::Copies::load(pool, &libraries, &input).await?;
    match input.view {
        View::Shuffle => page.queue_results(pool, user, &libraries, &input).await?,
        View::Library => page.library_page(pool, user, &libraries, &input).await?,
        View::Playlist => page.queue_results(pool, user, &libraries, &input).await?,
        _ => return Err(invalid()),
    }
    check_grants(pool, user, &libraries).await?;
    let next = page
        .next_offset
        .filter(|&n| n > cursor.offset && n <= 10_000_000)
        .map(|offset| SongPage {
            offset,
            ..cursor.clone()
        });
    Ok((page.shelves.remove("results").unwrap_or_default(), next))
}

impl Page {
    pub(super) async fn queue_results(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let kinds = kinds(f.group.as_deref())?;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        if matches!(f.view, View::Shuffle)
            && f.group.as_deref() == Some("songs")
            && f.id.is_none()
            && (f.offset == 0 || f.seed.is_some())
            && f.genre.is_none()
            && f.keyword.is_none()
            && !f.sound_filtered()
            && f.q.trim().is_empty()
            && f.sort.is_none()
        {
            let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
            // Shuffled first, so that only the songs drawn are looked up in the
            // files. Nearly every song has one, so a few to spare are enough.
            let wanted = i64::from(f.offset) + i64::from(limit) + 1;
            let mut spare = Some(wanted * 2 + 100);
            let mut rows: Vec<Uuid> = loop {
                let rows: Vec<(Option<Uuid>, i64)> = sqlx::query_as(
                    "WITH drawn AS MATERIALIZED (
                        SELECT b.id,CASE WHEN $3::bigint IS NULL THEN random() END AS chance,
                            hashtextextended(b.id::text,coalesce($3,0)) AS place
                        FROM entities b WHERE b.available AND b.kind='track' AND b.library_id=ANY($1)
                          AND b.id NOT IN (SELECT unnest($4::uuid[])) AND b.id NOT IN (SELECT unnest($6::uuid[])) AND b.id<>ALL(ARRAY(
                            SELECT m.entity_id FROM lists l JOIN list_items m ON m.list_id=l.id
                            WHERE l.type='disliked' AND l.account_id=$7 AND m.entity_id IS NOT NULL))
                        ORDER BY chance,place,b.id LIMIT $8)
                     SELECT page.id,n FROM (SELECT count(*) AS n FROM drawn) total LEFT JOIN LATERAL (
                        SELECT d.id,d.chance,d.place FROM drawn d
                        WHERE EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
                            WHERE s.entity_id=d.id AND f.status='ok')
                        ORDER BY d.chance,d.place,d.id LIMIT $2 OFFSET $5) page ON true
                     ORDER BY page.chance,page.place,page.id",
                )
                .bind(libs)
                .bind(i64::from(limit + 1))
                .bind(f.seed)
                .bind(f.copies.hidden())
                .bind(i64::from(f.offset))
                .bind(&shunned)
                .bind(user)
                .bind(spare)
                .fetch_all(pool)
                .await?;
                let drawn = rows.first().map_or(0, |(_, drawn)| *drawn);
                let songs: Vec<Uuid> = rows.into_iter().filter_map(|(id, _)| id).collect();
                if songs.len() > limit as usize || spare.is_none_or(|spare| drawn < spare) {
                    break songs;
                }
                spare = None;
            };
            if rows.len() > limit as usize {
                rows.pop();
                // Without a seed the next page would draw new random songs.
                self.next_offset = f.seed.map(|_| f.offset + limit);
            }
            self.put("results", rows);
            return Ok(());
        }
        if matches!(f.view, View::Playlist) {
            let name = f
                .list
                .as_deref()
                .filter(|s| !s.is_empty() && s.len() <= 160)
                .ok_or_else(invalid)?;
            let shuffle = f.sort.as_deref() == Some("shuffle");
            if shuffle && f.offset != 0 && f.seed.is_none() {
                return Err(invalid());
            }
            let list_id = if name == "loved" {
                None
            } else {
                Some(crate::http::profile::named_id(name, "playlist").ok_or_else(invalid)?)
            };
            let loved = list_id.is_none();
            let (_, words) = search_words(pool, &f.q).await?;
            let members = |sql: &mut QueryBuilder<Postgres>| {
                sql.push(
                    " FROM lists l JOIN list_items m ON m.list_id=l.id
                     JOIN entities b ON b.id=m.entity_id WHERE ",
                );
                if let Some(id) = list_id {
                    sql.push("l.type='playlist' AND l.id=").push_bind(id);
                    sql.push(" AND (l.account_id=").push_bind(user);
                    sql.push(" OR EXISTS (SELECT FROM list_members p WHERE p.list_id=l.id AND p.account_id=")
                        .push_bind(user)
                        .push("))");
                } else {
                    sql.push("l.type='loved' AND l.account_id=").push_bind(user);
                }
                sql.push(" AND b.available AND b.library_id=ANY(")
                    .push_bind(libs.to_vec())
                    .push(") AND b.kind='track'");
            };
            if f.offset == 0 && !shuffle {
                let mut sql = QueryBuilder::new(
                    "SELECT sum(duration_ms)::bigint FROM (SELECT DISTINCT b.id,b.duration_ms",
                );
                members(&mut sql);
                sql.push(") songs");
                self.duration_ms = sql.build_query_scalar().fetch_one(pool).await?;
            }
            let mut sql = QueryBuilder::new("SELECT b.id");
            members(&mut sql);
            if !words.is_empty() {
                sql.push(" AND ");
                song_words(&mut sql, "b", words);
            }
            // Every column that `song_sort` reads.
            sql.push(" GROUP BY b.id,b.library_id,b.parent_id,b.sort_title,b.duration_ms,b.added_at ORDER BY ");
            if let Some((sort, key)) = f
                .sort
                .as_deref()
                .filter(|_| loved)
                .and_then(|sort| song_sort(sort).map(|key| (sort, key)))
            {
                let order = f.order.unwrap_or_else(|| song_order(sort));
                sql.push(key)
                    .push(order.sql())
                    .push(" NULLS LAST,b.id")
                    .push(order.sql());
            } else {
                if let (true, Some(seed)) = (shuffle, f.seed) {
                    sql.push("hashtextextended(b.id::text,")
                        .push_bind(seed)
                        .push("),");
                } else if shuffle {
                    sql.push("random(),");
                }
                if loved {
                    sql.push("max(m.id::text) DESC,");
                }
                sql.push("min(m.position),b.id");
            }
            sql.push(" LIMIT ")
                .push_bind(i64::from(limit + 1))
                .push(" OFFSET ")
                .push_bind(i64::from(f.offset));
            let mut rows: Vec<Uuid> = sql.build_query_scalar().fetch_all(pool).await?;
            if rows.len() > limit as usize {
                rows.pop();
                self.next_offset = (!shuffle || f.seed.is_some()).then_some(f.offset + limit);
            }
            if let Some(list) = list_id
                && crate::services::links::is_linked(pool, user, list).await?
            {
                let mut all = QueryBuilder::new("SELECT DISTINCT b.id");
                members(&mut all);
                let shown: Vec<Uuid> = all.build_query_scalar().fetch_all(pool).await?;
                let missing = crate::services::links::missing_rows(
                    pool,
                    user,
                    list,
                    &shown.into_iter().collect(),
                )
                .await
                .map_err(ApiError::unavailable)?;
                self.missing_count = Some(missing.len());
                // They have a place in the order of the playlist alone.
                if !shuffle && f.q.trim().is_empty() {
                    let first = f.offset == 0;
                    self.missing = missing
                        .into_iter()
                        .filter(|row| row.after_item_id.map_or(first, |song| rows.contains(&song)))
                        .collect();
                }
            }
            self.put("results", rows);
            return Ok(());
        }
        // Only a scoped shuffle reaches this path. Playlists and the fast
        // whole-library track shuffle have already returned.
        if !matches!(
            f.sort.as_deref(),
            None | Some("added" | "newest" | "oldest" | "title" | "rating" | "sequence")
        ) {
            return Err(invalid());
        }
        let (_, words) = search_words(pool, &f.q).await?;
        let mut builder = QueryBuilder::new("SELECT b.id FROM entities b");
        scope(&mut builder, libs, &kinds, &f.copies);
        restrict(&mut builder, f);
        if !f.copies.hidden().is_empty() {
            builder
                .push(" AND b.id NOT IN (SELECT unnest(")
                .push_bind(f.copies.hidden())
                .push("))");
        }
        // Shuffling a turned-down artist or album by hand still plays it.
        let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
        if !f.id.is_some_and(|id| shunned.contains(&id)) {
            builder
                .push(" AND b.id NOT IN (SELECT unnest(")
                .push_bind(shunned)
                .push("))");
        }
        if let Some(first) = words.first() {
            builder
                .push(" AND b.search_terms LIKE ")
                .push_bind(first)
                .push(" AND b.search_terms LIKE ALL(")
                .push_bind(&words)
                .push(")");
        }
        builder.push(
            " AND (b.kind<>'track' OR EXISTS(
            SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
            WHERE s.entity_id=b.id AND f.status='ok'))
            ORDER BY CASE WHEN ",
        );
        builder
            .push_bind(f.seed)
            .push("::bigint IS NULL THEN random() END,hashtextextended(b.id::text,")
            .push_bind(f.seed.unwrap_or_default())
            .push("),b.id");
        builder
            .push(" LIMIT ")
            .push_bind(i64::from(limit + 1))
            .push(" OFFSET ")
            .push_bind(i64::from(f.offset));
        let mut rows: Vec<Uuid> = builder.build_query_scalar().fetch_all(pool).await?;
        if rows.len() > limit as usize {
            rows.pop();
            self.next_offset = Some(f.offset + limit);
        }
        self.put("results", rows);
        Ok(())
    }
}
