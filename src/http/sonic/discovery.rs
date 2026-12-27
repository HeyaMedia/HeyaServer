use std::collections::BTreeMap;

use sqlx::PgConnection;

use super::*;
use crate::http::say::Say;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct QueryText {
    text: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Matches {
    ids: Vec<Uuid>,
    reason: String,
    /// The parts of the reason, in its order, for other languages.
    reason_say: Vec<Say>,
    approximate: bool,
}

#[derive(Default)]
struct Features {
    styles: Vec<String>,
    tags: Vec<&'static str>,
    instrumental: bool,
    lower: Option<f32>,
    upper: Option<f32>,
    key: Option<String>,
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_music_query")
}

impl Features {
    fn parse(text: &str) -> Result<Self, ApiError> {
        if text.len() > 200 {
            return Err(invalid());
        }
        let text = text.to_lowercase().replace(['-', ',', '.', '/', '?'], " ");
        let words: Vec<_> = text.split_whitespace().collect();
        let mut filters = Self::default();
        let mut i = 0;
        while i < words.len() {
            let word = words[i];
            let next = words.get(i + 1).copied();
            let previous = i.checked_sub(1).map(|pos| words[pos]);
            i += 1;
            if matches!(next, Some("minor" | "major")) {
                let root = match word {
                    "db" => "c#",
                    "eb" => "d#",
                    "gb" => "f#",
                    "ab" => "g#",
                    "bb" => "a#",
                    "a" | "a#" | "b" | "c" | "c#" | "d" | "d#" | "e" | "f" | "f#" | "g" | "g#" => {
                        word
                    }
                    _ => "",
                };
                if !root.is_empty() {
                    filters.key = Some(format!("{root} {}", words[i]));
                    i += 1;
                    continue;
                }
            }
            if let Ok(bpm) = word.trim_end_matches("bpm").parse::<u16>() {
                if !(30..=300).contains(&bpm) {
                    return Err(invalid());
                }
                let bpm = f32::from(bpm);
                match previous {
                    Some("under" | "below" | "to") => filters.upper = Some(bpm),
                    Some("above" | "over" | "from" | "between") => filters.lower = Some(bpm),
                    Some("and") if filters.lower.is_some() => filters.upper = Some(bpm),
                    _ if next == Some("to") => filters.lower = Some(bpm),
                    _ => {
                        filters.lower = Some(bpm - 5.0);
                        filters.upper = Some(bpm + 5.0);
                    }
                }
                continue;
            }
            match word {
                "play" | "me" | "some" | "find" | "songs" | "tracks" | "music" | "the" | "of"
                | "in" | "key" | "with" | "and" | "a" | "at" | "bpm" | "around" | "about"
                | "below" | "under" | "above" | "over" | "from" | "to" | "between" | "please" => {}
                "without" | "no" if matches!(next, Some("vocals" | "voice" | "singing")) => {
                    filters.instrumental = true;
                    i += 1;
                }
                "slow" => filters.upper = Some(90.0),
                "fast" => filters.lower = Some(125.0),
                "minor" | "major" => filters.key = Some(word.to_owned()),
                "relaxed" | "relaxing" | "calm" | "chill" | "mellow" => {
                    filters.tags.push("mood_relaxed")
                }
                "happy" | "upbeat" | "cheerful" => filters.tags.push("mood_happy"),
                "sad" | "melancholy" => filters.tags.push("mood_sad"),
                "aggressive" | "intense" => filters.tags.push("mood_aggressive"),
                "acoustic" => filters.tags.push("mood_acoustic"),
                "electronic" => filters.tags.push("mood_electronic"),
                "party" => filters.tags.push("mood_party"),
                "danceable" => filters.tags.push("danceability"),
                "instrumental" | "instrumentals" => filters.instrumental = true,
                "vocals" | "vocal" | "voice" | "singing" => filters.tags.push("voice"),
                _ => filters.styles.push(word.to_owned()),
            }
        }
        if filters.terms().is_empty()
            || filters
                .lower
                .zip(filters.upper)
                .is_some_and(|(lo, hi)| lo > hi)
        {
            return Err(invalid());
        }
        Ok(filters)
    }

    // A named Discogs style remains a filter. Other words describe the sound
    // and must not be required to appear verbatim in a classifier label.
    fn named_styles(&self) -> Vec<&str> {
        static LABELS: std::sync::LazyLock<std::collections::HashSet<String>> =
            std::sync::LazyLock::new(|| {
                let labels: Vec<String> =
                    serde_json::from_str(include_str!("../../sonic/genres.json"))
                        .expect("Discogs labels");
                labels
                    .iter()
                    .flat_map(|label| label.split("---"))
                    .map(str::to_lowercase)
                    .collect()
            });
        let whole = LABELS.contains(&self.styles.join(" "));
        self.styles
            .iter()
            .map(String::as_str)
            .filter(|word| whole || LABELS.contains(*word))
            .collect()
    }

    async fn encode(&self, prompt: &str) -> Option<sonic::text::Query> {
        // A request made entirely of explicit filters needs no model.
        if self.styles.is_empty() {
            return None;
        }
        sonic::text::embed(prompt.trim()).await
    }

    /// What was understood, each part in English and as a code.
    fn terms(&self) -> Vec<(String, Say)> {
        let mut terms: Vec<_> = self
            .styles
            .iter()
            .map(|word| (word.clone(), Say::one("word", "word", word.as_str())))
            .collect();
        terms.extend(self.tags.iter().map(|tag| {
            let sound = tag.trim_start_matches("mood_");
            (sound.to_owned(), Say::one("sound", "sound", sound))
        }));
        if self.instrumental {
            let sound = "instrumental";
            terms.push((sound.into(), Say::one("sound", "sound", sound)));
        }
        if let Some(key) = &self.key {
            terms.push((key.clone(), Say::one("key", "key", key.as_str())));
        }
        // Tempos are read as whole numbers.
        match (self.lower, self.upper) {
            (Some(lo), Some(hi)) => terms.push((
                format!("{lo}–{hi} BPM"),
                Say {
                    code: "tempo_between",
                    values: BTreeMap::from([
                        ("from", (lo as i64).into()),
                        ("to", (hi as i64).into()),
                    ]),
                },
            )),
            (Some(lo), None) => terms.push((
                format!("{lo}+ BPM"),
                Say::one("tempo_from", "from", lo as i64),
            )),
            (None, Some(hi)) => terms.push((
                format!("up to {hi} BPM"),
                Say::one("tempo_to", "to", hi as i64),
            )),
            _ => {}
        }
        terms
    }
}

/// Songs whose analysis fits every filter, best first.
async fn scores(
    conn: &mut PgConnection,
    user: Uuid,
    filters: &Features,
    query: Option<sonic::text::Query>,
) -> Result<Vec<(Uuid, f32)>, ApiError> {
    // Explicit filters require measured scores, including the voice score for instrumentals.
    let mut tags = filters.tags.clone();
    tags.sort_unstable();
    tags.dedup();
    // Keep the permission, availability and measured feature conditions identical
    // for text ranking and the label fallback. Only static SQL varies here.
    macro_rules! songs {
        ($columns:literal, $words:expr, $condition:literal) => {
        sqlx::query_as(concat!("SELECT ", $columns, "
         FROM entities t
         JOIN library_access g ON g.library_id = t.library_id AND g.account_id = $1
         JOIN libraries l ON l.id = t.library_id AND l.kind = 'music' AND l.removed_at IS NULL
         JOIN entity_files s ON s.entity_id = t.id
         JOIN library_files f ON f.id = s.file_id
         JOIN library_paths r ON r.id = f.library_path_id AND r.library_id = t.library_id
         JOIN sonic_analysis p ON p.file_id = f.id AND p.model_version = $2
         LEFT JOIN song_beats b ON b.file_id = p.file_id
         LEFT JOIN file_tempo w ON w.file_id = p.file_id
         CROSS JOIN LATERAL (
             SELECT max(score) AS score
             FROM unnest(p.styles, p.style_scores) AS label(name, score)
             WHERE NOT EXISTS (SELECT FROM unnest($3::text[]) word
                 WHERE strpos(lower(label.name), word) = 0)
         ) style
         CROSS JOIN LATERAL (
             SELECT avg(score) FILTER (WHERE name = ANY($4::text[])) AS score,
                    count(*) FILTER (WHERE name = ANY($4) AND score >= 0.5) AS hits,
                    max(score) FILTER (WHERE name = 'voice') AS voice
             FROM unnest(p.tags, p.tag_scores) AS tag(name, score)
         ) mood
         WHERE t.kind = 'track' AND t.available AND f.class = 'primary' AND f.status = 'ok'
           AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
           AND EXISTS (SELECT FROM file_streams a WHERE a.file_id = f.id AND a.kind = 'audio')
           AND NOT EXISTS (SELECT FROM lists d JOIN list_items m ON m.list_id=d.id
               WHERE d.account_id=$1 AND d.type='disliked' AND m.entity_id=t.id)
           AND t.id NOT IN ", marked!("disliked"), "
           AND (cardinality($3) = 0 OR style.score IS NOT NULL)
           AND mood.hits = cardinality($4)
           AND ($5::real IS NULL OR ", sonic::beats::tempo!("b", "w", "p"), " >= $5)
           AND ($6::real IS NULL OR ", sonic::beats::tempo!("b", "w", "p"), " <= $6)
           AND ($7::text IS NULL OR lower(p.musical_key) = $7
                OR split_part(lower(p.musical_key), ' ', 2) = $7)
           AND (NOT $8::boolean OR mood.voice < 0.5)
         ", $condition))
        .bind(user).bind(VERSION).bind($words).bind(&tags)
        .bind(filters.lower).bind(filters.upper).bind(&filters.key).bind(filters.instrumental)
        };
    }
    let mut ranked = Vec::new();
    let mut semantic = false;
    if let Some(query) = query {
        let candidates = songs!(
            "t.id, p.file_id, p.xmin::text::bigint",
            filters.named_styles(),
            "AND p.clap_version = $9 AND p.clap_embedding IS NOT NULL"
        )
        .bind(sonic::CLAP_VERSION)
        .fetch_all(&mut *conn)
        .await?;
        if !candidates.is_empty() {
            semantic = true;
            ranked = query.rank(conn, &candidates).await?;
            keep_matches(&mut ranked);
        }
    }
    if ranked.len() < 512 {
        // A library may be only partly backfilled. Exact label matches on files
        // without CLAP remain usable, below matches in the shared vector space.
        let labels: Vec<(Uuid, f32)> = songs!(
            "t.id, max(coalesce(style.score, 0) + coalesce(mood.score, 0)
                + CASE WHEN $8 THEN 1 - mood.voice ELSE 0 END)::real",
            &filters.styles,
            "AND (NOT $9 OR p.clap_embedding IS NULL OR p.clap_version IS DISTINCT FROM $10)
             GROUP BY t.id ORDER BY 2 DESC, t.id LIMIT 512"
        )
        .bind(semantic)
        .bind(sonic::CLAP_VERSION)
        .fetch_all(conn)
        .await?;
        if !semantic {
            return Ok(labels);
        }
        let seen: std::collections::HashSet<_> = ranked.iter().map(|row| row.0).collect();
        ranked.extend(
            labels
                .into_iter()
                .filter(|(id, _)| !seen.contains(id))
                .map(|(id, score)| (id, 0.17 * score / (1. + score))),
        );
    }
    ranked.truncate(512);
    Ok(ranked)
}

fn keep_matches(ranked: &mut Vec<(Uuid, f32)>) {
    // Text-to-audio cosines have a different range from Discogs neighbors.
    // See docs/sonic.md for the calibration set and its limitations.
    // Set for CLAP2 small on 200 test songs and 18 genre words: the share of
    // song and word pairs above 0.18 for the first model gives the floor, and
    // its 0.08 scaled by how far the scores spread gives the window.
    if let Some(&(_, best)) = ranked.first() {
        let floor = 0.13_f32.max(best - 0.02);
        ranked.retain(|&(_, score)| score >= floor);
    }
}

#[cfg(test)]
#[test]
fn a_reason_says_its_parts() {
    let said = |text| {
        let (words, codes): (Vec<_>, Vec<_>) = Features::parse(text)
            .ok()
            .unwrap()
            .terms()
            .into_iter()
            .unzip();
        (words.join(" · "), serde_json::json!(codes))
    };
    assert_eq!(
        said("calm instrumental jazz under 100 bpm in A minor"),
        (
            "jazz · relaxed · instrumental · a minor · up to 100 BPM".to_owned(),
            serde_json::json!([
                {"code": "word", "values": {"word": "jazz"}},
                {"code": "sound", "values": {"sound": "relaxed"}},
                {"code": "sound", "values": {"sound": "instrumental"}},
                {"code": "key", "values": {"key": "a minor"}},
                {"code": "tempo_to", "values": {"to": 100}},
            ])
        )
    );
    assert_eq!(
        said("120 bpm"),
        (
            "115–125 BPM".to_owned(),
            serde_json::json!([{"code": "tempo_between", "values": {"from": 115, "to": 125}}])
        )
    );
    assert_eq!(said("fast").0, "125+ BPM");
}

#[cfg(test)]
#[test]
fn description_filters_and_similarity_floor() {
    let filters = Features::parse("rainy night drive instrumental jazz under 100 BPM in A minor")
        .ok()
        .unwrap();
    assert_eq!(filters.named_styles(), ["jazz"]);
    assert_eq!(filters.upper, Some(100.));
    assert!(filters.instrumental);
    assert_eq!(filters.key.as_deref(), Some("a minor"));
    assert!(
        Features::parse("epic cinematic battle music")
            .ok()
            .unwrap()
            .named_styles()
            .is_empty()
    );
    for (scores, count) in [
        (vec![0.12, 0.1], 0),
        (vec![0.163, 0.15, 0.14], 2),
        (vec![0.66, 0.65, 0.62], 2),
    ] {
        let mut rows: Vec<_> = scores
            .into_iter()
            .map(|score| (Uuid::now_v7(), score))
            .collect();
        keep_matches(&mut rows);
        assert_eq!(rows.len(), count);
    }
}

/// The songs a description such as "calm jazz under 100 BPM" fits, best first.
pub(in crate::http) async fn described(
    pool: &PgPool,
    user: Uuid,
    text: &str,
) -> Result<Vec<(Uuid, f32)>, ApiError> {
    let filters = Features::parse(text)?;
    let _slot = search_slot()?;
    let query = filters.encode(text).await;
    let mut tx = snapshot(pool).await?;
    let found = scores(&mut tx, user, &filters, query).await?;
    tx.commit().await?;
    Ok(found)
}

pub(super) async fn query(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<QueryText>,
) -> Result<Json<Matches>, ApiError> {
    let filters = Features::parse(&input.text)?;
    let _slot = search_slot()?;
    let query = filters.encode(&input.text).await;
    let mut tx = snapshot(&pool).await?;
    let scores = scores(&mut tx, session.user, &filters, query)
        .await?
        .into_iter()
        .collect();
    let ids = mixes::feature_matches(&mut tx, session.user, &scores).await?;
    tx.commit().await?;
    let (reason, reason_say): (Vec<_>, Vec<_>) = filters.terms().into_iter().unzip();
    Ok(Json(Matches {
        ids,
        reason: reason.join(" · "),
        reason_say,
        approximate: true,
    }))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Credit {
    id: Uuid,
    title: String,
    album: String,
    role: String,
}

/// Resolve local artists through the album's primary artist and typed music credits.
pub(super) async fn credits(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Vec<Credit>>, ApiError> {
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let seed = search::seed(&mut tx, session.user, id).await?;
    if seed.kind == search::Kind::Track {
        return Err(hidden());
    }
    let rows = sqlx::query_as::<_, Credit>(
        "WITH albums AS MATERIALIZED (
            SELECT a.id, a.display_title, a.library_id, m.primary_artist_id
            FROM entities a JOIN music_albums m ON m.id = a.id
            JOIN library_access g ON g.library_id = a.library_id AND g.account_id = $1
            JOIN libraries l ON l.id = a.library_id AND l.removed_at IS NULL
            WHERE a.available AND (a.id = $2 OR a.parent_id = $2)
            ORDER BY a.id LIMIT 512
         ), roles AS (
            SELECT a.primary_artist_id AS artist_id, a.display_title AS album, 'Album artist' AS role
            FROM albums a
            UNION ALL
            SELECT c.artist_id, a.display_title, CASE WHEN c.role = 'performer' THEN 'Album artist' ELSE c.role END
            FROM albums a JOIN music_credits c ON c.entity_id = a.id
            UNION ALL
            SELECT c.artist_id, a.display_title, CASE WHEN c.role = 'performer' THEN 'Track credit' ELSE c.role END
            FROM albums a JOIN entities t ON t.parent_id = a.id AND t.library_id = a.library_id
                AND t.kind = 'track' AND t.available
            JOIN music_credits c ON c.entity_id = t.id WHERE c.artist_id <> a.primary_artist_id
         ), matches AS (
            SELECT r.id, r.display_title AS title, c.album, c.role,
                   coalesce(nullif(m.value, '00000000-0000-0000-0000-000000000000'), r.id::text) AS identity
            FROM roles c JOIN entities r ON r.id = c.artist_id AND r.available AND r.kind = 'artist'
            JOIN library_access g ON g.library_id = r.library_id AND g.account_id = $1
            JOIN libraries l ON l.id = r.library_id AND l.removed_at IS NULL
            LEFT JOIN LATERAL (SELECT value FROM entities_details WHERE entity_id = r.id
         AND key = 'musicbrainz' ORDER BY ordinal DESC LIMIT 1) m ON true
            WHERE r.id <> $2
         ) SELECT DISTINCT ON (identity) id, title, album, role FROM matches
           ORDER BY identity, role, album, id LIMIT 24",
    ).bind(session.user).bind(id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(rows))
}
