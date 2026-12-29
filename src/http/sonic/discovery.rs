use std::collections::BTreeMap;

use sqlx::PgConnection;

use super::*;
use crate::http::say::Say;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueryText {
    text: String,
}

#[derive(Serialize, JsonSchema)]
pub struct Matches {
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
                let labels: Vec<String> = serde_json::from_str(include_str!(
                    "../../../crates/analysis/src/sonic/genres.json"
                ))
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

/// Up to here every song that fits is compared with the text. Of more, the
/// index over the sound finds the nearest.
const FEW: i64 = 5000;
/// Before access and dislikes are looked at.
const NEAR: i64 = 800;
const BEST: i64 = 4096;
const WANTED: usize = 512;

/// The labels of the classifier that hold all of these words.
fn labels(words: &[&str]) -> Vec<&'static str> {
    static LABELS: std::sync::LazyLock<Vec<(String, String)>> = std::sync::LazyLock::new(|| {
        let labels: Vec<String> = serde_json::from_str(include_str!(
            "../../../crates/analysis/src/sonic/genres.json"
        ))
        .expect("Discogs labels");
        let small = |label: String| (label.to_lowercase(), label);
        labels.into_iter().map(small).collect()
    });
    let fits = LABELS
        .iter()
        .filter(|l| words.iter().all(|w| l.0.contains(w)));
    fits.map(|l| l.1.as_str()).collect()
}

/// Asks for songs in one snapshot. The analysis alone says which fit, and
/// quickly. Only those are looked up in the library.
struct Songs<'a> {
    user: Uuid,
    filters: &'a Features,
}

