//! Shared guard for applying worker results after remote I/O.
use super::Tx;
use heya_metadata_client::Error;
use sqlx::PgPool;
use uuid::Uuid;

/// Libraries that have metadata lookups on, as `l`.
pub(super) const ACTIVE_LIBRARIES: &str = "libraries l
    JOIN libraries_config cfg ON cfg.library_id=l.id AND cfg.library_path_id IS NULL
      AND cfg.key='metadata_lookups' AND cfg.value='true' AND l.removed_at IS NULL";

pub(super) const ACTIVE: &str = "JOIN entities e ON e.id=m.entity_id
    JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
    JOIN libraries_config cfg ON cfg.library_id=l.id AND cfg.library_path_id IS NULL
      AND cfg.key='metadata_lookups' AND cfg.value='true'";

pub(super) enum Lane {
    Any,
    Track,
    Parent,
    Receipt,
    Update,
    Season,
    Episode,
    Other,
}

#[derive(sqlx::FromRow)]
pub(super) struct Job {
    pub id: Uuid,
    pub version: String,
    pub match_state: String,
    pub provider: Option<Uuid>,
    pub language: Option<String>,
    pub document_key: Option<String>,
    pub review_choice_key: Option<String>,
    pub attempts: i32,
    pub last_error: Option<String>,
    pub lookup_request_key: Option<Uuid>,
    pub refresh_request_key: Option<Uuid>,
    pub lookup_retry_key: Option<Uuid>,
}

impl Job {
    const FIELDS: &str = "m.entity_id AS id,m.xmin::text AS version,m.match_state,
        m.provider_entity_key AS provider,m.language,m.document_key,m.review_choice_key,m.attempts,m.last_error,
        m.lookup_request_key,m.refresh_request_key,m.lookup_retry_key";

    /// A bound item whose record was never read.
    const FIRST: &str = "m.refresh_request_key IS NULL AND m.document_key IS NULL";

