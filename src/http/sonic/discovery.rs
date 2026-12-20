use std::collections::HashMap;

use super::*;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct QueryText {
    text: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Matches {
    ids: Vec<Uuid>,
    reason: String,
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
                    "db" => "c#", "eb" => "d#", "gb" => "f#", "ab" => "g#", "bb" => "a#",
                    "a" | "a#" | "b" | "c" | "c#" | "d" | "d#" | "e" | "f" | "f#" | "g" | "g#" => word,
                    _ => "",
                };
                if !root.is_empty() {
                    filters.key = Some(format!("{root} {}", words[i]));
                    i += 1;
                    continue;
                }
            }
            if let Ok(bpm) = word.trim_end_matches("bpm").parse::<u16>() {
                if !(30..=300).contains(&bpm) { return Err(invalid()); }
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
                "relaxed" | "relaxing" | "calm" | "chill" | "mellow" => filters.tags.push("mood_relaxed"),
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
        if filters.description().is_empty() || filters.styles.len() > 8
            || filters.lower.zip(filters.upper).is_some_and(|(lo, hi)| lo > hi)
        {
            return Err(invalid());
        }
        Ok(filters)
    }

    fn description(&self) -> String {
        let mut terms = self.styles.clone();
        terms.extend(self.tags.iter().map(|tag| tag.trim_start_matches("mood_").to_owned()));
        if self.instrumental { terms.push("instrumental".into()); }
        if let Some(key) = &self.key { terms.push(key.clone()); }
        match (self.lower, self.upper) {
            (Some(lo), Some(hi)) => terms.push(format!("{lo}–{hi} BPM")),
            (Some(lo), None) => terms.push(format!("{lo}+ BPM")),
            (None, Some(hi)) => terms.push(format!("up to {hi} BPM")),
            _ => {}
        }
        terms.join(" · ")
    }
}

