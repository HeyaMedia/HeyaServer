//! Explain the current binding from local evidence. No provider calls or file reads.
use super::*;
use crate::metadata::{FingerprintMatch, fingerprint_matches, parts};

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MatchConfidence {
    Unmatched,
    PositionOnly,
    Unverified,
    Supported,
    VerifiedIds,
    Conflicting,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MatchReason {
    MissingSeries,
    MissingParent,
    NoLookup,
    NoCandidate,
    NeedsSelection,
    LookupFailed,
    Pending,
    ManualChoice,
    AcousticFingerprint,
    FingerprintAvailable,
    IgnoredMusicbrainzId,
    SharedFile,
    MatchingId,
    ConflictingId,
    TitleAgrees,
    EmbeddedTitleAgrees,
    EmbeddedTitleConflict,
    SidecarAgrees,
    SidecarConflict,
    NumberedSlot,
    SeriesOrder,
    RelatedRecord,
    SavedBinding,
    BindingConflict,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct IdentifierComparison {
    scheme: String,
    local: String,
    provider: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct MatchAssessment {
    id: Uuid,
    kind: String,
    local_title: String,
    display_title: Option<String>,
    provider_id: Option<Uuid>,
    /// A binding can exist before the full document is available.
    downloaded: bool,
    state: Option<String>,
    last_error: Option<String>,
    parent_id: Option<Uuid>,
    /// The item with a pending decision, otherwise the first unresolved ancestor.
    review_id: Uuid,
    confidence: MatchConfidence,
    reasons: Vec<MatchReason>,
    identifiers: Vec<IdentifierComparison>,
    embedded_titles: Vec<String>,
    sidecar_titles: Vec<String>,
    /// Why a fingerprint bound the current record. Null for other matches.
    fingerprint: Option<FingerprintMatch>,
}

#[derive(sqlx::FromRow)]
struct Item {
    kind: String,
    title: String,
    display_title: Option<String>,
    parent_id: Option<Uuid>,
    missing_parent: Option<Uuid>,
    missing_root: Option<Uuid>,
    provider_id: Option<Uuid>,
    downloaded: bool,
    state: Option<String>,
    last_error: Option<String>,
    chosen: bool,
    acoustic: bool,
    fingerprint_available: bool,
    shared_file: bool,
    music_ids: Vec<String>,
    ordered: bool,
    number: Option<i32>,
}

/// Check only files shared by multiple episodes. Reuse the same segment
/// evidence as the matcher so a conflict can be found before opening a row.
pub(super) async fn shared_conflicts(
    pool: &PgPool,
    library: Uuid,
    item: Option<Uuid>,
) -> sqlx::Result<Vec<Uuid>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "WITH shared AS MATERIALIZED (
            SELECT file_id FROM entity_files WHERE library_id=$1
              AND EXISTS (SELECT FROM libraries WHERE id=$1 AND kind IN ('tv','anime'))
            GROUP BY file_id HAVING count(*) BETWEEN 2 AND 16
         ) SELECT DISTINCT e.id,e.display_title FROM shared s
           JOIN entity_files l ON l.file_id=s.file_id AND l.library_id=$1
           JOIN entities e ON e.id=l.entity_id AND e.available AND e.kind='episode'
           JOIN entity_metadata m ON m.entity_id=e.id AND m.document_key IS NOT NULL
           WHERE e.display_title IS NOT NULL AND ($2::uuid IS NULL OR e.id=$2)",
    )
    .bind(library)
    .bind(item)
    .fetch_all(pool)
    .await?;
    let ids: Vec<_> = rows.iter().map(|(id, _)| *id).collect();
    let titles = parts::titles(pool, &ids).await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, title)| {
            titles
                .get(&id)?
                .iter()
                .any(|text| !parts::same_title(text, &title))
                .then_some(id)
        })
        .collect())
}

