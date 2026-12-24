//! The moods of a song's sound and the tempo in its tags. Smart rules, song
//! filters and the browse facets share these conditions.
use super::*;
use crate::kept::Kept;
use crate::sonic::VERSION;

/// Mood IDs and labels, in the order a page offers them. A label mix takes the
/// same IDs, except for instrumental.
const MOODS: &[(&str, &str)] = &[
    ("relaxed", "Relaxed"),
    ("happy", "Happy"),
    ("sad", "Melancholy"),
    ("aggressive", "Aggressive"),
    ("party", "Party"),
    ("acoustic", "Acoustic"),
    ("electronic", "Electronic"),
    ("instrumental", "Instrumental"),
];
/// The classifier score from which a mood applies, as in text search.
const SCORE: f32 = 0.5;
/// Tagged tempos outside this range are placeholders such as 0.
const SLOWEST: i32 = 30;
const FASTEST: i32 = 300;
/// Bounds, both included, and label of each tempo band.
const TEMPOS: &[(i32, i32, &str)] = &[
    (SLOWEST, 99, "Under 100 BPM"),
    (100, 119, "100–119 BPM"),
    (120, 139, "120–139 BPM"),
    (140, 159, "140–159 BPM"),
    (160, FASTEST, "160 BPM and over"),
];
/// The whole BPM in a file's tags. The tempo that analysis estimates is often
/// half or two thirds of the real one, so it takes no part.
const BPM: &str =
    "round(CASE WHEN d.value ~ '^ *[0-9]{1,3}([.][0-9]+)? *$' THEN d.value::numeric END)";

pub(super) fn is_mood(id: &str) -> bool {
    MOODS.iter().any(|(mood, _)| *mood == id)
}

/// The classifier tag behind a mood, and whether a low score means the mood.
fn tag(mood: &str) -> (String, bool) {
    if mood == "instrumental" {
        ("voice".into(), true)
    } else {
        (format!("mood_{mood}"), false)
    }
}

/// A condition that holds when the song `b` has the mood.
pub(super) fn mood_condition(sql: &mut QueryBuilder<Postgres>, mood: &str) {
    let (name, below) = tag(mood);
    sql.push(
        "EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id AND f.status='ok'
            JOIN sonic_analysis p ON p.file_id=f.id AND p.model_version=",
    )
    .push_bind(VERSION)
    .push(" CROSS JOIN LATERAL unnest(p.tags,p.tag_scores) v(name,score) WHERE s.entity_id=b.id AND v.name=")
    .push_bind(name)
    .push(" AND (v.score<")
    .push_bind(SCORE)
    .push(")=")
    .push_bind(below)
    .push(")");
}

/// A condition that holds when the tags of the song `b` give a tempo in the range.
pub(super) fn tempo_condition(
    sql: &mut QueryBuilder<Postgres>,
    from: Option<i32>,
    to: Option<i32>,
) {
    sql.push(
        "EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id AND f.status='ok'
            JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_music_tag_bpm' AND d.ordinal=0
            WHERE s.entity_id=b.id AND ",
    )
    .push(BPM)
    .push(" BETWEEN ")
    .push_bind(from.unwrap_or(SLOWEST).max(SLOWEST))
    .push(" AND ")
    .push_bind(to.unwrap_or(FASTEST).min(FASTEST))
    .push(")");
}

/// The shown songs that have the mood or tempo of a rule. A copy that is not
/// shown counts for the one that is, as in the song filters.
pub(super) async fn songs(
    pool: &PgPool,
    libs: &[Uuid],
    copies: &copies::Copies,
    mood: Option<&str>,
    from: Option<i32>,
    to: Option<i32>,
) -> sqlx::Result<Vec<Uuid>> {
    let mut sql = QueryBuilder::new(
        "SELECT b.id FROM entities b WHERE b.available AND b.kind='track' AND b.library_id=ANY(",
    );
    sql.push_bind(libs).push(") AND ");
    match mood {
        Some(mood) => mood_condition(&mut sql, mood),
        None => tempo_condition(&mut sql, from, to),
    }
    let mut ids: Vec<Uuid> = sql.build_query_scalar().fetch_all(pool).await?;
    copies.unique(&mut ids);
    Ok(ids)
}

/// The account, its libraries, and tempo or mood.
type Asked = (Uuid, Vec<Uuid>, bool);
type Counts = Vec<(Option<String>, i64)>;