impl Songs<'_> {
    /// The analyses that fit, as `p`.
    fn fits(&self, words: &[&str], columns: &str, more: &str) -> String {
        let mut sql = format!("SELECT p.file_id,{columns} FROM sonic_analysis p");
        if self.filters.lower.is_some() || self.filters.upper.is_some() {
            sql += " LEFT JOIN file_mix b ON b.file_id=p.file_id AND b.has_beats
                LEFT JOIN file_tempo w ON w.file_id=p.file_id";
        }
        sql += " WHERE cardinality(p.styles)>0";
        if !words.is_empty() {
            sql += " AND p.styles && $2::text[]";
        }
        for tag in &self.filters.tags {
            sql += &format!(" AND {}>=0.5", tagged(tag));
        }
        if self.filters.instrumental {
            sql += &format!(" AND {}<0.5", tagged("voice"));
        }
        let tempo = sonic::beats::tempo!("b", "w", "p");
        if self.filters.lower.is_some() {
            sql += &format!(" AND {tempo}>=$3");
        }
        if self.filters.upper.is_some() {
            sql += &format!(" AND {tempo}<=$4");
        }
        if self.filters.key.is_some() {
            sql += " AND (lower(p.musical_key)=$5 OR split_part(lower(p.musical_key),' ',2)=$5)";
        }
        sql + more
    }

    async fn ask<T>(
        &self,
        conn: &mut PgConnection,
        words: &[&str],
        vector: Option<&[f32]>,
        sql: String,
    ) -> sqlx::Result<Vec<T>>
    where
        T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
    {
        // Only names and numbers of this program are written into the text.
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(self.user)
            .bind(labels(words))
            .bind(self.filters.lower)
            .bind(self.filters.upper)
            .bind(&self.filters.key)
            .bind(vector)
            .fetch_all(conn)
            .await
    }

    /// The songs that somebody may play now, with their numbers in `p`.
    async fn playable<T>(
        &self,
        conn: &mut PgConnection,
        words: &[&str],
        vector: Option<&[f32]>,
        (fits, columns, more): (String, &str, &str),
    ) -> sqlx::Result<Vec<T>>
    where
        T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
    {
        let sql = format!(
            "WITH fits AS MATERIALIZED ({fits})
             SELECT t.id,{columns} FROM fits p
             JOIN library_files f ON f.id=p.file_id
             JOIN library_paths r ON r.id=f.library_path_id
             JOIN entity_files s ON s.file_id=f.id
             JOIN entities t ON t.id=s.entity_id AND t.library_id=r.library_id
             JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
             JOIN libraries l ON l.id=t.library_id AND l.kind='music' AND l.removed_at IS NULL
             WHERE t.kind='track' AND t.available AND f.class='primary' AND f.status='ok'
               AND NOT f.inspection_pending AND NOT f.rescan_needed AND NOT f.verification_needed
               AND EXISTS (SELECT FROM file_streams a WHERE a.file_id=f.id AND a.kind='audio')
               AND NOT EXISTS (SELECT FROM lists d JOIN list_items m ON m.list_id=d.id
                   WHERE d.origin='saved' AND m.origin='saved' AND d.account_id=$1 AND d.type='disliked' AND m.entity_id=t.id)
               AND t.id NOT IN {}
             {more}",
            marked!("disliked")
        );
        self.ask(conn, words, vector, sql).await
    }

    /// Songs with the file and the revision of its sound, for a text.
    async fn sounding(
        &self,
        conn: &mut PgConnection,
        words: &[&str],
        query: &sonic::text::Query,
        near: i64,
    ) -> sqlx::Result<Vec<(Uuid, Uuid, i64)>> {
        const SOUND: &str = " AND p.clap_embedding IS NOT NULL";
        let revision = "p.xmin::text::bigint AS revision";
        let columns = "p.file_id,p.revision";
        if sonic::index::ready(conn).await? {
            let some = self.fits(words, "1", &format!("{SOUND} LIMIT {}", FEW + 1));
            let some = format!("SELECT count(*) FROM ({some}) few");
            let count: Vec<(i64,)> = self.ask(&mut *conn, words, None, some).await?;
            if count.first().is_some_and(|c| c.0 > FEW) {
                let nearest = format!(
                    "{SOUND} ORDER BY p.clap_embedding::public.halfvec(512) OPERATOR(public.<=>) ($6::real[])::public.halfvec(512)
                     LIMIT {near}"
                );
                let fits = self.fits(words, revision, &nearest);
                // Goes on until enough of them fit the filters.
                sqlx::raw_sql(
                    "SET LOCAL hnsw.ef_search=200; SET LOCAL hnsw.iterative_scan=relaxed_order",
                )
                .execute(&mut *conn)
                .await?;
                let vector = Some(query.vector());
                let found = self.playable(&mut *conn, words, vector, (fits, columns, ""));
                let found = found.await?;
                // Somebody who sees a small part of the music gets all of it
                // compared.
                if found.len() as i64 >= near / 8 {
                    return Ok(found);
                }
            }
        }
        let fits = self.fits(words, revision, SOUND);
        self.playable(conn, words, None, (fits, columns, "")).await
    }

    /// The best songs by the scores of the classifier. `silent` takes only
    /// those whose sound cannot be compared with a text.
    async fn labelled(
        &self,
        conn: &mut PgConnection,
        silent: bool,
    ) -> sqlx::Result<Vec<(Uuid, f32)>> {
        let words: Vec<&str> = self.filters.styles.iter().map(String::as_str).collect();
        let mut score = Vec::new();
        if !words.is_empty() {
            score.push(
                "(SELECT max(score) FROM unnest(p.styles,p.style_scores) AS label(name,score)
                  WHERE name=ANY($2::text[]))"
                    .to_owned(),
            );
        }
        let mut tags = self.filters.tags.clone();
        tags.sort_unstable();
        tags.dedup();
        if !tags.is_empty() {
            let all: Vec<_> = tags.iter().map(|tag| tagged(tag)).collect();
            score.push(format!("({})/{}", all.join("+"), all.len()));
        }
        if self.filters.instrumental {
            score.push(format!("1-{}", tagged("voice")));
        }
        if score.is_empty() {
            score.push("0".into());
        }
        let score = format!("({})::real AS score", score.join("+"));
        let sound = " AND p.clap_embedding IS NULL";
        let sound = if silent { sound } else { "" };
        for limit in [format!("LIMIT {BEST}"), String::new()] {
            let more = format!("{sound} ORDER BY score DESC,p.file_id {limit}");
            let fits = self.fits(&words, &score, &more);
            let best = format!("GROUP BY t.id ORDER BY 2 DESC,t.id LIMIT {WANTED}");
            let ask = (fits, "max(p.score)", best.as_str());
            let found = self.playable(&mut *conn, &words, None, ask).await?;
            // Too few of the best may be played: then all of them count.
            if found.len() == WANTED || limit.is_empty() || silent {
                return Ok(found);
            }
        }
        Ok(Vec::new())
    }
}

