use super::*;

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CreditRole {
    Director,
    Actor,
    Writer,
    Producer,
}

impl CreditRole {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Director => "director",
            Self::Actor => "actor",
            Self::Writer => "writer",
            Self::Producer => "producer",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum FacetField {
    Genre,
    Year,
    Decade,
    ContentRating,
    Collection,
    Director,
    Actor,
    Writer,
    Producer,
    Country,
    Studio,
    Network,
    /// Series status, such as Ended.
    Status,
    Resolution,
    Hdr,
    VideoCodec,
    AudioCodec,
    AudioLanguage,
    SubtitleLanguage,
    /// Songs only: moods from sound analysis.
    Mood,
    /// Songs only: bands of the tagged tempo.
    Tempo,
}

pub(super) const CREDIT_ROLE: &str = "CASE
    WHEN c.role='cast' THEN 'actor'
    WHEN c.role='crew' AND lower(c.job) IN ('director','co-director','creator') THEN 'director'
    WHEN c.role='crew' AND (lower(c.department)='writing' OR lower(c.job) IN ('writer','screenplay','story','teleplay')) THEN 'writer'
    WHEN c.role='crew' AND lower(c.job) LIKE '%producer%' THEN 'producer' END";
pub(super) const CONTENT_RATING: &str = crate::metadata::RATING;
// Each covers a whole library: one set per check, not one lookup per title.
pub(super) const HAS_YEAR: &str = "b.year IS NOT NULL";
pub(super) const HAS_CONTENT_RATING: &str = crate::metadata::RATED;
pub(super) const FIELD_AVAILABILITY: &[(&str, &str)] = &[
    (
        "genre",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='genre' AND octet_length(value)<=2500)",
    ),
    ("year", HAS_YEAR),
    ("decade", HAS_YEAR),
    (
        "country",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='country')",
    ),
    (
        "studio",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='studio')",
    ),
    ("content_rating", HAS_CONTENT_RATING),
    (
        "network",
        "b.id IN (SELECT entity_id FROM entities_details WHERE key='network')",
    ),
    (
        "status",
        "EXISTS(SELECT FROM tv_series t WHERE t.id=b.id AND t.status<>'')",
    ),
    (
        "collection",
        "EXISTS(SELECT FROM list_items m JOIN lists l ON l.id=m.list_id
         WHERE m.entity_id=b.id AND l.type='collection' AND l.name IS NOT NULL)",
    ),
];
pub(super) const CREDIT_ROLES: &[CreditRole] = &[
    CreditRole::Director,
    CreditRole::Actor,
    CreditRole::Writer,
    CreditRole::Producer,
];

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct FacetValue {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) count: i64,
}

#[derive(sqlx::FromRow)]
pub(super) struct Counted {
    #[sqlx(flatten)]
    pub(super) value: FacetValue,
    pub(super) total: i64,
}

#[derive(Default, Serialize, JsonSchema)]
pub(super) struct FacetPage {
    pub(super) values: Vec<FacetValue>,
    pub(super) next_offset: Option<u32>,
    /// How many values there are, for the fields that are counted whole. Absent
    /// past the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total: Option<i64>,
    /// Mood and tempo facets: the songs in scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) songs: Option<i64>,
    /// Mood and tempo facets: the songs in scope that have a value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) measured: Option<i64>,
}

// Catalog kind `series` remains `tv` or `anime` in the browse API.
pub(super) const BROWSE_KIND: &str = "CASE WHEN b.kind='series' THEN CASE WHEN EXISTS (
    SELECT FROM tv_series s WHERE s.id=b.id AND s.anime) THEN 'anime' ELSE 'tv' END
    ELSE b.kind END";

