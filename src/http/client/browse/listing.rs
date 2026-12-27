use super::*;

/// The mood and tempo filters of a song view.
pub(super) fn sound_filters(sql: &mut QueryBuilder<Postgres>, f: &Browse) {
    if let Some(mood) = &f.mood {
        sql.push(" AND ");
        sound::mood_condition(sql, mood);
    }
    if f.bpm_from.is_some() || f.bpm_to.is_some() {
        sql.push(" AND ");
        sound::tempo_condition(sql, f.bpm_from, f.bpm_to);
    }
}

/// Copies of one title in several libraries count once, as the lists show them.
pub(super) async fn catalog_totals(
    pool: &PgPool,
    libs: &[Uuid],
    copies: &copies::Copies,
) -> sqlx::Result<Vec<(String, i64)>> {
    // Series are few, and only their record tells which are anime. The kept
    // counts know nothing of ages, so an account with a limit counts every
    // video title itself.
    let counted_live = if copies.age_limited() {
        "('series','movie','season','episode')"
    } else {
        "('series')"
    };
    let age = copies.age_condition("b");
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT kind,sum(n)::bigint FROM (
            SELECT kind,items AS n FROM library_counts
            WHERE kind NOT IN {counted_live} AND library_id=ANY($1)
            UNION ALL
            SELECT kind,-1 FROM entity_copies WHERE kind NOT IN {counted_live} AND entity_id=ANY($2)
         ) counted GROUP BY kind HAVING sum(n)>0
         UNION ALL SELECT {BROWSE_KIND},count(*) FROM entities b
         WHERE b.kind IN {counted_live} AND b.available AND b.library_id=ANY($1){age}
           AND b.id NOT IN (SELECT unnest($2::uuid[]))
         GROUP BY 1"
    )))
    .bind(libs)
    .bind(copies.hidden())
    .fetch_all(pool)
    .await
}

pub(super) const SONG_ARTIST: &str = "(SELECT a.sort_title FROM entities album
    JOIN entities a ON a.id=album.parent_id AND a.kind='artist'
    WHERE album.id=b.parent_id AND a.library_id=b.library_id)";

// These keys match the subtitle and release columns in a track row.
/// The year of a song in a query that joins its album as `song_album`.
pub(super) const SONG_YEAR: &str = concat!(
    "coalesce(extract(year FROM song_album.release_date)::integer,",
    "song_album.year",
    ")"
);

pub(super) fn song_sort(sort: &str) -> Option<&'static str> {
    match sort {
        "artist" => Some(SONG_ARTIST),
        "album" => Some("(SELECT album.sort_title FROM entities album WHERE album.id=b.parent_id)"),
        "year" => Some(concat!(
            "(SELECT coalesce(extract(year FROM album.release_date)::integer,",
            "album.year",
            ") FROM entities album WHERE album.id=b.parent_id)"
        )),
        "title" | "duration" | "added" => SORT_FIELDS
            .iter()
            .find_map(|&(id, key)| (id == sort).then_some(key)),
        _ => None,
    }
}

pub(super) fn song_order(sort: &str) -> Direction {
    match sort {
        "title" | "artist" | "album" => Direction::Asc,
        _ => Direction::Desc,
    }
}

pub(super) const VIDEO_SORT: &str = concat!(
    " LEFT JOIN LATERAL (SELECT max(s.height) AS height",
    available_sources!(),
    embedded_video!(),
    " WHERE picture.file_id IS NULL) video ON true"
);
pub(super) const BITRATE: &str = concat!(
    "(SELECT max(d.value::numeric)",
    available_sources!(),
    container_bitrate!(),
    ")"
);

pub(super) fn detail_filter(sql: &mut QueryBuilder<Postgres>, key: &'static str, value: &str) {
    sql.push(" AND EXISTS(SELECT FROM entities_details d WHERE d.entity_id=b.id AND d.key=");
    if key == "genre" {
        sql.push("'genre' AND octet_length(d.value)<=2500");
    } else {
        sql.push_bind(key);
    }
    if key == "genre" {
        sql.push(" AND d.value=heya_genre(")
            .push_bind(value.to_owned())
            .push("))");
    } else {
        sql.push(" AND d.value=")
            .push_bind(value.to_owned())
            .push(")");
    }
}

