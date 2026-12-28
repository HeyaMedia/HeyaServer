//! One zip for a support request: the diagnostics report, settings, libraries,
//! jobs, database sizes and the recent log. Every value is a named field. Never
//! serialize a whole table or a `config` row that is not listed here.
use std::io::{Cursor, Write};

use axum::{
    http::header,
    response::{IntoResponse, Response},
};
use regex::{Captures, Regex};
use serde_json::json;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::*;
use crate::{diagnostics, http::openapi::media_types, jobs, journal, scheduler, scrobble};

/// Server settings without secrets. Work window keys are added to these.
const SERVER_SETTINGS: &[&str] = &[
    "scan_schedule",
    "scan_enabled",
    "cleanup_schedule",
    "clean_up_schedule",
    "clean_up_enabled",
    "edges_schedule",
    "edges_enabled",
    "missing_days",
    "cleanup_enabled",
    "metadata_schedule",
    "metadata_enabled",
    "sonic_schedule",
    "sonic_enabled",
    "video_cache_bytes",
    "video_jobs",
    "video_engine",
    "video_prepare",
    "sonic_tracks",
    "sonic_memory_gb",
    "online_markers",
    "lyrics_sources",
    "lyrics_words_first",
    "translators",
    "translation_month",
    "translation_day",
    "ai_enabled",
    "ai_cents_per_month",
    "ai_model_assistant",
    "ai_model_titles",
    "ai_model_tonight",
    "ai_model_recap",
    "ai_model_covers",
    "ai_model_host",
    "ai_model_host_words",
    "ai_model_tidy",
    "ai_off_assistant",
    "ai_off_titles",
    "ai_off_tonight",
    "ai_off_recap",
    "ai_off_covers",
    "ai_off_host",
    "ai_off_host_words",
    "ai_off_tidy",
    "subtitle_downloads_day",
    "lan_announcement",
    "secure_connections",
    "rating_country",
    "workers_default",
    "workers_markers",
    "workers_library",
    "workers_library_processing",
    "workers_audio_preparation",
    "workers_video_preparation",
    "workers_artwork",
    "workers_beside",
    "workers_sonic_levels",
    "workers_sonic_now",
    "workers_on_screen",
    "workers_maintenance",
];

const LIBRARY_SETTINGS: &[&str] = &[
    "scheduled_scans",
    "metadata_lookups",
    "sonic_scheduled",
    "watch",
    "marker_detection",
    "use_local_data",
    "auto_collections",
    "on_screen",
    "save_pictures",
    "save_nfo",
    "metadata_refresh_days",
    "metadata_language",
];

/// The bundle says whether each one is set, never its value.
const ENVIRONMENT: &[&str] = &[
    "HEYA_DATABASE_URL",
    "HEYA_DATA_DIR",
    "HEYA_METADATA_URL",
    "HEYA_METADATA_TOKEN",
    "HEYA_SERVER_NAME",
    "HEYA_ADMIN_NAME",
    "HEYA_ADMIN_PASSWORD",
    "HEYA_LIBRARIES",
    "HEYA_MIN_FREE_MIB",
    "HEYA_VIDEO_PREPARE",
    "HEYA_VIDEO_CACHE_BYTES",
    "HEYA_ARTWORK_CACHE_BYTES",
    "HEYA_LISTENBRAINZ_URL",
    "HEYA_LASTFM_URL",
    "RUST_LOG",
];

const README: &str = "Heya support bundle

report.json     version, build, the diagnostics report and server processes
settings.json   server settings, schedules, log level and which variables are set
libraries.json  library names, kinds, settings and counts
jobs.json       queues, job counts and scheduled task results
database.json   database size, largest tables and the last vacuum
log.txt         the recent log of the process that made this bundle

The bundle has no tokens, passwords, keys, database address, SMB credentials,
sessions or email addresses. Library folders are not listed. The log can contain
file paths, media titles, host and share names and account names. Read it before
you share the bundle.
";

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/support-bundle",
        get_with(bundle, |op| {
            admin(op, "adminSupportBundle")
                .summary("Download a zip for a support request, without secrets")
                .response_with::<200, Vec<u8>, _>(|r| media_types(r, &["application/zip"]))
        }),
    )
}