pub(super) fn scope(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
) {
    sql.push(" WHERE b.available")
        .push(copies.age_condition("b"))
        .push(" AND b.library_id=");
    if let [library] = libs {
        sql.push_bind(*library);
    } else {
        sql.push("ANY(").push_bind(libs).push(")");
    }
    let tv = kinds.contains(&"tv");
    let anime = kinds.contains(&"anime");
    let entity_kinds: Vec<_> = kinds
        .iter()
        .copied()
        .filter(|kind| !matches!(*kind, "tv" | "anime"))
        .chain((tv || anime).then_some("series"))
        .map(str::to_owned)
        .collect();
    sql.push(" AND b.kind=");
    if entity_kinds.len() == 1 {
        sql.push_bind(entity_kinds.into_iter().next().unwrap());
    } else {
        sql.push("ANY(").push_bind(entity_kinds).push(")");
    }
    if tv != anime {
        sql.push(" AND (b.kind<>'series' OR ");
        if tv {
            sql.push("NOT ");
        }
        sql.push("EXISTS(SELECT FROM tv_series s WHERE s.id=b.id AND s.anime))");
    }
}

pub(super) async fn facet_page(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    f: &Browse,
) -> Result<FacetPage, ApiError> {
    let field = f.field.ok_or_else(invalid)?;
    let kinds = kinds(f.group.as_deref())?;
    let limit = f.limit.unwrap_or(60).clamp(1, 100);
    if matches!(field, FacetField::Mood | FacetField::Tempo) {
        if kinds != ["track"] {
            return Err(invalid());
        }
        let tempo = matches!(field, FacetField::Tempo);
        return sound::facets(pool, user, libs, tempo, f).await;
    }
    // The codecs of music are kept, so they are counted like genres.
    let codecs = matches!(field, FacetField::AudioCodec)
        && matches!(kinds.as_slice(), ["artist" | "album" | "track"]);
    if filters::stream_field(field) && !codecs {
        return filters::stream_facets(pool, libs, &kinds, field, f).await;
    }
    let codec_label = filters::audio_codec_label("v.codec");
    let (id, label, join, role) = match field {
        FacetField::AudioCodec => (
            "v.codec",
            codec_label.as_str(),
            " JOIN item_audio_codecs v ON v.entity_id=b.id",
            None,
        ),
        FacetField::Genre => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='genre' AND octet_length(v.value)<=2500",
            None,
        ),
        FacetField::Year => (
            concat!("b.year", "::text"),
            concat!("b.year", "::text"),
            "",
            None,
        ),
        FacetField::Decade => (
            concat!("(", "b.year", "/10*10)::text"),
            concat!("(", "b.year", "/10*10)::text||'s'"),
            "",
            None,
        ),
        FacetField::ContentRating => (
            "certification.value",
            "certification.value",
            CONTENT_RATING,
            None,
        ),
        FacetField::Collection => (
            COLLECTION_KEY,
            "l.name",
            concat!(
                " JOIN list_items m ON m.entity_id=b.id JOIN lists l ON l.id=m.list_id AND l.type='collection'",
                not_covered!()
            ),
            None,
        ),
        FacetField::Country => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='country'",
            None,
        ),
        FacetField::Studio => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='studio'",
            None,
        ),
        FacetField::Network => (
            "v.value",
            "v.value",
            " JOIN entities_details v ON v.entity_id=b.id AND v.key='network'",
            None,
        ),
        FacetField::Status => (
            "nullif(t.status,'')",
            "t.status",
            " JOIN tv_series t ON t.id=b.id",
            None,
        ),
        person => {
            let role = match person {
                FacetField::Director => CreditRole::Director,
                FacetField::Actor => CreditRole::Actor,
                FacetField::Writer => CreditRole::Writer,
                FacetField::Producer => CreditRole::Producer,
                _ => unreachable!(),
            };
            (
                "p.id::text",
                "p.name",
                " JOIN credits c ON c.entity_id=b.id JOIN people p ON p.id=c.person_id",
                Some(role),
            )
        }
    };
    let by_count = match f.sort.as_deref() {
        None | Some("name") => false,
        Some("count") => true,
        Some(_) => return Err(invalid()),
    };
    let single = join.is_empty() || matches!(field, FacetField::Genre | FacetField::AudioCodec);
    let mut sql = QueryBuilder::new("SELECT id,label,count,count(*) OVER () AS total FROM (");
    let tv = kinds.contains(&"tv");
    let anime = kinds.contains(&"anime");
    // The genres of a half a million songs are counted as they change. The kept
    // counts know neither ages nor which series are anime.
    let kept = matches!(field, FacetField::Genre) && !f.copies.age_limited() && tv == anime;
    if kept {
        kept_genres(&mut sql, libs, &kinds, &f.copies);
    } else if single {
        sql.push(
            "SELECT id,min(label) AS label,
                sum(CASE WHEN shown IS NULL THEN count ELSE 1 END)::bigint AS count FROM (",
        );
    }
    if !kept {
        sql.push("SELECT ");
        sql.push(id)
            .push(" AS id,min(")
            .push(label)
            .push(") AS label,");
        // Copies of one title count once, as the lists show them.
        let (mut copies, mut shown) = f.copies.pairs();
        if single {
            // One row for each item (and genre or codec, which no item lists twice), so only copies and the titles in their place
            // need a comparison. The rest are counted as they come.
            let titles: std::collections::BTreeSet<Uuid> = shown.iter().copied().collect();
            copies.extend(&titles);
            shown.extend(&titles);
            sql.push("copy.shown,count(*)");
        } else {
            sql.push("count(DISTINCT coalesce(copy.shown,b.id))");
        }
        sql.push(" AS count FROM entities b")
            .push(join)
            .push(" LEFT JOIN unnest(")
            .push_bind(copies)
            .push("::uuid[],")
            .push_bind(shown)
            .push("::uuid[]) AS copy(id,shown) ON copy.id=b.id");
        scope(&mut sql, libs, &kinds, &f.copies);
        sql.push(" AND ")
            .push(id)
            .push(" IS NOT NULL AND ")
            .push(label)
            .push(" IS NOT NULL");
        if matches!(field, FacetField::ContentRating) {
            // Few items have one. Start from those.
            sql.push(" AND ").push(HAS_CONTENT_RATING);
        }
        if let Some(role) = role {
            sql.push(" AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id());
        }
        if single {
            // Counting distinct titles directly would sort every item first.
            sql.push(" GROUP BY 1,copy.shown) parts GROUP BY id) facet_counts");
        } else {
            sql.push(" GROUP BY 1) facet_counts");
        }
    }
    if !f.q.trim().is_empty() {
        sql.push(" WHERE strpos(");
        fold_sql(&mut sql, "label");
        sql.push(",heya_search_fold(").push_bind(&f.q).push("))>0");
    }
    sql.push(" ORDER BY ");
    let years = matches!(field, FacetField::Year | FacetField::Decade);
    // People are listed by their number of titles either way.
    if by_count || role.is_some() {
        sql.push("count DESC,");
    }
    if years {
        sql.push("id::int DESC,");
    }
    fold_sql(&mut sql, "label");
    sql.push(" COLLATE \"C\",label,id LIMIT ")
        .push_bind(i64::from(limit + 1))
        .push(" OFFSET ")
        .push_bind(i64::from(f.offset));
    let mut tx = pool.begin().await?;
    if !kept && matches!(field, FacetField::Genre) && kinds == ["track"] {
        // The planner expects a third of the genre rows and leaves the workers idle.
        sqlx::raw_sql(
            "SET LOCAL parallel_setup_cost=0; SET LOCAL parallel_tuple_cost=0.01;
             SET LOCAL min_parallel_index_scan_size=0",
        )
        .execute(&mut *tx)
        .await?;
    }
    let counted: Vec<Counted> = sql.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let total = counted.first().map(|row| row.total);
    let mut values: Vec<FacetValue> = counted.into_iter().map(|row| row.value).collect();
    let next_offset = (values.len() > limit as usize).then_some(f.offset + limit);
    values.truncate(limit as usize);
    Ok(FacetPage {
        values,
        next_offset,
        total,
        ..FacetPage::default()
    })
}

/// The catalog kinds behind the kinds of a browse request.
pub(super) fn entity_kinds(kinds: &[&str]) -> Vec<String> {
    kinds
        .iter()
        .map(|kind| match *kind {
            "tv" | "anime" => "series".to_owned(),
            kind => kind.to_owned(),
        })
        .collect()
}

/// The genre facet from `genre_counts`: id, label and count of each.
pub(super) fn kept_genres(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
) {
    sql.push(
        "SELECT id,id AS label,sum(n)::bigint AS count FROM (
            SELECT genre AS id,items AS n FROM genre_counts WHERE library_id=ANY(",
    )
    .push_bind(libs.to_vec())
    .push(") AND kind=ANY(")
    .push_bind(entity_kinds(kinds))
    .push(")");
    // Copies of one title count once: take off all but one of each.
    let (mut ids, mut shown) = copies.pairs();
    if !ids.is_empty() {
        let titles: std::collections::BTreeSet<Uuid> = shown.iter().copied().collect();
        ids.extend(&titles);
        shown.extend(&titles);
        sql.push(
            " UNION ALL SELECT v.value,count(DISTINCT copy.shown)-count(*) FROM unnest(",
        )
        .push_bind(ids)
        .push("::uuid[],")
        .push_bind(shown)
        .push(
            "::uuid[]) AS copy(id,shown) JOIN entities b ON b.id=copy.id
             JOIN entities_details v ON v.entity_id=b.id AND v.key='genre' AND octet_length(v.value)<=2500",
        );
        scope(sql, libs, kinds, copies);
        sql.push(" GROUP BY v.value");
    }
    sql.push(") parts GROUP BY id HAVING sum(n)>0) facet_counts");
}

// The partial indexes in 0002 identify the few streams that can contribute a
// flag. Resolve those once, then use membership for both counts and filtering.
// Only the title key can sit on a stream of another kind, so titles come from
// the audio streams.
pub(super) fn media_flags(sql: &mut QueryBuilder<Postgres>, libs: &[Uuid], atmos_only: bool) {
    sql.push(
        concat!(
            "media_evidence AS MATERIALIZED (
            SELECT file_id,
                CASE key WHEN 'probe_stream_hdr10plus' THEN 'hdr10_plus'
                         WHEN 'probe_stream_profile' THEN 'atmos'
                         ELSE 'dolby_vision' END AS flag
            FROM library_files_details
            WHERE (key='probe_stream_dv_profile'
               OR (key='probe_stream_codec_tag_string' AND value IN ",
            crate::library::probe::dolby_vision_tags!(),
            ")
               OR (key='probe_stream_hdr10plus' AND value='true')
               OR (key IN ('probe_stream_profile','probe_stream_tag_title') AND value ILIKE '%atmos%'))
              AND key<>'probe_stream_tag_title'
            UNION
            SELECT file_id,'atmos' FROM file_streams
            WHERE source='embedded' AND kind='audio' AND title ILIKE '%atmos%'
        ), media_flags AS MATERIALIZED (
            SELECT h.flag, unnest(CASE
                WHEN e.kind='episode' AND p.available THEN ARRAY[e.id,p.id,p.parent_id]
                WHEN e.kind='season' AND NOT EXISTS (
                    SELECT FROM entities child WHERE child.parent_id=e.id AND child.available
                ) THEN ARRAY[e.id,e.parent_id]
                ELSE ARRAY[e.id] END) AS entity_id
            FROM media_evidence h
            -- One file at a time: the planner expected many and read every link.
            CROSS JOIN LATERAL (SELECT m.entity_id FROM library_files f
                JOIN entity_files m ON m.file_id=f.id
                WHERE f.id=h.file_id AND f.status='ok' AND f.library_id=ANY("
        ),
    )
    .push_bind(libs)
    .push(
        ") OFFSET 0) m
            JOIN entities e ON e.id=m.entity_id AND e.available
            LEFT JOIN entities p ON p.id=e.parent_id AND p.kind='season'",
    )
    .push(if atmos_only {
        " WHERE h.flag='atmos')"
    } else {
        ")"
    });
}

pub(super) const UNWATCHED: &str = "h.state IS NULL AND b.kind IN ('movie','series','season','episode','book','audiobook','track')";
pub(super) const QUICK_FILTERS: &[(&str, &str)] = &[
    ("unwatched", UNWATCHED),
    ("in_progress", "h.state='in_progress'"),
    ("watched", "h.state='watched'"),
    ("uhd", "b.uhd"),
    ("hdr", "b.hdr"),
    (
        "dolby_vision",
        "b.id IN (SELECT entity_id FROM media_flags WHERE flag='dolby_vision')",
    ),
    (
        "hdr10_plus",
        "b.id IN (SELECT entity_id FROM media_flags WHERE flag='hdr10_plus')",
    ),
    (
        "atmos",
        "b.id IN (SELECT entity_id FROM media_flags WHERE flag='atmos')",
    ),
    (
        "unmatched",
        "b.id IN (SELECT entity_id FROM entity_metadata
         WHERE match_state IN ('needs_review','no_match'))",
    ),
    ("duplicates", "b.several_files"),
];
pub(super) const SORT_FIELDS: &[(&str, &str)] = &[
    ("title", "b.sort_title"),
    ("year", YEAR),
    ("release", "b.release_date"),
    ("rating", "b.rating"),
    ("critic_rating", "b.critic_rating"),
    ("audience_rating", "b.audience_rating"),
    ("content_rating", "certification.value"),
    ("duration", "b.duration_ms"),
    ("progress", "h.progress"),
    ("added", "b.added_at"),
    ("viewed", "h.viewed"),
    ("resolution", "video.height"),
    ("bitrate", BITRATE),
];
#[derive(Deserialize, Serialize, JsonSchema)]
pub(super) struct Letter {
    pub(super) letter: String,
    pub(super) offset: i64,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct FilterCount {
    pub(super) id: String,
    pub(super) count: i64,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct LibraryType {
    pub(super) id: String,
    pub(super) label: String,
}

#[derive(Clone, Deserialize, Serialize, JsonSchema)]
pub(super) struct LibraryOptions {
    pub(super) filters: Vec<FilterCount>,
    pub(super) fields: Vec<String>,
    pub(super) sorts: Vec<String>,
    pub(super) types: Vec<LibraryType>,
}

#[derive(sqlx::FromRow)]
pub(super) struct LibraryAvailability {
    pub(super) kinds: Vec<String>,
    pub(super) counts: Vec<i64>,
    pub(super) fields: Vec<String>,
    pub(super) sorts: Vec<String>,
    pub(super) genres: Vec<String>,
}

/// How many of these songs the account has played, and with a known time. The
/// history of a listener is long, so read it once and not for each question.
fn songs_played(
    sql: &mut QueryBuilder<Postgres>,
    user: Uuid,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
) {
    sql.push("WITH viewer AS (SELECT ").push_bind(user).push(
        "::uuid account_id),
        songs AS (SELECT count(*) AS played,count(coalesce(p.last_played_at,p.updated_at)) AS dated FROM ",
    );
    if kinds.contains(&"track") {
        sql.push("entity_progress p JOIN entities b ON b.id=p.entity_id");
        scope(sql, libs, &["track"], copies);
        sql.push(crate::rights::age_open!("b", "(SELECT account_id FROM viewer)"))
            .push(" AND p.account_id=(SELECT account_id FROM viewer) AND p.of_song AND (p.finished OR p.play_count>0 OR p.reading_progression>0)");
    } else {
        sql.push("(SELECT NULL::timestamptz AS last_played_at,NULL::timestamptz AS updated_at WHERE false) p");
    }
    sql.push(")");
}

pub(super) async fn library_options(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    kinds: &[&str],
    copies: &copies::Copies,
) -> Result<(LibraryOptions, Vec<String>), ApiError> {
    let mut sql = QueryBuilder::new("");
    // Songs, albums and artists have no credits, picture, studio or network.
    let music = kinds
        .iter()
        .all(|kind| matches!(*kind, "track" | "album" | "artist"));
    if music {
        songs_played(&mut sql, user, libs, kinds, copies);
    } else {
        start_history(&mut sql, user, libs, kinds);
    }
    sql.push(", ");
    // Only songs hold files in music, and Atmos is all they can have of these.
    media_flags(&mut sql, libs, music);
    // Each question has a query of its own. A count starts from the few items
    // that can match, and whether there is any item stops at the first.
    sql.push(
        ", kinds AS (SELECT array_agg(kind) AS found FROM (SELECT NULL::text AS kind WHERE false",
    );
    for kind in kinds {
        sql.push(" UNION ALL SELECT ")
            .push_bind(*kind)
            .push(" WHERE EXISTS(SELECT FROM entities b");
        scope(&mut sql, libs, &[*kind], copies);
        sql.push(")");
    }
    // Asked once, for the filters and for the sorts. Start from the rated
    // titles: asked of each title, a library without any rating compared every
    // song with every rating.
    sql.push(") k), has_rating AS (SELECT EXISTS(SELECT FROM (")
        .push(crate::metadata::RATED_IDS)
        .push(") rated ")
        .push(title_of!("rated"));
    scope(&mut sql, libs, kinds, copies);
    sql.push(
        ") AS found)
        SELECT coalesce(kinds.found,'{}') kinds, ARRAY[",
    );
    for (at, (id, condition)) in QUICK_FILTERS.iter().enumerate() {
        if at > 0 {
            sql.push(",");
        }
        let from = match *id {
            // A song has no place in it, so none is in progress.
            "unwatched" | "in_progress" | "uhd" | "hdr" | "dolby_vision" | "hdr10_plus"
                if music =>
            {
                sql.push("0::bigint");
                continue;
            }
            "watched" if music => {
                sql.push("(SELECT played FROM songs)");
                continue;
            }
            "atmos" if music && !kinds.contains(&"track") => {
                sql.push("0::bigint");
                continue;
            }
            "unwatched" => "entities b LEFT JOIN history h ON h.item_id=b.id",
            "in_progress" | "watched" => "history h JOIN entities b ON b.id=h.item_id",
            "unmatched" => {
                sql.push(
                    // Look up the few that wait, instead of reading every title.
                    "(SELECT count(*) FROM (SELECT entity_id FROM entity_metadata
                        WHERE match_state IN ('needs_review','no_match') AND kind=ANY(",
                )
                .push_bind(entity_kinds(kinds))
                .push(") OFFSET 0) m ");
                sql.push(title_of!("m"));
                scope(&mut sql, libs, kinds, copies);
                sql.push(")");
                continue;
            }
            _ => "entities b",
        };
        sql.push("(SELECT count(*) FROM ").push(from);
        scope(&mut sql, libs, kinds, copies);
        sql.push(" AND (").push(*condition).push("))");
    }
    sql.push("]::bigint[] counts, array_remove(ARRAY[");
    let any = |sql: &mut QueryBuilder<Postgres>, id: &'static str, from: &str, condition: &str| {
        if condition == HAS_CONTENT_RATING {
            sql.push("CASE WHEN (SELECT found FROM has_rating");
        } else {
            sql.push("CASE WHEN EXISTS(SELECT FROM ").push(from);
            scope(sql, libs, kinds, copies);
            sql.push(" AND (").push(condition).push(")");
        }
        sql.push(") THEN ").push_bind(id).push(" END,");
    };
    for (id, condition) in FIELD_AVAILABILITY {
        // The list of genres below answers this one.
        if *id == "genre" {
            continue;
        }
        if music
            && matches!(
                *id,
                "country" | "studio" | "network" | "status" | "collection"
            )
        {
            continue;
        }
        any(&mut sql, id, "entities b", condition);
    }
    if !music {
        for role in CREDIT_ROLES {
            sql.push("CASE WHEN EXISTS(SELECT FROM entities b JOIN credits c ON c.entity_id=b.id");
            scope(&mut sql, libs, kinds, copies);
            sql.push(" AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id())
                .push(") THEN ")
                .push_bind(role.id())
                .push(" END,");
        }
    }
    sql.push("NULL],NULL) fields, array_remove(ARRAY[");
    for (id, expression) in SORT_FIELDS {
        match *id {
            "resolution" | "bitrate" => {
                // Music has no picture, and a list of songs has no order by bitrate.
                if music {
                    continue;
                }
                sql.push("CASE WHEN (SELECT ");
                let sources = if *id == "resolution" {
                    concat!(
                        embedded_video!(),
                        " WHERE picture.file_id IS NULL AND s.height IS NOT NULL"
                    )
                } else {
                    container_bitrate!()
                };
                stream_sort_option(&mut sql, libs, kinds, sources, "found", copies);
                sql.push(") THEN ").push_bind(*id).push(" END,");
            }
            "progress" | "viewed" if music => {
                sql.push("CASE WHEN (SELECT ")
                    .push(if *id == "viewed" { "dated" } else { "played" })
                    .push(" FROM songs)>0 THEN ")
                    .push_bind(*id)
                    .push(" END,");
            }
            "year" => any(&mut sql, id, "entities b", HAS_YEAR),
            "content_rating" => any(&mut sql, id, "entities b", HAS_CONTENT_RATING),
            _ => {
                let from = if expression.starts_with("h.") {
                    "history h JOIN entities b ON b.id=h.item_id"
                } else {
                    "entities b"
                };
                any(&mut sql, id, from, &format!("{expression} IS NOT NULL"));
            }
        }
    }
    sql.push("CASE WHEN kinds.found IS NOT NULL THEN 'random' END],NULL) sorts, ");
    let kept = !copies.age_limited() && kinds.contains(&"tv") == kinds.contains(&"anime");
    if kept {
        sql.push("ARRAY(SELECT genre FROM genre_counts WHERE library_id=ANY(")
            .push_bind(libs.to_vec())
            .push(") AND kind=ANY(")
            .push_bind(entity_kinds(kinds))
            .push(
                ") GROUP BY genre HAVING sum(items)>0 ORDER BY genre LIMIT 100) genres FROM kinds",
            );
    } else if music {
        // Music shares few genres. Step from one name to the next in the index,
        // instead of reading the genres of every song or album.
        let step = |sql: &mut QueryBuilder<Postgres>, after: &str| {
            sql.push("SELECT g.value FROM entities_details g JOIN entities b ON b.id=g.entity_id");
            scope(sql, libs, kinds, copies);
            sql.push(" AND g.key='genre' AND g.key IN ('genre','tmdb','imdb') AND octet_length(g.value)<=2500")
                .push(after)
                .push(" ORDER BY g.value LIMIT 1");
        };
        sql.push("ARRAY(WITH RECURSIVE names AS ((");
        step(&mut sql, "");
        sql.push(") UNION ALL SELECT (");
        step(&mut sql, " AND g.value>names.value");
        sql.push(
            ") FROM names WHERE names.value IS NOT NULL)
              SELECT value FROM names WHERE value IS NOT NULL LIMIT 100) genres FROM kinds",
        );
    } else {
        sql.push(
            "ARRAY(SELECT DISTINCT value FROM (SELECT g.value FROM entities b
              JOIN entities_details g ON g.entity_id=b.id AND g.key='genre' AND octet_length(g.value)<=2500",
        );
        scope(&mut sql, libs, kinds, copies);
        // Video has few genres. Start from its titles.
        sql.push(" OFFSET 0) g ORDER BY value LIMIT 100) genres FROM kinds");
    }
    // A generic plan over many filter expressions can spend more time compiling
    // LLVM code than reading the catalog. Keep the setting local to this query.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    let LibraryAvailability {
        kinds: present,
        counts,
        fields,
        mut sorts,
        genres,
    } = sql.build_query_as().fetch_one(&mut *tx).await?;
    tx.commit().await?;
    let mut fields = fields;
    if !genres.is_empty() {
        fields.insert(0, "genre".into());
    }
    // A library with video heights has probed streams to filter on.
    if kinds
        .iter()
        .all(|kind| matches!(*kind, "movie" | "tv" | "anime"))
        && sorts.iter().any(|sort| sort == "resolution")
    {
        fields.extend(
            [
                "resolution",
                "hdr",
                "video_codec",
                "audio_codec",
                "audio_language",
                "subtitle_language",
            ]
            .map(String::from),
        );
    }
    if present
        .iter()
        .any(|k| matches!(k.as_str(), "track" | "artist" | "album"))
    {
        sorts.push("plays".into());
        if music {
            fields.extend(["audio_codec", "played"].map(String::from));
        }
    }
    let filters = QUICK_FILTERS
        .iter()
        .zip(counts)
        .filter(|(_, count)| *count > 0)
        .map(|((id, _), count)| FilterCount {
            id: (*id).into(),
            count,
        })
        .collect();
    let types = [
        "movies",
        "shows",
        "artists",
        "albums",
        "songs",
        "books",
        "audiobooks",
    ]
    .into_iter()
    .filter_map(|id| {
        let (kinds, label) = row_type(id)?;
        (!present.is_empty() && present.iter().all(|kind| kinds.contains(&kind.as_str()))).then(
            || LibraryType {
                id: id.into(),
                label: label.into(),
            },
        )
    })
    .collect();
    Ok((
        LibraryOptions {
            filters,
            fields,
            sorts,
            types,
        },
        genres,
    ))
}

pub(super) fn stream_sort_option(
    sql: &mut QueryBuilder<Postgres>,
    libs: &[Uuid],
    kinds: &[&str],
    match_sources: &str,
    alias: &str,
    copies: &copies::Copies,
) {
    sql.push("EXISTS(SELECT FROM entities b");
    scope(sql, libs, kinds, copies);
    sql.push(" AND EXISTS(SELECT")
        .push(available_sources!())
        .push(match_sources)
        .push(")) AS ")
        .push(alias);
}

pub(super) fn library_filters(
    sql: &mut QueryBuilder<Postgres>,
    f: &Browse,
    quick: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(condition) = quick {
        sql.push(" AND (").push(condition).push(")");
    }
    if let Some(year) = f.year {
        sql.push(" AND b.year=").push_bind(year);
    }
    if let Some(decade) = f.decade {
        sql.push(" AND b.year=ANY(")
            .push_bind(decade_years(&[decade]))
            .push(")");
    }
    if let Some(value) = f.content_rating.as_deref() {
        if value.is_empty() || value.len() > 256 {
            return Err(invalid());
        }
        sql.push(" AND certification.value=")
            .push_bind(value.to_owned());
    }
    if let Some(value) = &f.collection {
        if value.is_empty() || value.len() > 2500 {
            return Err(invalid());
        }
        sql.push(
            " AND EXISTS(SELECT FROM list_items m JOIN lists l ON l.id=m.list_id
                WHERE m.entity_id=b.id AND l.type='collection' AND ",
        )
        .push(COLLECTION_KEY)
        .push("=")
        .push_bind(value.to_owned())
        .push(")");
    }
    for (key, value) in [
        ("genre", &f.genre),
        ("country", &f.country),
        ("studio", &f.studio),
    ] {
        if let Some(value) = value {
            if value.is_empty() || value.len() > 256 {
                return Err(invalid());
            }
            if key == "genre" && f.group.as_deref() == Some("songs") {
                song_genre_filter(sql, std::slice::from_ref(value));
            } else {
                detail_filter(sql, key, value);
            }
        }
    }
    if let Some(value) = &f.keyword {
        if value.is_empty() || value.len() > 256 {
            return Err(invalid());
        }
        keyword_filter(sql, value);
    }
    match (f.person.as_deref(), f.role) {
        (Some(person), Some(role)) => {
            let id = Uuid::parse_str(person).map_err(|_| invalid())?;
            sql.push(" AND EXISTS (SELECT FROM credits c WHERE c.entity_id=b.id AND c.person_id=")
                .push_bind(id)
                .push(" AND ")
                .push(CREDIT_ROLE)
                .push("=")
                .push_bind(role.id())
                .push(")");
        }
        (None, None) => {}
        _ => return Err(invalid()),
    }
    if let Some(id) = f.id {
        parent_filter(sql, f.copies.members(id));
    }
    sound_filters(sql, f);
    Ok(())
}
