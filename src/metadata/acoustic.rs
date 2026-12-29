//! Use audio fingerprints as evidence for tracks that did not match. One lookup
//! runs for each file version, after the ordinary matching of its album. The
//! track keeps its state until a candidate passes or needs a review.
pub mod rules;

use super::{documents, evidence};
use anyhow::Result;
use heya_metadata_client::api::{Discovery, Hit};
use rules::Local;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

/// Tracks that did not match and whose album matching has finished. An
/// administrator has not chosen or dismissed anything for them.
macro_rules! wanted {
    ($more:literal, $from:literal) => {
        concat!(
            "WITH unmatched AS MATERIALIZED (
    SELECT entity_id AS id FROM entity_metadata
    WHERE kind='track' AND match_state IN ('no_match','needs_review')
    UNION ALL
    -- The titles without a row are a short list of their own.
    SELECT t.id FROM (SELECT * FROM work WHERE queue='unlisted') u
    CROSS JOIN LATERAL (SELECT id,kind,available FROM entities WHERE id=u.entity_id OFFSET 0) t
    WHERE t.kind='track' AND t.available
      AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=t.id)
)",
            $more,
            ", wanted AS (
    -- A few thousand of all tracks: each is looked up by its key, not joined to all.
    SELECT e.id FROM ",
            $from,
            " unmatched
    CROSS JOIN LATERAL (SELECT * FROM entities x WHERE x.id=unmatched.id OFFSET 0) e
    JOIN entities p ON p.id=e.parent_id
    LEFT JOIN entity_metadata m ON m.entity_id=e.id
    LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
    LEFT JOIN entity_metadata gm ON gm.entity_id=p.parent_id
    WHERE e.available AND e.kind='track'
      -- An array, not a join: the planner expected one library here and
      -- looked every track up once for each.
      AND e.library_id=ANY(ARRAY(SELECT l.id FROM libraries l
        JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
          AND c.key='metadata_lookups' AND c.value='true'
        WHERE l.removed_at IS NULL))
      AND (m.entity_id IS NULL OR (m.match_state IN ('no_match','needs_review')
        AND m.provider_entity_key IS NULL AND m.document_key IS NULL AND m.next_retry_at IS NULL
        AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL))
      AND (pm.entity_id IS NOT NULL OR gm.entity_id IS NOT NULL)
      AND (pm.entity_id IS NULL OR (pm.match_state NOT IN ('queued','pending') AND pm.next_retry_at IS NULL))
      AND (gm.entity_id IS NULL OR (gm.match_state NOT IN ('queued','pending') AND gm.next_retry_at IS NULL))
)"
        )
    };
}
pub const WANTED: &str = wanted!("", "unmatched");
/// Those of them without any fingerprint. Nearly all have one, so this is asked
/// before anything else about them.
pub const SILENT: &str = wanted!(
    ", silent AS MATERIALIZED (
    SELECT u.id FROM unmatched u WHERE NOT EXISTS (SELECT FROM entity_files y
        JOIN file_steps s ON s.file_id=y.file_id AND s.step='fingerprint' AND s.state='done'
        WHERE y.entity_id=u.id))",
    "silent"
);

/// A file whose sound can be sent. `f` is the file and `a` its analysis.
pub const USABLE: &str = "f.status='ok' AND f.class='primary' AND NOT f.rescan_needed
    AND octet_length(a.fingerprint) BETWEEN 64 AND 65536 AND octet_length(a.fingerprint)%4=0";

/// The current version of a file of track `w` has a final answer.
pub const TRIED: &str = "EXISTS (SELECT FROM entity_files x
    JOIN library_files g ON g.id=x.file_id
    JOIN file_steps s ON s.file_id=g.id AND s.step='acoustid' AND s.stamp=g.content_stamp
    LEFT JOIN sonic_analysis o ON o.file_id=g.id
    WHERE x.entity_id=w.id AND s.state IN ('done','nothing')
      -- A review needs its candidates. Without them the song is asked again.
      AND (o.acoustid_outcome IS DISTINCT FROM 'review'
        OR EXISTS (SELECT FROM acoustid_answers n WHERE n.file_id=s.file_id)))";

/// Why a fingerprint bound a record.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct FingerprintMatch {
    /// AcoustID score from 0 to 1.
    score: f32,
    duration_difference_ms: i32,
    /// What agreed: duration, title, artist, album, recording_id or isrc.
    agreed: Vec<String>,
    /// Other recordings of the same song that also passed.
    alternatives: i32,
}

/// How one fingerprint review candidate compares with the local file.
#[derive(Serialize, JsonSchema)]
pub struct FingerprintCandidate {
    /// The candidate token or catalog ID of the candidate.
    choice: Uuid,
    score: f64,
    duration_difference_ms: Option<u64>,
    /// What agreed: duration, title, artist, album or recording_id.
    agreed: Vec<&'static str>,
    /// Why it was not accepted: score, duration, title, artist, version,
    /// recording_id or album. Empty if only another candidate or a binding
    /// check prevented the match.
    held: Vec<&'static str>,
}

#[derive(Clone, Default, Serialize, JsonSchema, sqlx::FromRow)]
pub struct FingerprintSummary {
    /// Whether songs are looked up: not_connected without a key that the owner
    /// approved, refused when AcoustID does not take that key any more, and
    /// otherwise the result of the latest answered lookup.
    #[schemars(extend("enum" = ["not_connected","refused","unknown","working","not_configured","paused"]))]
    status: String,
    /// Unmatched tracks without a final answer for their current file.
    waiting: i64,
    /// Tracks with a final answer, including matched tracks.
    tried: i64,
    /// Tracks that are bound by their fingerprint.
    matched: i64,
}