pub(super) async fn query(
    session: Session, State(pool): State<PgPool>, Json(input): Json<QueryText>,
) -> Result<Json<Matches>, ApiError> {
    let filters = Features::parse(&input.text)?;
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    sqlx::query("SET LOCAL statement_timeout = '5s'").execute(&mut *tx).await?;
    // Match terms against actual labels, not arbitrary detail JSON or paths.
    // Missing features cannot satisfy an explicit filter, including instrumentals.
    let rows: Vec<(Uuid, f32)> = sqlx::query_as(
        "SELECT s.track, max(coalesce(style.score, 0) + coalesce(mood.score, 0)
                   + CASE WHEN $8 THEN 1 - (p.details#>>'{inference,tags,voice}')::real ELSE 0 END)::real
         FROM sonic_source s JOIN library_access g USING(library_id)
         JOIN sonic_profile p ON p.stamp=s.stamp AND p.version=$2
         CROSS JOIN LATERAL (
             SELECT max((label->>'score')::real) AS score
             FROM jsonb_array_elements(p.details#>'{inference,styles}') label
             WHERE NOT EXISTS (SELECT FROM unnest($3::text[]) word
                 WHERE strpos(lower(label->>'name'), word) = 0)
         ) style
         CROSS JOIN LATERAL (
             SELECT avg((p.details->'inference'->'tags'->>tag)::real) AS score,
                    count(*) FILTER (WHERE (p.details->'inference'->'tags'->>tag)::real >= 0.5) AS hits
             FROM unnest($4::text[]) tag
         ) mood
         WHERE g.account_id=$1 AND p.details IS NOT NULL AND p.finished_at IS NOT NULL
           AND (cardinality($3)=0 OR style.score IS NOT NULL) AND mood.hits=cardinality($4)
           AND ($5::real IS NULL OR (p.details->>'bpm')::real >= $5)
           AND ($6::real IS NULL OR (p.details->>'bpm')::real <= $6)
           AND ($7::text IS NULL OR lower(p.details->>'key')=$7
                OR split_part(lower(p.details->>'key'),' ',2)=$7)
           AND (NOT $8::boolean OR (p.details#>>'{inference,tags,voice}')::real < 0.5)
         GROUP BY s.track ORDER BY 2 DESC, s.track LIMIT 512",
    ).bind(session.user).bind(VERSION).bind(&filters.styles).bind(&filters.tags)
        .bind(filters.lower).bind(filters.upper).bind(&filters.key).bind(filters.instrumental)
        .fetch_all(&mut *tx).await?;
    let scores = rows.into_iter().collect::<HashMap<_, _>>();
    let ids = mixes::feature_matches(&mut tx, session.user, &scores).await?;
    tx.commit().await?;
    Ok(Json(Matches { ids, reason: filters.description(), approximate: true }))
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(super) struct Credit {
    id: Uuid,
    title: String,
    album: String,
    role: String,
}

/// Resolve only local artists with an explicit MusicBrainz credit or the
/// actual parent ID. Never join display names, including on compilations.
pub(super) async fn credits(
    session: Session, State(pool): State<PgPool>, Path(Identity { id }): Path<Identity>,
) -> Result<Json<Vec<Credit>>, ApiError> {
    let _slot = search_slot()?;
    let mut tx = snapshot(&pool).await?;
    let seed = search::seed(&mut tx, session.user, id).await?;
    if seed.kind == search::Kind::Track { return Err(hidden()); }
    let rows = sqlx::query_as::<_, Credit>(
        "WITH sources AS MATERIALIZED (
            SELECT a.id, a.title, a.parent_id, f.probe#>'{music,tags}' AS tags
            FROM media_item a JOIN library_access g ON g.library_id=a.library_id AND g.account_id=$1
            JOIN media_item t ON t.parent_id=a.id AND t.library_id=a.library_id AND t.available AND t.kind='track'
            JOIN media_source s ON s.item_id=t.id
            JOIN library_file f ON f.id=s.file_id AND f.library_id=t.library_id
            WHERE a.kind='album' AND a.available AND (a.id=$2 OR a.parent_id=$2)
                AND sonic_indexable(f.class,f.missing_since,f.retired,f.probe)
            ORDER BY a.id, t.number, t.id, f.id LIMIT 512
         ), roles AS (
            SELECT DISTINCT s.id, s.title, s.parent_id, credit.role, lower(mbid) AS mbid
            FROM sources s CROSS JOIN (VALUES ('musicbrainz_albumartistid','Album artist'),
                ('musicbrainz_artistid','Track credit')) credit(tag,role)
            CROSS JOIN LATERAL jsonb_array_elements_text(CASE WHEN jsonb_typeof(s.tags->credit.tag)='array'
                THEN s.tags->credit.tag ELSE '[]'::jsonb END) mbid
            WHERE mbid ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
                AND mbid <> '00000000-0000-0000-0000-000000000000'
         ), matches AS (
            SELECT DISTINCT r.id, r.title, s.title AS album, 'Album artist' AS role, r.id::text AS identity
            FROM sources s JOIN media_item r ON r.id=s.parent_id AND r.available AND r.kind='artist'
            JOIN library_access g ON g.library_id=r.library_id AND g.account_id=$1 WHERE r.id<>$2
            UNION ALL
            SELECT r.id, r.title, c.title, c.role, c.mbid FROM roles c
            JOIN media_item owner ON owner.id=c.parent_id
            JOIN media_item r ON lower(r.ids->>'musicbrainz')=c.mbid AND r.available AND r.kind='artist'
            JOIN library_access g ON g.library_id=r.library_id AND g.account_id=$1
            WHERE r.id<>$2 AND r.id<>c.parent_id AND lower(owner.ids->>'musicbrainz') IS DISTINCT FROM c.mbid
         ) SELECT DISTINCT ON (identity) id,title,album,role FROM matches
           ORDER BY identity, role, album, id LIMIT 24",
    ).bind(session.user).bind(id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(rows))
}