#[derive(Serialize, sqlx::FromRow)]
struct Process {
    role: String,
    version: String,
    started_at: crate::Timestamp,
    last_heartbeat_at: crate::Timestamp,
    cpu_percent: Option<f32>,
    resident_bytes: Option<i64>,
    total_bytes: Option<i64>,
    available_bytes: Option<i64>,
    video_jobs: Option<i32>,
    metadata_configured: bool,
}

#[derive(Serialize, sqlx::FromRow)]
struct Library {
    id: Uuid,
    name: String,
    kind: String,
    folders: i64,
    smb_folders: i64,
    files: i64,
    bytes: i64,
    missing_files: i64,
    invalid_files: i64,
    items: Value,
    settings: Value,
}

#[derive(Serialize, sqlx::FromRow)]
struct JobCount {
    queue: String,
    kind: String,
    state: String,
    jobs: i64,
    latest: Option<crate::Timestamp>,
}

#[derive(Serialize, sqlx::FromRow)]
struct TaskCount {
    task: String,
    outcome: String,
    runs: i64,
    latest: Option<crate::Timestamp>,
}

async fn bundle(actor: Admin, State(pool): State<PgPool>) -> Result<Response> {
    let redactor = Redactor::from_environment()?;
    let generated_at = chrono::Utc::now();

    let processes: Vec<Process> = sqlx::query_as(
        "SELECT role,version,started_at,last_heartbeat_at,cpu_percent,resident_bytes,
                total_bytes,available_bytes,video_jobs,metadata_configured
         FROM service_status ORDER BY last_heartbeat_at DESC LIMIT 100",
    )
    .fetch_all(&pool)
    .await?;
    let report = json!({
        "generated_at": generated_at,
        "build": {
            "version": crate::VERSION,
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            "os": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
        },
        "diagnostics": diagnostics::report(&pool).await?,
        "processes": processes,
    });

    let mut keys: Vec<String> = SERVER_SETTINGS.iter().map(|key| (*key).into()).collect();
    keys.extend(
        scheduler::window::KINDS
            .iter()
            .map(|(kind, _)| format!("window_{kind}")),
    );
    let stored: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,value FROM config WHERE account_id IS NULL AND key=ANY($1) ORDER BY key",
    )
    .bind(keys)
    .fetch_all(&pool)
    .await?;
    let engine = jobs::settings::load(&pool)
        .await
        .map_err(ApiError::unavailable)?;
    let (level, level_overridden) = journal::level();
    let settings = json!({
        "stored": stored.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
        "engine": {
            "video_cache_bytes": engine.video_cache_bytes,
            "video_jobs": engine.video_jobs,
            "video_engine": engine.video_engine,
            "prepare_all": engine.prepare_all,
            "sonic_tracks": engine.sonic_tracks,
            "sonic_memory_gb": engine.sonic_memory_gb,
        },
        "schedules": scheduler::schedules(&pool).await?,
        "log": { "level": level, "overridden": level_overridden },
        "lastfm_configured": scrobble::lastfm::configured(&pool).await?,
        "environment_set": ENVIRONMENT
            .iter()
            .filter(|name| std::env::var_os(name).is_some())
            .collect::<Vec<_>>(),
    });

    let mut libraries: Vec<Library> = sqlx::query_as(
        "SELECT l.id,l.name,l.kind,
            (SELECT count(*) FROM library_paths p WHERE p.library_id=l.id) AS folders,
            (SELECT count(*) FROM libraries_config c
              WHERE c.library_id=l.id AND c.key='share_type' AND c.value='smb') AS smb_folders,
            f.files,f.bytes,f.missing_files,f.invalid_files,
            (SELECT coalesce(jsonb_object_agg(kind,n),'{}') FROM
               (SELECT kind,count(*) AS n FROM entities WHERE library_id=l.id GROUP BY kind) k) AS items,
            (SELECT coalesce(jsonb_object_agg(key,value),'{}') FROM libraries_config
              WHERE library_id=l.id AND library_path_id IS NULL AND key=ANY($1)) AS settings
         FROM libraries l CROSS JOIN LATERAL (
            SELECT count(*) FILTER (WHERE status<>'missing') AS files,
                coalesce(sum(size_bytes) FILTER (WHERE status<>'missing'),0)::bigint AS bytes,
                count(*) FILTER (WHERE status='missing') AS missing_files,
                count(*) FILTER (WHERE status IN ('error','encrypted')) AS invalid_files
            FROM library_files WHERE library_id=l.id) f
         WHERE l.removed_at IS NULL ORDER BY l.name",
    )
    .bind(LIBRARY_SETTINGS)
    .fetch_all(&pool)
    .await?;
    for library in &mut libraries {
        library.name = redactor.clean(&library.name);
    }

    let counts: Vec<JobCount> = sqlx::query_as(
        "SELECT queue,kind,state::text AS state,count(*) AS jobs,
                max(coalesce(finalized_at,attempted_at,created_at)) AS latest
         FROM river_job GROUP BY queue,kind,state ORDER BY queue,kind,state",
    )
    .fetch_all(&pool)
    .await?;
    let tasks: Vec<TaskCount> = sqlx::query_as(
        "SELECT task,coalesce(outcome,'unfinished') AS outcome,count(*) AS runs,
                max(finished_at) AS latest
         FROM task_runs GROUP BY 1,2 ORDER BY 1,2",
    )
    .fetch_all(&pool)
    .await?;
    let queue_state = json!({
        "queues": operations::queues(&pool).await?,
        "jobs": counts,
        "tasks": tasks,
    });
    let Json(database) = database::report(actor, State(pool)).await?;

    let mut log = String::new();
    let everything = journal::Wanted {
        least: journal::Severity::Debug,
        part: None,
        text: None,
    };
    for line in journal::read(&everything, None, None, None, usize::MAX)
        .into_iter()
        .rev()
    {
        let level = match line.level {
            journal::Severity::Error => "ERROR",
            journal::Severity::Warn => "WARN",
            journal::Severity::Info => "INFO",
            journal::Severity::Debug => "DEBUG",
        };
        let text = redactor.clean(&format!("{} {}", line.message, line.details));
        log.push_str(&format!(
            "{} {level} {}: {}\n",
            line.at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            line.source,
            text.trim_end().replace('\n', "\\n"),
        ));
    }

    let pretty = |value: &Value| serde_json::to_vec_pretty(value).map_err(ApiError::unavailable);
    let files = [
        ("README.txt", README.as_bytes().to_vec()),
        ("report.json", pretty(&report)?),
        ("settings.json", pretty(&settings)?),
        ("libraries.json", pretty(&json!(libraries))?),
        ("jobs.json", pretty(&queue_state)?),
        (
            "database.json",
            serde_json::to_vec_pretty(&database).map_err(ApiError::unavailable)?,
        ),
        ("log.txt", log.into_bytes()),
    ];
    let archive = tokio::task::spawn_blocking(move || zipped(&files))
        .await
        .map_err(ApiError::unavailable)?
        .map_err(ApiError::unavailable)?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"heya-support-{}.zip\"",
                    generated_at.format("%Y%m%d-%H%M%S")
                ),
            ),
        ],
        archive,
    )
        .into_response())
}