    /// One row of an available item whose library has lookups on.
    pub(super) async fn find(pool: &PgPool, id: Uuid) -> sqlx::Result<Self> {
        let sql = format!(
            "SELECT {} FROM entity_metadata m {ACTIVE} WHERE e.id=$1 AND e.available",
            Self::FIELDS
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_one(pool)
            .await
    }

    pub async fn due(pool: &PgPool, state: &str, limit: i64) -> sqlx::Result<Vec<Self>> {
        Self::due_in_lane(pool, state, limit, Lane::Any).await
    }

    pub(super) async fn due_in_lane(
        pool: &PgPool,
        state: &str,
        limit: i64,
        lane: Lane,
    ) -> sqlx::Result<Vec<Self>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Kinds that have a queue of their own, and what else a row must have.
        let (kinds, filter): (&[&str], &str) = match lane {
            Lane::Any | Lane::Track => (&[], "true"),
            Lane::Receipt => (&[], "m.refresh_request_key IS NOT NULL"),
            Lane::Update => (
                &[],
                "m.refresh_request_key IS NULL AND m.document_key IS NOT NULL",
            ),
            Lane::Parent => (
                &[
                    "movie",
                    "series",
                    "season",
                    "episode",
                    "artist",
                    "album",
                    "book",
                    "audiobook",
                ],
                "true",
            ),
            Lane::Season => (&["season"], Self::FIRST),
            Lane::Episode => (&["episode"], Self::FIRST),
            Lane::Other => (
                &[
                    "movie",
                    "series",
                    "artist",
                    "album",
                    "track",
                    "book",
                    "audiobook",
                ],
                Self::FIRST,
            ),
        };
        // Start with due metadata rows before checking which libraries allow lookups.
        // The client keeps to the service's limits. An item that met a busy
        // store waits by itself and holds up no other.
        let due = "m.match_state=$1 AND m.next_retry_at<=now()";
        let allowed = "ANY(ARRAY(
                SELECT l.id FROM libraries l JOIN libraries_config cfg ON cfg.library_id=l.id
                  AND cfg.library_path_id IS NULL AND cfg.key='metadata_lookups' AND cfg.value='true'
                WHERE l.removed_at IS NULL))";
        let fields = Self::FIELDS;
        let oldest = "ORDER BY m.next_retry_at,m.entity_id LIMIT";
        let sql = match lane {
            // Songs whose album is settled go first: its track list answers
            // most of them without a lookup. A few of the others go along, in
            // case an album stays behind. Very many songs can be due, so each
            // song and each album is looked up once.
            Lane::Track => format!(
                "WITH waiting AS MATERIALIZED (
                    SELECT m.entity_id,m.next_retry_at,e.parent_id FROM entity_metadata m
                    JOIN entities e ON e.id=m.entity_id AND e.available
                    WHERE m.kind='track' AND {due} AND e.library_id={allowed} {oldest} 50000),
                marked AS MATERIALIZED (
                    SELECT w.entity_id,w.next_retry_at,album.entity_id IS NOT NULL AS early
                    FROM waiting w LEFT JOIN entity_metadata album
                      ON album.entity_id=w.parent_id AND album.kind='album'
                      AND album.match_state IN ('queued','pending')),
                taken AS (
                    (SELECT * FROM marked WHERE NOT early ORDER BY next_retry_at,entity_id LIMIT $2)
                    UNION ALL
                    (SELECT * FROM marked WHERE early ORDER BY next_retry_at,entity_id LIMIT least($2,8)))
                SELECT {fields} FROM taken JOIN entity_metadata m USING (entity_id)
                ORDER BY taken.early,taken.next_retry_at,m.entity_id LIMIT $2"
            ),
            _ if !kinds.is_empty() => format!(
                "SELECT next.* FROM unnest($3::text[]) k(kind) CROSS JOIN LATERAL (
                    SELECT {fields},m.next_retry_at FROM entity_metadata m
                    WHERE m.kind=k.kind AND {due} AND {filter}
                      AND (SELECT e.library_id FROM entities e
                           WHERE e.id=m.entity_id AND e.available) = {allowed} {oldest} $2) next
                ORDER BY next.next_retry_at,next.id LIMIT $2"
            ),
            _ => format!(
                "SELECT {fields} FROM entity_metadata m
                WHERE {due} AND ({filter})
                  AND (SELECT e.library_id FROM entities e
                       WHERE e.id=m.entity_id AND e.available) = {allowed} {oldest} $2"
            ),
        };
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(state)
            .bind(limit);
        if !kinds.is_empty() {
            query = query.bind(kinds);
        }
        query.fetch_all(pool).await
    }

    // A bundle is a source of documents, never authority to add local titles.
    // Only hydrate children the normal matcher has actually bound and queued.
    pub(super) async fn bound_children(
        pool: &PgPool,
        parents: &[Uuid],
        published: &[Uuid],
    ) -> sqlx::Result<Vec<Self>> {
        let sql = format!(
            "SELECT {} FROM entity_metadata m {ACTIVE}
            WHERE e.available AND e.parent_id=ANY($1) AND m.provider_entity_key=ANY($2)
              AND m.match_state='ready' AND m.document_key IS NULL AND m.next_retry_at<=now()
              AND m.refresh_request_key IS NULL AND m.review_choice_key IS NULL
              AND m.dismissed_fingerprint IS NULL AND m.last_error IS NULL
            ORDER BY e.id LIMIT 96",
            Self::FIELDS
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(parents)
            .bind(published)
            .fetch_all(pool)
            .await
    }

    pub async fn series(pool: &PgPool, id: Uuid) -> sqlx::Result<Self> {
        let sql = format!(
            "SELECT {} FROM entity_metadata m {ACTIVE} WHERE e.id=$1 AND e.available
            AND e.kind='series' AND m.match_state='ready' AND m.document_key IS NOT NULL",
            Self::FIELDS
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_one(pool)
            .await
    }

    /// An explicit series backfill can use already published seasons to retry
    /// episode matching without disturbing any in-flight replacement or error.
    pub(super) async fn saved_seasons(
        pool: &PgPool,
        series: Uuid,
        published: &[Uuid],
    ) -> sqlx::Result<Vec<Self>> {
        let sql = format!(
            "SELECT {} FROM entity_metadata m {ACTIVE}
            WHERE e.available AND e.parent_id=$1 AND e.kind='season'
              AND m.provider_entity_key IS NOT NULL AND m.match_state='ready'
              AND (m.provider_entity_key=ANY($2) OR (m.document_key IS NOT NULL AND EXISTS (
                  SELECT FROM entities ep LEFT JOIN entity_metadata em ON em.entity_id=ep.id
                  WHERE ep.parent_id=e.id AND ep.available AND ep.kind='episode'
                    AND (em.entity_id IS NULL OR (em.match_state='no_match'
                      AND em.provider_entity_key IS NULL AND em.dismissed_fingerprint IS NULL
                      AND em.review_choice_key IS NULL))
              )))
              AND m.refresh_request_key IS NULL AND m.dismissed_fingerprint IS NULL
              AND m.last_error IS NULL AND (m.next_retry_at IS NULL OR m.next_retry_at<=now())
            ORDER BY e.id LIMIT 96",
            Self::FIELDS
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(series)
            .bind(published)
            .fetch_all(pool)
            .await
    }

    /// A targeted repair can revisit children that were compared against the
    /// display slot as though it were a provider ID. Never reset a pending receipt.
    pub async fn mapped_children(pool: &PgPool, series: Uuid) -> sqlx::Result<Vec<Self>> {
        let sql = format!("SELECT {} FROM entity_metadata m {ACTIVE}
            JOIN entities p ON p.id=e.parent_id
            JOIN tv_series s ON s.id=CASE e.kind WHEN 'episode' THEN p.parent_id ELSE p.id END
            WHERE s.id=$1 AND (s.episode_order='thexem' OR (s.anime AND m.last_error='binding_conflict'))
              AND e.available
              AND e.kind IN ('season','episode') AND m.match_state='ready'
              AND m.provider_entity_key IS NOT NULL AND m.document_key IS NULL
              AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
              AND (m.last_error='binding_conflict' OR (m.last_error IS NULL AND m.next_retry_at<=now()))
            ORDER BY m.next_retry_at NULLS FIRST,e.id LIMIT 16", Self::FIELDS);
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(series)
            .fetch_all(pool)
            .await
    }

    pub async fn for_receipt(pool: &PgPool, receipt: Uuid) -> sqlx::Result<Vec<Self>> {
        let sql = format!(
            "SELECT {} FROM entity_metadata m {ACTIVE} WHERE e.available
            AND m.match_state='pending' AND m.lookup_request_key=$1 ORDER BY m.entity_id",
            Self::FIELDS
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(receipt)
            .fetch_all(pool)
            .await
    }

    pub async fn lock(&self, tx: &mut Tx<'_>) -> sqlx::Result<bool> {
        // A scan locks the library before its entities. Keep that order.
        let library = sqlx::query(
            "SELECT l.id FROM libraries l JOIN entities e ON e.library_id=l.id
             WHERE e.id=$1 AND l.removed_at IS NULL FOR SHARE OF l",
        )
        .bind(self.id)
        .fetch_optional(&mut **tx)
        .await?;
        if library.is_none() {
            return Ok(false);
        }
        // Catalog publication also locks the entity before changing its evidence.
        let entity = sqlx::query_scalar::<_, Uuid>(
            "SELECT e.id FROM entities e JOIN libraries l ON l.id=e.library_id
             JOIN libraries_config cfg ON cfg.library_id=l.id AND cfg.library_path_id IS NULL
               AND cfg.key='metadata_lookups' AND cfg.value='true'
             WHERE e.id=$1 AND e.available AND l.removed_at IS NULL
             FOR UPDATE OF e FOR SHARE OF l,cfg",
        )
        .bind(self.id)
        .fetch_optional(&mut **tx)
        .await?;
        if entity.is_none() {
            return Ok(false);
        }
        sqlx::query_scalar::<_, String>(
            "SELECT xmin::text FROM entity_metadata WHERE entity_id=$1 FOR UPDATE",
        )
        .bind(self.id)
        .fetch_optional(&mut **tx)
        .await
        .map(|row| row.as_deref() == Some(self.version.as_str()))
    }
}

/// Group items by series, in the order they first appear. One group runs in
/// that order. Different groups can run side by side. A song, an album and an
/// artist each form their own group.
pub(super) async fn families<T>(
    pool: &PgPool,
    items: Vec<T>,
    id: impl Fn(&T) -> Uuid,
) -> sqlx::Result<Vec<Vec<T>>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = items.iter().map(&id).collect();
    let roots: std::collections::HashMap<Uuid, Uuid> = sqlx::query_as(
        "SELECT e.id,CASE WHEN e.kind IN ('track','album') THEN e.id
             ELSE coalesce(g.id,p.id,e.id) END FROM entities e
         LEFT JOIN entities p ON p.id=e.parent_id
         LEFT JOIN entities g ON g.id=p.parent_id WHERE e.id=ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut slots = std::collections::HashMap::new();
    let mut groups: Vec<Vec<T>> = Vec::new();
    for item in items {
        let own = id(&item);
        let root = roots.get(&own).copied().unwrap_or(own);
        let slot = *slots.entry(root).or_insert(groups.len());
        if slot == groups.len() {
            groups.push(Vec::new());
        }
        groups[slot].push(item);
    }
    Ok(groups)
}

/// Run every group to its end and report the first failure afterwards. Two
/// groups can meet on a shared contributor or credit. The database then stops
/// one of them, and its job stays due for the next tick.
pub(super) async fn run_groups<F>(groups: Vec<F>, width: usize) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>>,
{
    use futures_util::StreamExt;
    let mut running = futures_util::stream::iter(groups).buffer_unordered(width);
    let mut failed = Ok(());
    while let Some(result) = running.next().await {
        let Err(error) = result else { continue };
        let collided = error
            .downcast_ref::<sqlx::Error>()
            .and_then(|error| error.as_database_error())
            .and_then(|error| error.code())
            .is_some_and(|code| matches!(code.as_ref(), "23505" | "40001" | "40P01"));
        // Nor does one answer that did not come stop the matching of the rest.
        let unanswered = matches!(error.downcast_ref::<Error>(),
            Some(Error::Service { code, .. }) if code == "request_timeout");
        if collided || unanswered {
            tracing::warn!(%error, "metadata job will be retried");
        } else if failed.is_ok() {
            failed = Err(error);
        }
    }
    failed
}

pub(super) fn away(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| match cause.downcast_ref::<Error>() {
            Some(Error::Transport(failure)) => failure.is_connect(),
            Some(Error::Service { status, .. }) => matches!(status, 502..=504),
            _ => false,
        })
}

pub(super) fn transient(err: &Error) -> bool {
    if matches!(err, Error::Service { code, .. } if matches!(code.as_str(),
        "invalid_response" | "invalid_parameters" | "operator_retry_required"
        | "identity_conflict" | "credentials_rejected" | "provider_disabled"))
    {
        return false;
    }
    matches!(
        err,
        Error::Transport(_)
            | Error::Timeout(_)
            | Error::Service {
                status: 408 | 429 | 500..=599,
                ..
            }
    )
}

pub(super) fn code(err: &Error) -> &str {
    match err {
        Error::Service { code, .. } => code,
        Error::Protocol => "invalid_response",
        Error::Timeout(_) => "timeout",
        Error::Transport(_) => "service_unavailable",
        _ => "configuration_error",
    }
}

pub(super) async fn failure(
    pool: &PgPool,
    job: &Job,
    code: &str,
    retryable: bool,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    if !job.lock(&mut tx).await? {
        return Ok(());
    }
    // The provider accepted no work. Preserve the error budget for actual
    // attempts and retry admission on the existing queue cooldown.
    let refused = code == "lookup_rate_limited" && job.match_state == "queued";
    // A service that cannot be reached, as while it restarts, was asked nothing.
    let busy = retryable
        && (refused
            // The provider rests. The item waits until it is back.
            || code == "provider_paused"
            || code == "service_unavailable"
            // So many requests that the service held them all back.
            || code == "too_many_requests"
            || code == "queue_full"
                && job.match_state == "ready"
                && job.refresh_request_key.is_none());
    let retry = retryable && (busy || job.attempts < 6);
    let reason = if retryable && !retry {
        format!("retry_exhausted_{code}")
    } else {
        code.to_owned()
    };
    // A refused lookup pauses every queued one, and the service's queue drains
    // within seconds.
    let delay = if matches!(code, "queue_full" | "rate_limited" | "provider_paused") {
        300
    } else {
        30
    };
    sqlx::query(
        "UPDATE entity_metadata SET
        match_state=CASE WHEN $2 OR match_state='ready' THEN match_state ELSE 'failed' END,
        last_error=CASE WHEN $2 AND last_error='catalog_stream_reset' THEN last_error ELSE $3 END,
        attempts=CASE WHEN $5 THEN attempts ELSE least(attempts,30)+1 END,
        refresh_request_key=CASE WHEN $2 THEN refresh_request_key END,
        next_retry_at=CASE WHEN $2 THEN now()+make_interval(secs=>CASE WHEN $6 THEN $4
            ELSE greatest($4,30*(1<<least(attempts,6))) END) END
        WHERE entity_id=$1",
    )
    .bind(job.id)
    .bind(retry)
    .bind(reason)
    .bind(delay)
    .bind(busy)
    .bind(refused)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}