/// The moods or tempo bands of the songs a smart list can pick, with how many
/// songs each holds. Empty values are left out.
pub(super) async fn facets(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    tempo: bool,
    f: &Browse,
) -> Result<FacetPage, ApiError> {
    let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
    // The shown songs, then the files of every copy of each.
    let mut sql = QueryBuilder::new(
        "WITH songs AS MATERIALIZED (SELECT b.id FROM entities b
            WHERE b.available AND b.kind='track' AND b.library_id=ANY(",
    );
    let (copies, shown) = f.copies.pairs();
    sql.push_bind(libs)
        .push(") AND b.id NOT IN (SELECT unnest(")
        .push_bind(f.copies.hidden())
        .push(")) AND b.id<>ALL(")
        .push_bind(shunned)
        .push(
            ") AND EXISTS (SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
                WHERE s.entity_id=b.id AND f.status='ok')
            AND NOT EXISTS (SELECT FROM lists l JOIN list_items m ON m.list_id=l.id
                WHERE m.entity_id=b.id AND l.type='disliked' AND l.account_id=",
        )
        .push_bind(user)
        .push(
            ")), files AS MATERIALIZED (
                -- Start from the measured files. They can be few among all songs.
                SELECT coalesce(c.shown,s.entity_id) AS id,s.file_id FROM entity_files s
                JOIN library_files f ON f.id=s.file_id AND f.status='ok'
                JOIN entities e ON e.id=s.entity_id AND e.kind='track' AND e.available
                LEFT JOIN unnest(",
        )
        .push_bind(copies)
        .push("::uuid[],")
        .push_bind(shown)
        .push("::uuid[]) c(copy,shown) ON c.copy=s.entity_id WHERE s.file_id IN (");
    if tempo {
        sql.push(
            "SELECT file_id FROM library_files_details
                WHERE key='probe_music_tag_bpm' AND ordinal=0",
        );
    } else {
        sql.push("SELECT file_id FROM sonic_analysis WHERE tags IS NOT NULL AND model_version=")
            .push_bind(VERSION);
    }
    sql.push(
        ") AND coalesce(c.shown,s.entity_id) IN (SELECT id FROM songs)), found AS MATERIALIZED (",
    );
    let mut values = Vec::new();
    if tempo {
        sql.push("SELECT files.id,").push(BPM).push(
            " AS value FROM files JOIN library_files_details d ON d.file_id=files.file_id
                    AND d.key='probe_music_tag_bpm' AND d.ordinal=0",
        );
        let (mut from, mut to) = (Vec::new(), Vec::new());
        for &(low, high, label) in TEMPOS {
            values.push((format!("{low}-{high}"), label));
            from.push(low);
            to.push(high);
        }
        sql.push("), counted AS (SELECT band.id,count(DISTINCT found.id) AS count FROM found JOIN unnest(")
            .push_bind(values.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>())
            .push("::text[],")
            .push_bind(from)
            .push("::int[],")
            .push_bind(to)
            .push(
                "::int[]) AS band(id,low,high) ON found.value BETWEEN band.low AND band.high
                    GROUP BY band.id), measured AS (SELECT count(DISTINCT id) AS count FROM found
                    WHERE value BETWEEN ",
            )
            .push_bind(SLOWEST)
            .push(" AND ")
            .push_bind(FASTEST)
            .push(")");
    } else {
        sql.push(
            "SELECT files.id,v.name,v.score FROM files JOIN sonic_analysis p
                ON p.file_id=files.file_id AND p.model_version=",
        )
        .push_bind(VERSION)
        .push(" CROSS JOIN LATERAL unnest(p.tags,p.tag_scores) v(name,score)");
        let (mut names, mut below) = (Vec::new(), Vec::new());
        for &(id, label) in MOODS {
            let (name, low) = tag(id);
            values.push((id.to_owned(), label));
            names.push(name);
            below.push(low);
        }
        sql.push("), counted AS (SELECT mood.id,count(DISTINCT found.id) AS count FROM found JOIN unnest(")
            .push_bind(values.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>())
            .push("::text[],")
            .push_bind(names)
            .push("::text[],")
            .push_bind(below)
            .push("::boolean[]) AS mood(id,name,below) ON found.name=mood.name AND (found.score<")
            .push_bind(SCORE)
            .push(
                ")=mood.below GROUP BY mood.id), measured AS
                    (SELECT count(DISTINCT id) AS count FROM found)",
            );
    }
    // An empty ID carries the two totals of the whole answer.
    sql.push(
        " SELECT id,count FROM counted
            UNION ALL SELECT '',count FROM measured
            UNION ALL SELECT NULL,count(*) FROM songs",
    );
    static KEPT: LazyLock<Kept<Asked, Counts>> = LazyLock::new(Default::default);
    let mut granted = libs.to_vec();
    granted.sort_unstable();
    let key = (user, granted, tempo);
    let reader = pool.clone();
    let rows = KEPT
        .get(
            key,
            async move { sql.build_query_as().fetch_all(&reader).await },
        )
        .await?;
    let count = |wanted: Option<&str>| {
        rows.iter()
            .find(|(id, _)| id.as_deref() == wanted)
            .map(|(_, count)| *count)
    };
    Ok(FacetPage {
        values: values
            .into_iter()
            .filter_map(|(id, label)| {
                count(Some(&id)).map(|count| FacetValue {
                    label: label.to_owned(),
                    count,
                    id,
                })
            })
            .collect(),
        next_offset: None,
        songs: count(None),
        measured: count(Some("")),
    })
}