fn zipped(files: &[(&str, Vec<u8>)]) -> zip::result::ZipResult<Vec<u8>> {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, bytes) in files {
        archive.start_file(*name, options)?;
        archive.write_all(bytes)?;
    }
    Ok(archive.finish()?.into_inner())
}

/// Removes secrets from a log line or name. File paths, titles, host names and
/// account names can remain.
pub(super) struct Redactor {
    /// Secret values from the environment, removed wherever they occur.
    known: Vec<String>,
    url: Regex,
    scheme: Regex,
    pair: Regex,
    query: Regex,
    email: Regex,
    opaque: Regex,
}

impl Redactor {
    /// One that also knows the secrets of this process.
    pub(super) fn from_environment() -> Result<Self> {
        Self::new(std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }))
        .map_err(ApiError::unavailable)
    }

    /// Cleans a log line as the log routes send it out.
    pub(super) fn line(&self, message: &mut String, details: &mut String) {
        *message = self.clean(message);
        *details = self.clean(details);
    }

    fn new(
        environment: impl IntoIterator<Item = (String, String)>,
    ) -> std::result::Result<Self, regex::Error> {
        let mut known = Vec::new();
        for (name, value) in environment {
            if name == "HEYA_DATABASE_URL"
                && let Some(password) = value
                    .split_once("://")
                    .and_then(|(_, rest)| rest.rsplit_once('@'))
                    .and_then(|(user, _)| user.split_once(':'))
                    .map(|(_, password)| password.to_owned())
            {
                known.push(password);
            }
            if ["TOKEN", "SECRET", "PASSWORD", "API_KEY", "DATABASE_URL"]
                .iter()
                .any(|part| name.contains(part))
            {
                known.push(value);
            }
        }
        known.retain(|value| value.len() >= 6);
        known.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Ok(Self {
            known,
            url: Regex::new(r#"(?i)\b([a-z][a-z0-9+.-]*)://([^\s"'<>`]+)"#)?,
            scheme: Regex::new(r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]{16,}")?,
            pair: Regex::new(
                r#"(?i)\b([a-z_-]*(?:token|password|passwd|secret|api_?key|api_sig|ticket|session_?key|authorization|cookie|credential)[a-z_-]*|sk|pwd|session)(["']?\s*[=:]\s*)("(?:\\.|[^"\\])*"|(?:(?:bearer|basic|token)\s+)?[^\s,;&)}\]]+)"#,
            )?,
            query: Regex::new(r#"\?[A-Za-z0-9_.\[\]%-]+=[^\s"'<>]*"#)?,
            email: Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")?,
            opaque: Regex::new(r"[A-Za-z0-9_+-]{32,}={0,2}")?,
        })
    }

    fn clean(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for value in &self.known {
            text = text.replace(value.as_str(), "[redacted]");
        }
        let text = self.url.replace_all(&text, |found: &Captures| {
            let scheme = &found[1];
            if scheme.to_ascii_lowercase().starts_with("postgres") {
                return "[database URL]".to_owned();
            }
            let rest = &found[2];
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let (authority, tail) = rest.split_at(end);
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            match tail.find(['?', '#']) {
                Some(at) => format!("{scheme}://{host}{}?[redacted]", &tail[..at]),
                None => format!("{scheme}://{host}{tail}"),
            }
        });
        let text = self.pair.replace_all(&text, "${1}${2}[redacted]");
        let text = self.scheme.replace_all(&text, "${1} [redacted]");
        let text = self.query.replace_all(&text, "?[redacted]");
        let text = self.email.replace_all(&text, "[email]");
        self.opaque
            .replace_all(&text, |found: &Captures| {
                let word = &found[0];
                if opaque(word) {
                    "[redacted]".to_owned()
                } else {
                    word.to_owned()
                }
            })
            .into_owned()
    }
}

/// Whether a long word looks like a key rather than a name. UUIDs are IDs.
fn opaque(word: &str) -> bool {
    if word.len() == 36 && Uuid::parse_str(word).is_ok() {
        return false;
    }
    let mixed = word.bytes().any(|b| b.is_ascii_uppercase())
        && word.bytes().any(|b| b.is_ascii_lowercase())
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().filter(|b| matches!(b, b'_' | b'-')).count() <= 3;
    mixed || word.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_line_goes_out_without_its_secrets() {
        let redactor = Redactor::new([]).unwrap();
        let mut message = "could not read https://me:hunter2pass@host.test/feed".to_owned();
        let made_up = "abc123".repeat(2);
        let mut details = format!("token={made_up} url=http://host.test/a?user=me&sig=99");
        redactor.line(&mut message, &mut details);
        let line = format!("{message} {details}");
        for secret in ["hunter2pass", &made_up, "sig=99", "user=me"] {
            assert!(!line.contains(secret), "{secret} in {line}");
        }
        assert!(line.contains("host.test"), "{line}");
    }
}