/// The score of a sound, which nobody but this program names.
fn tagged(tag: &str) -> String {
    format!("p.tag_scores[array_position(p.tags,'{tag}')]")
}

/// Songs whose analysis fits every filter, best first.
async fn scores(
    conn: &mut PgConnection,
    user: Uuid,
    filters: &Features,
    query: Option<sonic::text::Query>,
) -> Result<Vec<(Uuid, f32)>, ApiError> {
    // One look at all analyses takes a tenth of a second when three read it.
    sqlx::raw_sql(
        "SET LOCAL jit=off; SET LOCAL parallel_setup_cost=0; SET LOCAL parallel_tuple_cost=0",
    )
    .execute(&mut *conn)
    .await?;
    let songs = Songs { user, filters };
    let mut ranked = Vec::new();
    let mut semantic = false;
    if let Some(query) = query {
        let candidates = songs
            .sounding(conn, &filters.named_styles(), &query, NEAR)
            .await?;
        if !candidates.is_empty() {
            semantic = true;
            ranked = query.rank(conn, &candidates).await?;
            keep_matches(&mut ranked);
        }
    }
    if ranked.len() < WANTED {
        // A library may be only partly backfilled. Exact label matches on files
        // without CLAP remain usable, below matches in the shared vector space.
        let labels = songs.labelled(conn, semantic).await?;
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
    ranked.truncate(WANTED);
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
pub async fn described(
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

/// Songs for a mood by their sound alone. None when this server cannot compare
/// a text with sounds.
async fn in_mood(
    pool: &PgPool,
    user: Uuid,
    mood: &moods::Mood,
) -> Result<Option<Matches>, ApiError> {
    let Some(sound) = mood.sound().await else {
        return Ok(None);
    };
    let filters = Features::default();
    let songs = Songs {
        user,
        filters: &filters,
    };
    let mut tx = snapshot(pool).await?;
    let candidates = songs.sounding(&mut tx, &[], &sound, moods::NEAR).await?;
    let mut near = sound.rank(&mut tx, &candidates).await?;
    near.truncate(moods::NEAR as usize);
    if near.is_empty() {
        return Ok(None);
    }
    let scores = moods::order(&mut tx, mood, &near).await?;
    let scores = scores.into_iter().collect();
    let ids = mixes::feature_matches(&mut tx, user, &scores, moods::SONGS).await?;
    tx.commit().await?;
    Ok(Some(Matches {
        ids,
        reason: mood.name.to_lowercase(),
        reason_say: vec![Say::one("word", "word", mood.name.to_lowercase().as_str())],
        approximate: true,
    }))
}

pub async fn query(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<QueryText>,
) -> Result<Json<Matches>, ApiError> {
    let filters = Features::parse(&input.text)?;
    let _slot = search_slot()?;
    if let Some(mood) = moods::named(&input.text)
        && let Some(found) = in_mood(&pool, session.user, mood).await?
    {
        return Ok(Json(found));
    }
    let query = filters.encode(&input.text).await;
    let mut tx = snapshot(&pool).await?;
    let scores = scores(&mut tx, session.user, &filters, query)
        .await?
        .into_iter()
        .collect();
    let ids = mixes::feature_matches(&mut tx, session.user, &scores, 30).await?;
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
pub struct Credit {
    id: Uuid,
    title: String,
    album: String,
    role: String,
}

/// Resolve local artists through the album's primary artist and typed music credits.
pub async fn credits(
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
            FROM entities a JOIN entity_specs m ON m.id = a.id AND m.kind='album'
            JOIN library_access g ON g.library_id = a.library_id AND g.account_id = $1
            JOIN libraries l ON l.id = a.library_id AND l.removed_at IS NULL
            WHERE a.available AND (a.id = $2 OR a.parent_id = $2)
            ORDER BY a.id LIMIT 512
         ), roles AS (
            SELECT a.primary_artist_id AS artist_id, a.display_title AS album, 'Album artist' AS role
            FROM albums a
            UNION ALL
            SELECT c.artist_id, a.display_title, CASE WHEN c.role = 'performer' THEN 'Album artist' ELSE c.role END
            FROM albums a JOIN item_credits c ON c.credit_type='artist' AND c.entity_id = a.id
            UNION ALL
            SELECT c.artist_id, a.display_title, CASE WHEN c.role = 'performer' THEN 'Track credit' ELSE c.role END
            FROM albums a JOIN entities t ON t.parent_id = a.id AND t.library_id = a.library_id
                AND t.kind = 'track' AND t.available
            JOIN item_credits c ON c.credit_type='artist' AND c.entity_id = t.id WHERE c.artist_id <> a.primary_artist_id
         ), matches AS (
            SELECT r.id, r.display_title AS title, c.album, c.role,
                   coalesce(nullif(m.value, '00000000-0000-0000-0000-000000000000'), r.id::text) AS identity
            FROM roles c JOIN entities r ON r.id = c.artist_id AND r.available AND r.kind = 'artist'
            JOIN library_access g ON g.library_id = r.library_id AND g.account_id = $1
            JOIN libraries l ON l.id = r.library_id AND l.removed_at IS NULL
            LEFT JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id = r.id
         AND key = 'musicbrainz' ORDER BY ordinal DESC LIMIT 1) m ON true
            WHERE r.id <> $2
         ) SELECT DISTINCT ON (identity) id, title, album, role FROM matches
           ORDER BY identity, role, album, id LIMIT 24",
    ).bind(session.user).bind(id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(rows))
}

/// With `HEYA_TEST_POSTGRES=pgvector/pgvector:0.8.7-pg19-trixie` the index
/// answers, and without it every song is compared.
#[cfg(test)]
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn many_songs_are_searched_by_their_sound() -> anyhow::Result<()> {
    let postgres = crate::test_postgres::Postgres::start().await;
    let (_, pool) = postgres.database("many_songs").await;
    let able = "SELECT EXISTS (SELECT FROM pg_available_extensions WHERE name='vector')";
    let able: bool = sqlx::query_scalar(able).fetch_one(&pool).await?;
    if able {
        sqlx::query("CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public")
            .execute(&pool)
            .await?;
    }
    crate::db::migrate(&pool).await?;
    // The sound of song n lies at an angle of n: the first ones are nearest to
    // the text. Every second one is rock, and every tenth of these is slow.
    sqlx::raw_sql(
        "INSERT INTO accounts(id,username,password_hash) VALUES (md5('me')::uuid,'me','x'),
             (md5('guest')::uuid,'guest','x');
         INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
         INSERT INTO library_access(account_id,library_id) VALUES (md5('me')::uuid,md5('l')::uuid)
             ON CONFLICT DO NOTHING;
         DELETE FROM library_access WHERE account_id=md5('guest')::uuid;
         INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/p');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
             SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,k,md5(parent)::uuid
             FROM (VALUES ('artist',NULL),('album','artist')) AS s(k,parent);
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
             SELECT md5('t'||n)::uuid,md5('l')::uuid,'t'||n,n::text,n::text,n::text,'track',
                 md5('album')::uuid FROM generate_series(1,12000) n;
         INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status)
             SELECT md5('f'||n)::uuid,md5('l')::uuid,md5('p')::uuid,n||'.flac',1,now(),'primary','s','ok'
             FROM generate_series(1,12000) n;
         UPDATE library_files SET inspection_pending=false,rescan_needed=false,verification_needed=false;
         INSERT INTO entity_files(entity_id,file_id)
             SELECT md5('t'||n)::uuid,md5('f'||n)::uuid FROM generate_series(1,12000) n;
         INSERT INTO file_streams(file_id,stream_index,kind,codec)
             SELECT md5('f'||n)::uuid,0,'audio','flac' FROM generate_series(1,12000) n;
         INSERT INTO sonic_analysis(file_id,embedding,clap_embedding,tempo_bpm,
                 styles,style_scores,tags,tag_scores)
             SELECT md5('f'||n)::uuid,array_fill(0.1::real,ARRAY[1280]),
                 ARRAY[cos(n/8000.),sin(n/8000.)]::real[]||array_fill(0::real,ARRAY[510]),
                 CASE WHEN n%20=0 THEN 80 ELSE 120 END,
                 ARRAY[CASE WHEN n%2=0 THEN 'Rock---Grunge' ELSE 'Jazz---Bop' END],ARRAY[n/12000.]::real[],
                 ARRAY['mood_relaxed','voice'],ARRAY[1-n/24000.,0.1]::real[]
             FROM generate_series(1,12000) n;
         ANALYZE;",
    )
    .execute(&pool)
    .await?;
    sonic::index::keep(pool.clone()).await;
    let mut tx = snapshot(&pool).await.ok().unwrap();
    assert_eq!(sonic::index::ready(&mut tx).await?, able);
    let account = async |name: &str| -> sqlx::Result<Uuid> {
        let sql = "SELECT id FROM accounts WHERE username=$1";
        sqlx::query_scalar(sql).bind(name).fetch_one(&pool).await
    };
    let (me, guest) = (account("me").await?, account("guest").await?);
    let song = async |id: Uuid| -> sqlx::Result<i32> {
        let sql = "SELECT title::int FROM entities WHERE id=$1";
        sqlx::query_scalar(sql).bind(id).fetch_one(&pool).await
    };
    let mut found = async |user, text: &str, sound: bool| {
        let filters = Features::parse(text).ok().unwrap();
        let mut vector = vec![0.; 512];
        vector[0] = 1.;
        let query = sound.then(|| sonic::text::Query::of(vector));
        scores(&mut tx, user, &filters, query).await.ok().unwrap()
    };
    // Free words, a common style, and one with a rare tempo.
    for (text, first) in [("rainy night", 1), ("rock", 2), ("rock under 90 bpm", 20)] {
        let all = found(me, text, true).await;
        assert_eq!(song(all[0].0).await?, first, "{text}");
        assert!(all.len() >= 80, "{text}: {}", all.len());
        assert!(all.is_sorted_by(|a, b| a.1 >= b.1));
    }
    // The labels alone, where the server has no model.
    let calm = found(me, "calm", false).await;
    assert_eq!((calm.len(), song(calm[0].0).await?), (512, 1));
    let rock = found(me, "calm rock under 90 bpm", false).await;
    assert_eq!((rock.len(), song(rock[0].0).await?), (512, 12000));
    assert!(found(me, "calm polka", false).await.is_empty());
    assert!(found(me, "sad", false).await.is_empty());
    for sound in [true, false] {
        assert!(found(guest, "rock", sound).await.is_empty());
    }
    Ok(())
}