pub async fn summary(pool: &PgPool) -> sqlx::Result<FingerprintSummary> {
    let sql = format!(
        "{WANTED}, asked AS MATERIALIZED (
            -- Few songs have an answer, so they are read once and not looked for
            -- behind each unmatched song. The same condition as TRIED.
            SELECT DISTINCT x.entity_id FROM sonic_analysis s
            JOIN library_files g ON g.id=s.file_id
            JOIN file_steps d ON d.file_id=g.id AND d.step='acoustid' AND d.stamp=g.content_stamp
                AND d.state IN ('done','nothing')
            JOIN entity_files x ON x.file_id=g.id
            WHERE s.acoustid_outcome IS NOT NULL AND (s.acoustid_outcome<>'review'
                OR EXISTS (SELECT FROM acoustid_answers n WHERE n.file_id=s.file_id))
         ) SELECT
         coalesce((SELECT CASE state WHEN 'refused' THEN 'refused' WHEN 'waiting' THEN 'not_connected' END
            FROM acoustid_connection),
         CASE WHEN NOT EXISTS (SELECT FROM acoustid_connection) THEN 'not_connected' END,
         (SELECT CASE reason WHEN 'provider_disabled' THEN 'not_configured'
                WHEN 'credentials_rejected' THEN 'refused' WHEN 'provider_paused' THEN 'paused' ELSE 'working' END
            FROM file_steps WHERE step='acoustid' AND done_at IS NOT NULL
            ORDER BY done_at DESC LIMIT 1),'unknown') AS status,
         (SELECT count(*) FROM wanted w WHERE w.id NOT IN (SELECT entity_id FROM asked)) AS waiting,
         (SELECT count(*) FROM asked a JOIN entities e ON e.id=a.entity_id AND e.available) AS tried,
         (SELECT count(*) FROM entity_metadata m JOIN entities e ON e.id=m.entity_id AND e.available
            WHERE m.acoustid_entity IS NOT NULL AND m.acoustid_entity=m.provider_entity_key
              AND m.review_choice_key IS NULL) AS matched"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
}

/// The fingerprint evidence of the items that a fingerprint still binds.
pub async fn matches(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<HashMap<Uuid, FingerprintMatch>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        entity_id: Uuid,
        #[sqlx(flatten)]
        found: FingerprintMatch,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT entity_id,acoustid_score AS score,acoustid_delta_ms AS duration_difference_ms,
                acoustid_agreed AS agreed,acoustid_alternatives AS alternatives
         FROM entity_metadata WHERE entity_id=ANY($1) AND acoustid_entity=provider_entity_key
           AND review_choice_key IS NULL AND acoustid_score IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.entity_id, row.found))
        .collect())
}

/// Compare the candidates of a review with the file that was looked up.
pub async fn candidates(
    pool: &PgPool,
    id: Uuid,
    hits: &[Hit],
) -> Result<Vec<FingerprintCandidate>> {
    if hits.iter().all(|hit| hit.recording.is_none()) {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT f.id FROM entity_files ef JOIN library_files f ON f.id=ef.file_id
         JOIN sonic_analysis a ON a.file_id=f.id WHERE ef.entity_id=$1 AND {USABLE}
         ORDER BY (a.acoustid_outcome='review') DESC NULLS LAST,f.id LIMIT 1"
    );
    let Some(file) = sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(Vec::new());
    };
    let Some((local, _)) = local(pool, id, file).await? else {
        return Ok(Vec::new());
    };
    Ok(hits
        .iter()
        .filter_map(|hit| {
            let recording = hit.recording.as_ref()?;
            let result = rules::assess(&local, hit, recording);
            Some(FingerprintCandidate {
                choice: hit.candidate.or(hit.id)?,
                score: result.score,
                duration_difference_ms: result.delta_ms,
                agreed: result.agreed,
                held: result.held,
            })
        })
        .collect())
}

/// Gather the local evidence of one file. The second value is the ordinary
/// lookup evidence, which the binding checks compare.
pub async fn local(pool: &PgPool, track: Uuid, file: Uuid) -> Result<Option<(Local, Discovery)>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        duration_ms: Option<i64>,
        path: String,
        album: String,
        document: Option<String>,
        language: String,
    }
    let Some(row) = sqlx::query_as::<_, Row>(
        "SELECT e.duration_ms,f.path,p.title AS album,
            CASE WHEN pm.provider_entity_key IS NOT NULL THEN pm.document_key END AS document,
            coalesce(m.language,pm.language,gm.language,'en-US') AS language
         FROM entities e JOIN entities p ON p.id=e.parent_id
         JOIN library_files f ON f.id=$2
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
         LEFT JOIN entity_metadata gm ON gm.entity_id=p.parent_id
         WHERE e.id=$1 AND e.available",
    )
    .bind(track)
    .bind(file)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let Some(discovery) =
        evidence::load(&mut *pool.acquire().await?, track, Some(&row.language)).await?
    else {
        return Ok(None);
    };
    let bound = match row.document.as_deref() {
        Some(key) => {
            let document = documents::document(key).await?;
            let record = &document["record"];
            let group = (record["detail"]["kind"] == "release_group")
                .then(|| record["ids"]["musicbrainz"].as_str())
                .flatten()
                .and_then(evidence::tag_mbid);
            record["title"]
                .as_str()
                .map(|title| (title.to_owned(), group))
        }
        None => None,
    };
    let local = Local {
        title: discovery.query.clone(),
        stem: std::path::Path::new(&row.path)
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        artist: discovery.hints.as_ref().and_then(|h| h.artist.clone()),
        duration_ms: row.duration_ms.unwrap_or_default(),
        mbid: discovery
            .ids
            .get("musicbrainz")
            .and_then(|id| evidence::tag_mbid(id)),
        album_title: row.album,
        bound,
    };
    Ok(Some((local, discovery)))
}