pub(super) fn keyword_filter(sql: &mut QueryBuilder<Postgres>, keyword: &str) {
    sql.push(
        " AND EXISTS(SELECT FROM entities_details d WHERE d.entity_id=b.id AND d.key='keyword'
            AND lower(d.value)=lower(",
    )
    .push_bind(keyword.to_owned())
    .push("))");
}

/// The items that carry one of these genres.
pub(super) fn tagged(sql: &mut QueryBuilder<Postgres>, genres: &[String]) {
    sql.push(
        "SELECT d.entity_id FROM entities_details d
            WHERE d.key='genre' AND octet_length(d.value)<=2500
              AND d.value=ANY(ARRAY(SELECT heya_genre(v) FROM unnest(",
    )
    .push_bind(genres.to_vec())
    .push("::text[]) v))");
}

pub(super) fn song_genre_filter(sql: &mut QueryBuilder<Postgres>, genres: &[String]) {
    // From the genre to its songs: asking each song reads the whole library. A
    // song has it itself, from its album or from the album's artist. The albums
    // are put together first, so that their songs are looked up once.
    sql.push(" AND (b.id=ANY(ARRAY(");
    tagged(sql, genres);
    sql.push(")) OR b.parent_id=ANY(ARRAY(");
    tagged(sql, genres);
    sql.push(
        " UNION SELECT album.id FROM entities album
            WHERE album.kind='album' AND album.parent_id=ANY(ARRAY(",
    );
    tagged(sql, genres);
    sql.push(")))))");
}

/// The same question asked of each song, for a list that something else has
/// made short already. With `each`, PostgreSQL may not read the genre as a whole.
pub(super) fn song_has_genre(sql: &mut QueryBuilder<Postgres>, genres: &[String], each: bool) {
    for (at, owner) in [
        "entities_details d WHERE d.entity_id=b.id",
        "entities_details d WHERE d.entity_id=b.parent_id",
        "entities album JOIN entities_details d ON d.entity_id=album.parent_id
            WHERE album.id=b.parent_id AND album.kind='album'",
    ]
    .into_iter()
    .enumerate()
    {
        sql.push(if at == 0 { " AND (" } else { " OR " })
            .push("EXISTS(SELECT FROM ")
            .push(owner)
            .push(
                " AND d.key='genre' AND octet_length(d.value)<=2500
                  AND d.value=ANY(ARRAY(SELECT heya_genre(v) FROM unnest(",
            )
            .push_bind(genres.to_vec())
            .push("::text[]) v))")
            .push(if each { " OFFSET 0)" } else { ")" });
    }
    sql.push(")");
}

pub(super) fn parent_filter(sql: &mut QueryBuilder<Postgres>, ids: Vec<Uuid>) {
    sql.push(" AND b.parent_id IN (SELECT unnest(")
        .push_bind(ids.clone())
        .push(") UNION SELECT p.id FROM entities p WHERE p.available AND p.parent_id=ANY(")
        .push_bind(ids)
        .push("))");
}

pub(super) const SONGS_BY_ARTIST: &str = " FROM entities song_artist
    CROSS JOIN LATERAL (SELECT a.id FROM entities a
        WHERE a.parent_id=song_artist.id AND a.kind='album' AND a.available OFFSET 0) song_album
    CROSS JOIN LATERAL (SELECT t.* FROM entities t
        WHERE t.parent_id=song_album.id AND t.kind='track' AND t.available OFFSET 0) b";
pub(super) const SONGS_BY_ALBUM: &str = " FROM entities song_album
    CROSS JOIN LATERAL (SELECT t.* FROM entities t
        WHERE t.parent_id=song_album.id AND t.kind='track' AND t.available OFFSET 0) b";

pub(super) type Totals = (Option<i64>, Option<SqlJson<Vec<Letter>>>);

/// How many titles a whole group has, and where each letter starts.
pub(super) async fn whole_totals(
    pool: &PgPool,
    libs: &[Uuid],
    kinds: &[&'static str],
    copies: &copies::Copies,
    letters: Option<Direction>,
) -> Result<Totals, ApiError> {
    // The kept counts know neither ages nor which series are anime.
    if !copies.age_limited() && kinds.contains(&"tv") == kinds.contains(&"anime") {
        return kept_totals(pool, libs, kinds, copies, letters).await;
    }
    let mut sql = QueryBuilder::new(
        "WITH matches AS NOT MATERIALIZED (SELECT b.sort_title AS sort_key FROM entities b",
    );
    scope(&mut sql, libs, kinds, copies);
    if !copies.hidden().is_empty() {
        sql.push(" AND b.id NOT IN (SELECT unnest(")
            .push_bind(copies.hidden())
            .push("))");
    }
    sql.push(")");
    if let Some(order) = letters {
        letter_offsets(&mut sql, order);
        sql.push(" SELECT ");
        letter_totals(&mut sql, order);
    } else {
        sql.push(" SELECT count(*),NULL::jsonb FROM matches");
    }
    Ok(sql.build_query_as().fetch_one(pool).await?)
}

/// The same from `letter_counts`, less the copies that the list leaves out.
async fn kept_totals(
    pool: &PgPool,
    libs: &[Uuid],
    kinds: &[&'static str],
    copies: &copies::Copies,
    letters: Option<Direction>,
) -> Result<Totals, ApiError> {
    // Titles sort by their bytes, so the first characters are in the order of
    // the titles behind them.
    let mut sql = QueryBuilder::new(
        "WITH firsts AS (SELECT first,sum(items) AS n,first AS key FROM (
            SELECT first,items FROM letter_counts WHERE library_id=ANY(",
    );
    sql.push_bind(libs)
        .push(") AND kind=ANY(")
        .push_bind(entity_kinds(kinds))
        .push(")");
    if !copies.hidden().is_empty() {
        sql.push(
            " UNION ALL SELECT left(b.sort_title,1),-1
              FROM (SELECT DISTINCT unnest(",
        )
        .push_bind(copies.hidden())
        .push("::uuid[]) AS entity_id) hidden ")
        .push(title_of!("hidden"));
        scope(&mut sql, libs, kinds, copies);
    }
    sql.push(") parts GROUP BY first HAVING sum(items)>0)");
    if let Some(order) = letters {
        initial_offsets(&mut sql, order);
        sql.push(" SELECT ");
        letter_totals(&mut sql, order);
    } else {
        sql.push(" SELECT coalesce(sum(n),0)::bigint,NULL::jsonb FROM firsts");
    }
    Ok(sql.build_query_as().fetch_one(pool).await?)
}

/// One row per letter gives the total and offsets without ranking or
/// materializing each match. Digits and signs before the letters are all "#".
pub(super) fn letter_offsets(sql: &mut QueryBuilder<Postgres>, order: Direction) {
    let pick = match order {
        Direction::Asc => "min",
        Direction::Desc => "max",
    };
    sql.push(
        // Fold the few first characters, not one for each title.
        ", firsts AS (SELECT left(sort_key,1) AS first,count(*) AS n,",
    )
    .push(pick)
    .push("(sort_key) AS key FROM matches GROUP BY 1)");
    initial_offsets(sql, order);
}

/// Where each letter starts, from `firsts`: a first character, how many titles
/// have it and the key that says its place.
fn initial_offsets(sql: &mut QueryBuilder<Postgres>, order: Direction) {
    let pick = match order {
        Direction::Asc => "min",
        Direction::Desc => "max",
    };
    sql.push(
        ", initials AS (
        SELECT CASE WHEN first COLLATE \"default\" ~ '^[[:alpha:]]'
                THEN upper(first COLLATE \"default\")
            WHEN first<'a' THEN '#' END letter,
            sum(n) n,",
    )
    .push(pick)
    .push(
        // A symbol that sorts among or after the letters has no letter of its
        // own, but counts in the offsets of those that follow it.
        "(key) first_key FROM firsts GROUP BY 1,
            CASE WHEN first COLLATE \"default\" !~ '^[[:alpha:]]' AND first>='a' THEN first END),
        offsets AS (SELECT letter,n,first_key,
            (sum(n) OVER (ORDER BY first_key",
    )
    .push(order.sql())
    .push(")-n)::bigint AS row_offset FROM initials)");
}

pub(super) fn letter_totals(sql: &mut QueryBuilder<Postgres>, order: Direction) {
    sql.push(
        "coalesce((SELECT sum(n)::bigint FROM offsets),0),
        coalesce((SELECT jsonb_agg(jsonb_build_object('letter',letter,'offset',row_offset)
            ORDER BY first_key",
    )
    .push(order.sql())
    .push(") FROM offsets WHERE letter IS NOT NULL),'[]'::jsonb)");
}

pub(super) type LibraryRows = (
    Vec<Uuid>,
    Option<i64>,
    Option<SqlJson<Vec<Letter>>>,
    Option<SqlJson<Vec<saved::GroupCount>>>,
    bool,
);

impl Page {
    pub(super) async fn library_page(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        let saved = matches!(f.view, View::Saved);
        let mut group = kinds(f.group.as_deref())?;
        if saved && f.group.as_deref().unwrap_or("all") == "all" {
            group.push("audiobook");
        }
        let named = if saved {
            saved::named_list(pool, user, f).await?
        } else {
            None
        };
        let mut selected = group.clone();
        let mut visible = saved::ROOTS.to_vec();
        if let Some(id) = &f.row_type {
            let (kinds, _) = row_type(id).ok_or_else(invalid)?;
            selected.retain(|kind| kinds.contains(kind));
            visible.retain(|kind| kinds.contains(kind));
        }
        if visible.iter().any(|kind| matches!(*kind, "tv" | "anime")) {
            visible.extend(["season", "episode"]);
        }
        let sort = f
            .sort
            .as_deref()
            .unwrap_or(if matches!(f.view, View::Library) {
                "title"
            } else {
                "newest"
            });
        // It would read the files of every song in the library.
        if sort == "bitrate" && !saved && group == ["track"] {
            return Err(invalid());
        }
        let song_key = if !saved && group == ["track"] {
            song_sort(sort)
        } else {
            None
        };
        // An artist's songs: the chart's in its order, then the others as in
        // "sequence", the newest release first.
        let popular = match (sort, f.id) {
            ("popular", Some(artist)) if !saved && group == ["track"] => {
                Some(music_artist::popular(pool, user, artist).await?)
            }
            ("popular", _) => return Err(invalid()),
            _ => None,
        };
        let order = f.order.unwrap_or_else(|| {
            if popular.is_some() {
                return Direction::Asc;
            }
            if song_key.is_some() {
                return song_order(sort);
            }
            match sort {
                "title" | "artist" | "content_rating" | "oldest" | "manual" => Direction::Asc,
                _ => Direction::Desc,
            }
        });
        let sort_key = match (song_key, sort) {
            // A join, since a lookup for each of a few hundred thousand songs takes long.
            (Some(SONG_ARTIST), _) => "song_artist.sort_title",
            (Some(_), "album") => "song_album.sort_title",
            (Some(_), "year") => SONG_YEAR,
            (Some(key), _) => key,
            (_, "manual") if named.is_some() => "member.position",
            (_, "artist") if !saved && group == ["album"] => {
                "ARRAY[(SELECT a.sort_title FROM entities a WHERE a.id=b.parent_id AND a.kind='artist'),b.sort_title]"
            }
            (_, "newest" | "oldest") => YEAR,
            (_, "sequence") => "album.year",
            (_, "popular") => "ARRAY[coalesce(array_position(",
            (_, "random") => "hashtextextended(b.id::text,",
            (_, "plays") => "coalesce(listens.plays,0)",
            _ => SORT_FIELDS
                .iter()
                .find(|(id, _)| *id == sort)
                .map(|(_, key)| *key)
                .ok_or_else(invalid)?,
        };
        let quick = f
            .filter
            .as_deref()
            .filter(|id| *id != "all")
            .map(|id| {
                QUICK_FILTERS
                    .iter()
                    .find(|(name, _)| *name == id)
                    .map(|(_, condition)| *condition)
                    .ok_or_else(invalid)
            })
            .transpose()?;
        // Books keep their single filters.
        if f.filters.is_some()
            && !saved
            && matches!(f.group.as_deref(), Some("books" | "audiobooks"))
        {
            return Err(invalid());
        }
        let combined = f
            .filters
            .as_deref()
            .map(filters::LibraryFilters::parse)
            .transpose()?
            .unwrap_or_default();
        // A library of music has conditions of its own.
        let music = match group.as_slice() {
            [kind @ ("artist" | "album" | "track")] if !saved && f.filters.is_some() => Some(*kind),
            _ => None,
        };
        if music.is_some_and(|kind| !combined.fits_music(kind))
            || music.is_none() && combined.asks_played()
        {
            return Err(invalid());
        }
        let words = search_words(pool, &f.q).await?.1;
        let limit = f.limit.unwrap_or(60).clamp(1, 100);
        let first = f.offset == 0 && f.after.is_none();
        let letters = first && sort == "title";
        let history = sort_key.starts_with("h.")
            || quick.is_some_and(|condition| condition.starts_with("h."))
            || combined.needs_history();
        let sequence = sort == "sequence" || popular.is_some();
        if sequence && f.after.is_some() {
            return Err(invalid());
        }
        let totals_only = !saved && f.part.as_deref() == Some("totals");
        if totals_only && !first {
            return Err(invalid());
        }
        // Anything that narrows the list, besides the combined filters.
        let narrowed = !words.is_empty()
            || quick.is_some()
            || f.genre.is_some()
            || f.keyword.is_some()
            || f.year.is_some()
            || f.decade.is_some()
            || f.country.is_some()
            || f.studio.is_some()
            || f.collection.is_some()
            || f.person.is_some()
            || f.sound_filtered()
            || f.content_rating.is_some();
        if music == Some("track")
            && matches!(sort, "title" | "added")
            && !narrowed
            && !totals_only
            && (!first || f.later)
            && f.after.is_none()
            && f.id.is_none()
            && f.role.is_none()
            && f.row_type.is_none()
        {
            let walk = walk::Walk {
                user,
                libs,
                copies: &f.copies,
                key: sort_key,
                order,
            };
            if let Some(ids) = walk
                .page(pool, &combined, f.offset as usize, limit as usize)
                .await?
            {
                self.list_page(f, limit, ids, sequence);
                if first {
                    self.totals_pending = Some(true);
                    self.filters = Some(combined);
                }
                return Ok(());
            }
        }

        let mut sql = QueryBuilder::new("");
        let roots = if saved { &visible } else { &selected };
        // What the files of films and shows have is kept for each title.
        let streams = music.is_none() && combined.needs_streams();
        let stale = if streams && filters::kept(roots) {
            Some(crate::library::title_streams::stale(pool).await?)
        } else {
            None
        };
        if history {
            start_history(&mut sql, user, libs, roots);
            sql.push(", ");
        } else if sort == "plays" {
            sql.push("WITH viewer AS (SELECT ")
                .push_bind(user)
                .push("::uuid AS account_id), ");
        } else {
            sql.push("WITH ");
        }
        if let Some(stale) = &stale {
            filters::live(&mut sql, libs, roots, &f.copies, stale);
        } else if streams {
            combined.stream_matches(&mut sql, libs, roots, &f.copies);
        }
        if sort == "plays" {
            sql.push("listens AS (")
                .push(include_str!("../music_counts.sql"))
                .push("), ");
        }
        if saved {
            saved::members(&mut sql, user, named.as_ref());
        }
        let filtered = narrowed || f.filters.is_some();
        let merge_hits = !saved && !f.copies.hidden().is_empty() && filtered;
        // A whole group in some order. Its totals are read apart, and its page
        // in the order of an index where there is one.
        let whole =
            !saved && !filtered && !history && !sequence && f.id.is_none() && f.role.is_none();
        // The indexes start with the library, so each has an order of its own.
        let by_library = whole && libs.len() > 1 && sort != "plays";
        sql.push(if saved {
            "visible AS ("
        } else if merge_hits {
            "raw_matches AS ("
        } else {
            "matches AS NOT MATERIALIZED ("
        })
        .push("SELECT b.id,");
        // The planner expects far fewer songs behind a parent than there are, and
        // would sort them all. So the page is told to walk down from the parents.
        let (from, top) = match (song_key.is_some() && whole, sort) {
            (true, "artist") => (SONGS_BY_ARTIST, "song_artist"),
            (true, "album" | "year") => (SONGS_BY_ALBUM, "song_album"),
            _ => (" FROM entities b", "b"),
        };
        if by_library {
            sql.push(top).push(".library_id,");
        }
        if saved {
            sql.push(saved::KIND).push(" AS kind,");
        }
        // Added goes by what arrived, as the Home rows do.
        if sort == "added" && !saved && home::by_arrival(&selected) {
            home::arrival_key(&mut sql, order, f.copies.hidden());
        } else {
            sql.push(sort_key);
        }
        if sort == "random" {
            sql.push_bind(f.seed.unwrap_or_default()).push(")");
        }
        if let Some(ids) = popular {
            sql.push_bind(ids)
                .push("::uuid[],b.id),2147483647)::bigint,-coalesce(album.year,0)]");
        }
        sql.push(" AS sort_key");
        if saved && first {
            sql.push(",")
                .push(YEAR)
                .push(" IS NOT NULL AS has_year,b.rating IS NOT NULL AS has_rating,")
                .push(saved::COVER)
                .push(" AS art");
        }
        if sequence {
            sql.push(",b.parent_id,tr.disc_number AS disc,tr.track_number AS number");
        }
        sql.push(from);
        if top == "b" && song_key.is_some() && matches!(sort, "artist" | "album" | "year") {
            sql.push(
                " JOIN entities song_album ON song_album.id=b.parent_id AND song_album.available
                    AND song_album.kind='album' AND song_album.library_id=b.library_id",
            );
        }
        if top == "b" && sort_key == "song_artist.sort_title" {
            sql.push(
                " JOIN entities song_artist ON song_artist.id=song_album.parent_id
                    AND song_artist.available
                    AND song_artist.kind='artist' AND song_artist.library_id=b.library_id",
            );
        }
        if sort == "content_rating" || f.content_rating.is_some() || combined.needs_certification()
        {
            sql.push(CONTENT_RATING);
        }
        if sort == "resolution" {
            sql.push(VIDEO_SORT);
        }
        if saved {
            sql.push(" JOIN saved_members member ON member.id=b.id");
        }
        if sort == "plays" {
            sql.push(" LEFT JOIN listens ON listens.id=b.id");
        }
        if history {
            sql.push(" LEFT JOIN history h ON h.item_id=b.id");
        }
        if sequence {
            sql.push(
                " LEFT JOIN music_tracks tr ON tr.id=b.id
                LEFT JOIN entities album ON album.id=b.parent_id AND album.available",
            );
        }
        scope(&mut sql, libs, roots, &f.copies);
        if top != "b" {
            sql.push(" AND ")
                .push(top)
                .push(".available AND ")
                .push(top)
                .push(".kind=")
                .push(if sort == "artist" {
                    "'artist'"
                } else {
                    "'album'"
                })
                .push(" AND ")
                .push(top)
                .push(".library_id=ANY(")
                .push_bind(libs)
                .push(")");
        }
        library_filters(&mut sql, f, quick)?;
        match (music, &stale) {
            (Some(kind), _) => combined.apply_music(&mut sql, user, libs, kind, totals_only),
            (None, Some(stale)) => combined.apply_kept(&mut sql, stale),
            (None, None) => combined.apply(&mut sql),
        }
        if !merge_hits && !f.copies.hidden().is_empty() {
            sql.push(" AND b.id NOT IN (SELECT unnest(")
                .push_bind(f.copies.hidden())
                .push("))");
        }
        if !words.is_empty() {
            sql.push(" AND b.search_terms LIKE ")
                .push_bind(&words[0])
                .push(" AND b.search_terms LIKE ALL(")
                .push_bind(&words)
                .push(")");
        }
        if sequence {
            sql.push(" AND (b.kind<>'track' OR EXISTS(SELECT FROM entity_files m JOIN library_files f ON f.id=m.file_id
                WHERE m.entity_id=b.id AND f.status='ok'))");
        }
        sql.push(")");
        if merge_hits {
            f.copies.group_matches(&mut sql, false, false, sequence);
        }
        if saved {
            sql.push(", matches AS (SELECT * FROM visible WHERE kind=ANY(")
                .push_bind(&selected)
                .push("))");
        }
        if let Some(after) = f.after {
            sql.push(", anchor AS (SELECT id,sort_key FROM matches WHERE id=")
                .push_bind(after)
                .push(")");
        }
        if letters && !whole {
            letter_offsets(&mut sql, order);
        }
        let end = i64::from(f.offset) + i64::from(limit) + 1;
        sql.push(" SELECT ARRAY(SELECT page.id FROM ");
        if by_library {
            sql.push("unnest(").push_bind(libs).push(
                "::uuid[]) library(id) CROSS JOIN LATERAL (
                    SELECT page.id,page.sort_key FROM matches page",
            );
        } else {
            sql.push("matches page");
        }
        if f.after.is_some() {
            if matches!(sort, "title" | "added" | "random" | "plays") {
                // Fetch the boundary once. A join can turn the cursor into a
                // filter applied to every preceding row of an ordered index.
                sql.push(if by_library {
                    " WHERE page.library_id=library.id AND (page.sort_key,page.id) "
                } else {
                    " WHERE (page.sort_key,page.id) "
                })
                .push(order.comparison())
                .push(" (SELECT sort_key,id FROM anchor)");
            } else {
                sql.push(" CROSS JOIN anchor a WHERE ");
                if by_library {
                    sql.push("page.library_id=library.id AND ");
                }
                seek_after(&mut sql, order, |sql| {
                    sql.push("page.id ").push(order.comparison()).push(" a.id");
                });
            }
        } else if by_library {
            sql.push(" WHERE page.library_id=library.id");
        }
        let ordered = |sql: &mut QueryBuilder<Postgres>| {
            sql.push(" ORDER BY page.sort_key").push(order.sql());
            if !matches!(sort, "title" | "added" | "random") {
                sql.push(" NULLS LAST");
            }
            sql.push(",");
            if sequence {
                sql.push("parent_id,disc,number,");
            }
            sql.push("page.id").push(order.sql());
        };
        ordered(&mut sql);
        if by_library {
            sql.push(" LIMIT ").push_bind(end).push(") page");
            ordered(&mut sql);
        }
        sql.push(" LIMIT ")
            .push_bind(i64::from(limit + 1))
            .push(" OFFSET ")
            .push_bind(i64::from(f.offset))
            .push("),");
        if whole {
            sql.push("NULL::bigint,NULL::jsonb");
        } else if letters {
            letter_totals(&mut sql, order);
        } else if first {
            sql.push("(SELECT count(*) FROM matches),NULL::jsonb");
        } else {
            sql.push("NULL::bigint,NULL::jsonb");
        }
        if saved && first {
            sql.push(", (SELECT coalesce(jsonb_agg(g),'[]'::jsonb) FROM (
                SELECT coalesce(kind,'all') AS kind,count(*) AS total,
                       bool_or(has_year) AS has_year,bool_or(has_rating) AS has_rating,
                       (array_agg(art ORDER BY sort_key")
                .push(order.sql()).push(" NULLS LAST,id").push(order.sql())
                .push("))[1] AS cover FROM visible GROUP BY GROUPING SETS ((kind),()) HAVING count(*)>0) g)");
        } else {
            sql.push(", NULL::jsonb");
        }
        sql.push(if f.after.is_some() {
            ",EXISTS(SELECT FROM anchor)"
        } else {
            ",true"
        });
        let rows = async {
            if let ([kind @ ("track" | "album" | "artist")], "plays", Direction::Desc, None, true) =
                (selected.as_slice(), sort, order, f.after, whole)
                && let Some(ids) =
                    by_plays::page(pool, user, libs, kind, &f.copies, f.offset, limit).await?
            {
                return Ok((ids, None, None, None, true));
            }
            if let (["artist"], "added", Direction::Desc, None, true) =
                (selected.as_slice(), sort, order, f.after, whole)
                && let Some(ids) =
                    home::arrived_artists(pool, libs, &f.copies, f.offset, limit).await?
            {
                return Ok((ids, None, None, None, true));
            }
            let rows: LibraryRows = if f.filters.is_some() {
                let mut tx = filters::transaction(pool).await?;
                if totals_only && music == Some("track") {
                    filters::together(&mut tx).await?;
                }
                let rows = sql.build_query_as().fetch_one(&mut *tx).await?;
                tx.commit().await?;
                rows
            } else {
                sql.build_query_as().fetch_one(pool).await?
            };
            Ok::<_, ApiError>(rows)
        };
        let extra = async || {
            let options = async {
                Ok(match first {
                    true => Some(library_options(pool, user, libs, &group, &f.copies).await?),
                    false => None,
                })
            };
            let totals = async {
                Ok(match whole && first {
                    true => {
                        whole_totals(pool, libs, &selected, &f.copies, letters.then_some(order))
                            .await?
                    }
                    false => (None, None),
                })
            };
            tokio::try_join!(options, totals)
        };
        let (rows, extra) = if whole && totals_only {
            ((Vec::new(), None, None, None, true), Some(extra().await?))
        } else if whole && first && f.later {
            let rows = rows.await?;
            // A page that is not full is the whole list, and says so.
            let full = rows.0.len() > limit as usize;
            let extra = if full { None } else { Some(extra().await?) };
            (rows, extra)
        } else {
            let (rows, extra) = tokio::try_join!(rows, extra())?;
            (rows, Some(extra))
        };
        self.totals_pending = extra.is_none().then_some(true);
        let (options, totals) = extra.unwrap_or_default();
        let (mut ids, mut total, mut letters, counts, anchor_found) = rows;
        if whole {
            (total, letters) = totals;
        }
        if totals_only {
            ids.clear();
        }
        if !anchor_found {
            return Err(invalid());
        }
        self.list_page(f, limit, ids, sequence);
        self.total = total;
        self.letters = letters.map(|SqlJson(letters)| letters);
        if let Some(SqlJson(counts)) = counts {
            self.saved = Some(saved::layout(self, f, named, counts, sort, libs.is_empty()));
        }
        if let Some((options, genres)) = options {
            self.options = Some(options);
            self.genres = genres;
            self.filters = f.filters.is_some().then_some(combined);
        }
        Ok(())
    }

    /// The titles of a page. `ids` may hold one past it, which says that more follow.
    fn list_page(&mut self, f: &Browse, limit: u32, mut ids: Vec<Uuid>, sequence: bool) {
        if ids.len() > limit as usize {
            ids.truncate(limit as usize);
            self.next_offset = f.after.is_none().then_some(f.offset + limit);
            self.next_cursor = (!sequence).then(|| ids.last().copied()).flatten();
        }
        self.put("results", ids);
    }
}

// Search and shuffle accept the same optional genre and artist or album scope.
pub(super) fn restrict(sql: &mut QueryBuilder<Postgres>, request: &Browse) {
    if let Some(genre) = &request.genre {
        if matches!(request.view, View::Shuffle) && request.group.as_deref() == Some("songs") {
            song_genre_filter(sql, std::slice::from_ref(genre));
        } else {
            detail_filter(sql, "genre", genre);
        }
    }
    if let Some(keyword) = &request.keyword {
        keyword_filter(sql, keyword);
    }
    if let Some(id) = request.id {
        parent_filter(sql, request.copies.members(id));
    }
    sound_filters(sql, request);
}

// Compare NULLS LAST in either direction, then defer equal keys to the caller's tie-breaker.
pub(super) fn seek_after(
    sql: &mut QueryBuilder<Postgres>,
    order: Direction,
    tie: impl FnOnce(&mut QueryBuilder<Postgres>),
) {
    sql.push("(page.sort_key ").push(order.comparison()).push(
        " a.sort_key
        OR (page.sort_key IS NULL AND a.sort_key IS NOT NULL)
        OR (page.sort_key IS NOT DISTINCT FROM a.sort_key AND (",
    );
    tie(sql);
    sql.push(")))");
}

pub(super) fn fold_sql(sql: &mut QueryBuilder<Postgres>, expression: &str) {
    sql.push("heya_search_fold(").push(expression).push(")");
}

/// A song matches by its own words and those of its album and artist.
pub(super) fn song_words(sql: &mut QueryBuilder<Postgres>, song: &str, words: Vec<String>) {
    sql.push("(SELECT heya_search_loose(concat_ws(' ',")
        .push(song)
        .push(
            ".search_terms,a.search_terms,r.search_terms))
             FROM entities a LEFT JOIN entities r ON r.id=a.parent_id WHERE a.id=",
        )
        .push(song)
        .push(".parent_id) LIKE ALL(")
        // Punctuation does not count, as in the main search: \"acdc\" finds AC/DC.
        .push_bind(
            words
                .into_iter()
                .map(|word| {
                    let loose =
                        word.replace(['-', '.', '\'', '’', '/', '‐', ':', ',', '!', '?', '*'], "");
                    if loose == "%%" { word } else { loose }
                })
                .collect::<Vec<_>>(),
        )
        .push(")");
}

pub(super) async fn search_words(
    pool: &PgPool,
    query: &str,
) -> Result<(String, Vec<String>), ApiError> {
    if query.trim().is_empty() {
        return Ok((String::new(), Vec::new()));
    }
    let term: String = sqlx::query_scalar("SELECT heya_search_fold($1)")
        .bind(query)
        .fetch_one(pool)
        .await?;
    let mut words = term
        .split_whitespace()
        .map(|w| {
            format!(
                "%{}%",
                w.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
        .collect::<Vec<_>>();
    if words.len() > 24 {
        return Err(invalid());
    }
    words.sort_by_key(|s| std::cmp::Reverse(s.len()));
    Ok((term, words))
}
