//! The moods of a song's sound and its tempo. Smart rules, song
//! filters and the browse facets share these conditions.
use super::*;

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
/// Tempos outside this range are placeholders such as 0.
const SLOWEST: i32 = 30;
const FASTEST: i32 = 300;
/// The files with a tempo to rely on: that of steady beats, and without them the
/// whole BPM of the tags. The tempo that the music analysis estimates is often
/// half or two thirds of the real one, so it takes no part.
const TIMED: &str = "(SELECT file_id,round(tempo_bpm)::int AS bpm FROM file_mix
        WHERE has_beats AND (start_beat_ms IS NOT NULL OR end_beat_ms IS NOT NULL)
    UNION ALL SELECT w.file_id,w.bpm::int FROM file_tempo w
        WHERE NOT EXISTS (SELECT FROM file_mix b WHERE b.has_beats AND b.file_id=w.file_id
            AND (b.start_beat_ms IS NOT NULL OR b.end_beat_ms IS NOT NULL)))";
/// Bounds, both included, and label of each tempo band.
const TEMPOS: &[(i32, i32, &str)] = &[
    (SLOWEST, 99, "Under 100 BPM"),
    (100, 119, "100–119 BPM"),
    (120, 139, "120–139 BPM"),
    (140, 159, "140–159 BPM"),
    (160, FASTEST, "160 BPM and over"),
];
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
            JOIN sonic_analysis p ON p.file_id=f.id
            CROSS JOIN LATERAL unnest(p.tags,p.tag_scores) v(name,score) WHERE s.entity_id=b.id AND v.name=",
    )
    .push_bind(name)
    .push(" AND (v.score<")
    .push_bind(SCORE)
    .push(")=")
    .push_bind(below)
    .push(")");
}

/// A condition that holds when the song `b` has a tempo in the range.
pub(super) fn tempo_condition(
    sql: &mut QueryBuilder<Postgres>,
    from: Option<i32>,
    to: Option<i32>,
) {
    // Read the short list of unavailable files once. Without OFFSET 0 the planner
    // can look up the status of every file in the tempo range.
    sql.push("b.id IN (SELECT s.entity_id FROM ")
        .push(TIMED)
        .push(
            " t JOIN entity_files s ON s.file_id=t.file_id
            WHERE NOT EXISTS (
                SELECT FROM (SELECT id FROM library_files WHERE status<>'ok' OFFSET 0) bad
                WHERE bad.id=s.file_id)
                AND t.bpm BETWEEN ",
        )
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
    // Start from the measured files. They can be few among all songs.
    let (copies, shown) = f.copies.pairs();
    let mut sql = QueryBuilder::new(
        "WITH files AS MATERIALIZED (SELECT coalesce(c.shown,s.entity_id) AS id,",
    );
    // The files with a tempo are few among all, and the count starts from them.
    // For the tempo, what is broken or gone is asked of the small indexes that
    // hold just that, so that no file and no song is read for each.
    if tempo {
        sql.push("t.bpm FROM ").push(TIMED);
    }
    sql.push(if tempo {
        " t JOIN entity_files s ON s.file_id=t.file_id
            JOIN entities e ON e.id=s.entity_id AND e.kind='track'"
    } else {
        "s.file_id FROM entity_files s
            JOIN library_files f ON f.id=s.file_id AND f.status='ok'
            JOIN entities e ON e.id=s.entity_id AND e.kind='track' AND e.available"
    })
    // The library of a file's row is that of its song.
    .push(" AND s.library_id=ANY(");
    sql.push_bind(libs)
        .push(") LEFT JOIN unnest(")
        .push_bind(copies)
        .push("::uuid[],")
        .push_bind(shown)
        .push("::uuid[]) c(copy,shown) ON c.copy=s.entity_id WHERE ");
    if tempo {
        sql.push(
            "NOT EXISTS (SELECT FROM library_files f WHERE f.id=s.file_id AND f.status<>'ok')
                AND NOT EXISTS (SELECT FROM entities u WHERE u.id=s.entity_id
                    AND u.kind='track' AND NOT u.available) AND ",
        );
    } else {
        sql.push(
            "s.file_id IN (SELECT file_id FROM sonic_analysis
                WHERE tags IS NOT NULL) AND ",
        );
    }
    sql.push(
        "coalesce(c.shown,s.entity_id) NOT IN (SELECT entity_id FROM (
                SELECT m.entity_id FROM lists l JOIN list_items m ON l.origin='saved' AND m.origin='saved' AND m.list_id=l.id
                WHERE l.type='disliked' AND l.account_id=",
    )
    .push_bind(user)
    .push(" UNION ALL SELECT unnest(")
    .push_bind(shunned)
    .push("::uuid[])) unwanted WHERE entity_id IS NOT NULL)), found AS MATERIALIZED (");
    let mut values = Vec::new();
    if tempo {
        sql.push("SELECT d.id,d.bpm AS value FROM files d");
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
                ON p.file_id=files.file_id
                CROSS JOIN LATERAL unnest(p.tags,p.tag_scores) v(name,score)",
        );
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
    // An empty ID carries the number of measured songs.
    sql.push(" SELECT id,count FROM counted UNION ALL SELECT '',count FROM measured");
    let mut tx = pool.begin().await?;
    if tempo {
        // Hundreds of thousands of files have tags. Read each table once.
        sqlx::query("SET LOCAL enable_nestloop = off")
            .execute(&mut *tx)
            .await?;
    }
    let (rows, totals): (Vec<(String, i64)>, _) = tokio::try_join!(
        sql.build_query_as().fetch_all(&mut *tx),
        catalog_totals(pool, libs, &f.copies)
    )?;
    tx.commit().await?;
    let songs = totals.iter().find(|(kind, _)| kind == "track");
    let count = |wanted: &str| {
        rows.iter()
            .find(|(id, _)| id == wanted)
            .map(|(_, count)| *count)
    };
    Ok(FacetPage {
        values: values
            .into_iter()
            .filter_map(|(id, label)| {
                count(&id).map(|count| FacetValue {
                    label: label.to_owned(),
                    count,
                    id,
                })
            })
            .collect(),
        next_offset: None,
        songs: Some(songs.map_or(0, |(_, count)| *count)),
        measured: count(""),
        ..FacetPage::default()
    })
}
