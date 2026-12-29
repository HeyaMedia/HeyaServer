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
pub async fn catalog_totals(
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
            SELECT kind,items AS n FROM library_deltas
            WHERE measure='titles' AND kind NOT IN {counted_live} AND library_id=ANY($1)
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

pub const SONG_ARTIST: &str = "(SELECT a.sort_title FROM entities album
    JOIN entities a ON a.id=album.parent_id AND a.kind='artist'
    WHERE album.id=b.parent_id AND a.library_id=b.library_id)";

// These keys match the subtitle and release columns in a track row.
/// The year of a song in a query that joins its album as `song_album`.
pub const SONG_YEAR: &str = concat!(
    "coalesce(extract(year FROM song_album.release_date)::integer,",
    "song_album.year",
    ")"
);

pub fn song_sort(sort: &str) -> Option<&'static str> {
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

pub fn song_order(sort: &str) -> Direction {
    match sort {
        "title" | "artist" | "album" => Direction::Asc,
        _ => Direction::Desc,
    }
}

pub const VIDEO_SORT: &str = concat!(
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

pub fn detail_filter(sql: &mut QueryBuilder<Postgres>, key: &'static str, value: &str) {
    sql.push(" AND EXISTS(SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key=");
    if key == "genre" {
        sql.push("'genre' AND octet_length(d.value)<=2500");
    } else {
        sql.push_bind(key);
    }
    if key == "genre" {
        // Resolve the spelling once, even when a fresh scan has no statistics yet.
        sql.push(" AND d.value=(SELECT heya_genre(")
            .push_bind(value.to_owned())
            .push(")))");
    } else {
        sql.push(" AND d.value=")
            .push_bind(value.to_owned())
            .push(")");
    }
}

pub(super) fn keyword_filter(sql: &mut QueryBuilder<Postgres>, keyword: &str) {
    sql.push(
        " AND EXISTS(SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=b.id AND d.key='keyword'
            AND lower(d.value)=lower(",
    )
    .push_bind(keyword.to_owned())
    .push("))");
}

/// The items that carry one of these genres.
pub fn tagged(sql: &mut QueryBuilder<Postgres>, genres: &[String]) {
    sql.push(
        "SELECT d.entity_id FROM entity_fields d
            WHERE d.field_type='detail' AND d.key='genre' AND octet_length(d.value)<=2500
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
        "entity_fields d WHERE d.field_type='detail' AND d.entity_id=b.id",
        "entity_fields d WHERE d.field_type='detail' AND d.entity_id=b.parent_id",
        "entities album JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=album.parent_id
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

pub const SONGS_BY_ARTIST: &str = " FROM entities song_artist
    CROSS JOIN LATERAL (SELECT a.id FROM entities a
        WHERE a.parent_id=song_artist.id AND a.kind='album' AND a.available OFFSET 0) song_album
    CROSS JOIN LATERAL (SELECT t.* FROM entities t
        WHERE t.parent_id=song_album.id AND t.kind='track' AND t.available OFFSET 0) b";
pub const SONGS_BY_ALBUM: &str = " FROM entities song_album
    CROSS JOIN LATERAL (SELECT t.* FROM entities t
        WHERE t.parent_id=song_album.id AND t.kind='track' AND t.available OFFSET 0) b";

// Search and shuffle accept the same optional genre and artist or album scope.
pub fn restrict(sql: &mut QueryBuilder<Postgres>, request: &Browse) {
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
pub fn seek_after(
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

pub fn fold_sql(sql: &mut QueryBuilder<Postgres>, expression: &str) {
    sql.push("heya_search_fold(").push(expression).push(")");
}

/// A song matches by its own words and those of its album and artist.
pub fn song_words(sql: &mut QueryBuilder<Postgres>, song: &str, words: Vec<String>) {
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

pub async fn search_words(pool: &PgPool, query: &str) -> Result<(String, Vec<String>), ApiError> {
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