pub(super) async fn read(
    _: Admin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<MatchAssessment>> {
    let item: Item = sqlx::query_as(
        "SELECT e.kind,e.title,e.display_title,e.parent_id,
            CASE WHEN pm.provider_entity_key IS NULL THEN p.id END missing_parent,
            CASE WHEN gm.provider_entity_key IS NULL THEN g.id END missing_root,
            m.provider_entity_key provider_id,m.document_key IS NOT NULL downloaded,
            m.match_state state,m.last_error,
            coalesce(split_part(m.review_choice_key,':',1) IN ('entity','select'),false) chosen,
            coalesce(m.review_choice_key LIKE 'fingerprint:%',false) acoustic,
            e.kind='track' AND e.duration_ms BETWEEN 1000 AND 86400000 AND EXISTS (
                SELECT FROM entity_files link JOIN library_files f ON f.id=link.file_id
                JOIN sonic_analysis a ON a.file_id=f.id WHERE link.entity_id=e.id AND f.status='ok'
                  AND NOT f.rescan_needed AND octet_length(a.fingerprint) BETWEEN 64 AND 65536
                  AND octet_length(a.fingerprint)%4=0) fingerprint_available,
            e.kind='episode' AND EXISTS (
                SELECT FROM entity_files link JOIN library_files f ON f.id=link.file_id
                JOIN entity_files other ON other.file_id=f.id AND other.entity_id<>e.id
                JOIN entities sibling ON sibling.id=other.entity_id AND sibling.available
                WHERE link.entity_id=e.id AND f.class='primary' AND f.status='ok'
                  AND sibling.kind='episode') shared_file,
            coalesce(tv.episode_order='thexem' OR pm.season_order='absolute',false) ordered,
            ARRAY(SELECT d.value FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id AND d.ordinal<10000
                  AND d.key IN ('musicbrainz','musicbrainz_release')) music_ids,
            ep.episode_number number
         FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
         LEFT JOIN entities p ON p.id=e.parent_id AND p.available AND p.library_id=l.id
         LEFT JOIN entities g ON g.id=p.parent_id AND g.available AND g.library_id=l.id
         LEFT JOIN entity_specs tv ON tv.kind='series' AND tv.id=g.id LEFT JOIN entity_specs ep ON ep.kind='episode' AND ep.id=e.id
         LEFT JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
         LEFT JOIN entity_metadata gm ON gm.entity_id=g.id WHERE e.id=$1 AND e.available",
    )
    .bind(id)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(hidden)?;
    let mut identifiers: Vec<IdentifierComparison> = sqlx::query_as(
        "SELECT DISTINCT d.key scheme,d.value local,p.value provider FROM entity_fields d
         JOIN entity_fields p ON d.field_type='detail' AND p.field_type='detail' AND p.entity_id=d.entity_id AND p.key=d.key AND p.ordinal=10000
         WHERE d.entity_id=$1 AND d.ordinal<10000
           AND d.key IN ('imdb','tmdb','tvdb','tvmaze','anidb','musicbrainz','apple','deezer')
         ORDER BY 1,2,3",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    identifiers.retain(|pair| {
        pair.scheme != "musicbrainz" || crate::metadata::tag_mbid(&pair.local).is_some()
    });
    if item.kind == "artist" && item.downloaded
        && !identifiers.iter().any(|pair| pair.scheme == "musicbrainz")
        && let Some(tag) = crate::metadata::performer(&pool, id).await?
        && let Some(provider) = sqlx::query_scalar::<_, String>(
            "SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='musicbrainz' AND ordinal=10000",
        ).bind(id).fetch_optional(&pool).await?
    {
        identifiers.push(IdentifierComparison {
            scheme: "musicbrainz".into(), local: tag.to_string(), provider,
        });
    }
    let mut embedded_titles = Vec::new();
    let mut sidecar_titles: Vec<String> = Vec::new();
    if item.kind == "episode" {
        if let Some(titles) = parts::titles(&pool, &[id]).await?.remove(&id) {
            embedded_titles.extend(titles);
        }
        // A shared NFO normally identifies the first episode only. Its file-level
        // identifiers cannot corroborate or contradict each individual slot.
        let sidecars: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "WITH nfos AS MATERIALIZED (
                SELECT n.id FROM entity_files link
                JOIN library_files f ON f.id=link.file_id AND f.status='ok' AND f.class='primary'
                JOIN library_files n ON n.library_path_id=f.library_path_id AND n.status='ok'
                  AND n.class='sidecar' AND n.path=left(f.path,length(f.path)-strpos(reverse(f.path),'.'))||'.nfo'
                WHERE link.entity_id=$1 ORDER BY n.id LIMIT 8
             ) SELECT DISTINCT substr(d.key,5),left(d.value,512),p.value
               FROM nfos n JOIN file_details d ON d.file_id=n.id AND d.ordinal=0
               LEFT JOIN entity_fields p ON p.field_type='detail' AND p.entity_id=$1 AND p.key=substr(d.key,5) AND p.ordinal=10000
               WHERE d.key='nfo_title' OR (NOT $2 AND d.key IN ('nfo_tvdb','nfo_imdb','nfo_tmdb','nfo_tvmaze')
                 AND EXISTS (SELECT FROM file_details k WHERE k.file_id=n.id AND k.key='nfo_kind'
                   AND k.ordinal=0 AND k.value='episodedetails')) ORDER BY 1,2,3",
        ).bind(id).bind(item.shared_file).fetch_all(&pool).await?;
        for (scheme, local, provider) in sidecars {
            if scheme == "title" {
                sidecar_titles.push(local);
            } else if let Some(provider) = provider
                && !identifiers
                    .iter()
                    .any(|pair| pair.scheme == scheme && pair.local == local)
            {
                identifiers.push(IdentifierComparison {
                    scheme,
                    local,
                    provider,
                });
            }
        }
    }
    let fingerprint = fingerprint_matches(&pool, &[id]).await?.remove(&id);
    let acoustic = item.acoustic || fingerprint.is_some();
    let mut reasons = Vec::new();
    if item
        .music_ids
        .iter()
        .any(|value| crate::metadata::tag_mbid(value).is_none())
    {
        reasons.push(MatchReason::IgnoredMusicbrainzId);
    }
    let mut conflict = item
        .last_error
        .as_deref()
        .is_some_and(|code| code == "binding_conflict" || code.starts_with("store_"));
    if conflict {
        reasons.push(MatchReason::BindingConflict);
    }
    let standalone = matches!(
        item.state.as_deref(),
        Some("needs_review" | "queued" | "pending")
    );
    if item.chosen {
        reasons.push(MatchReason::ManualChoice);
    } else if acoustic {
        reasons.push(MatchReason::AcousticFingerprint);
    } else if item.provider_id.is_none() && item.fingerprint_available && !standalone {
        reasons.push(MatchReason::FingerprintAvailable);
    }
    if item.shared_file {
        reasons.push(MatchReason::SharedFile);
    }
    let generic = item
        .number
        .is_some_and(|n| item.title == format!("Episode {n}"));
    let mut supported = false;
    let matched = item.provider_id.is_some();
    if matched && !identifiers.is_empty() {
        if identifiers.iter().any(|pair| pair.local != pair.provider) {
            conflict = true;
            reasons.push(MatchReason::ConflictingId);
        }
        if identifiers.iter().any(|pair| pair.local == pair.provider) {
            reasons.push(MatchReason::MatchingId);
        }
    }
    if matched
        && item.downloaded
        && let Some(title) = item.display_title.as_deref()
    {
        if !generic && parts::same_title(title, &item.title) {
            reasons.push(MatchReason::TitleAgrees);
            supported = true;
        }
        if !embedded_titles.is_empty() {
            if embedded_titles
                .iter()
                .all(|text| parts::same_title(text, title))
            {
                reasons.push(MatchReason::EmbeddedTitleAgrees);
                supported = true;
            } else {
                reasons.push(MatchReason::EmbeddedTitleConflict);
                conflict = true;
            }
        }
        if !sidecar_titles.is_empty() {
            if sidecar_titles.iter().all(|text| {
                parts::same_title(text, title)
                    || text.split(" / ").any(|part| parts::same_title(part, title))
            }) {
                reasons.push(MatchReason::SidecarAgrees);
                supported = true;
            } else {
                reasons.push(MatchReason::SidecarConflict);
                conflict = true;
            }
        }
    }
    let mut review_id = id;
    let confidence = if !matched {
        let ancestor = item.missing_root.or(item.missing_parent);
        if let Some(parent) = ancestor {
            // A standalone lookup can offer candidates even on an unmatched album.
            if !standalone {
                review_id = parent;
            }
            reasons.push(if item.kind == "episode" && item.missing_root.is_some() {
                MatchReason::MissingSeries
            } else {
                MatchReason::MissingParent
            });
        }
        reasons.push(match item.state.as_deref() {
            Some("failed") => MatchReason::LookupFailed,
            Some("needs_review") => MatchReason::NeedsSelection,
            Some("pending" | "queued") => MatchReason::Pending,
            Some(_) => MatchReason::NoCandidate,
            None if item.parent_id.is_some() => MatchReason::RelatedRecord,
            None => MatchReason::NoLookup,
        });
        MatchConfidence::Unmatched
    } else {
        if item.kind == "episode" {
            reasons.push(if item.ordered {
                MatchReason::SeriesOrder
            } else {
                MatchReason::NumberedSlot
            });
        } else if item.parent_id.is_some() {
            reasons.push(MatchReason::RelatedRecord);
        } else {
            reasons.push(MatchReason::SavedBinding);
        }
        if conflict {
            MatchConfidence::Conflicting
        } else if !identifiers.is_empty() {
            MatchConfidence::VerifiedIds
        } else if supported || item.ordered || item.chosen || acoustic {
            MatchConfidence::Supported
        } else if generic {
            MatchConfidence::PositionOnly
        } else {
            MatchConfidence::Unverified
        }
    };
    Ok(Json(MatchAssessment {
        id,
        kind: item.kind,
        local_title: item.title,
        display_title: item.display_title,
        provider_id: item.provider_id,
        downloaded: item.downloaded,
        state: item.state,
        last_error: item.last_error,
        parent_id: item.parent_id,
        review_id,
        confidence,
        reasons,
        identifiers,
        embedded_titles,
        sidecar_titles,
        fingerprint,
    }))
}
