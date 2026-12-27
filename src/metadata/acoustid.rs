//! Asks AcoustID which recording a fingerprint is. AcoustID knows two keys: the
//! one of the application is Heya's, and every server sends the one of its own
//! owner, who approves it on the website of AcoustID. Heya only looks songs up
//! there. It submits nothing.
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use heya_metadata_client::{
    Client, Error,
    api::{FingerprintRecording, FingerprintReleaseGroup, Hit, LookupResult, LookupState},
};
use reqwest::{RequestBuilder, header::HeaderValue};
use serde_json::Value;
use sqlx::PgPool;
use tokio::{sync::Mutex, time::Instant};
use uuid::Uuid;

use super::evidence::tag_mbid;
use crate::smb::secret;

/// Names this program to AcoustID, like a user agent. It is not a secret.
const APPLICATION: &str = "DlNprrYgUK";
const API: &str = "https://api.acoustid.org";
/// The only site that a person is sent to for the approval.
const SITE: &str = "https://acoustid.org/";
const SCOPE: &[u8] = b"acoustid user key";
const WHAT: &str = "the key for AcoustID";
/// AcoustID allows three requests a second for each user.
const PACE: Duration = Duration::from_secs(1);
/// How often AcoustID is asked whether the owner has approved the key.
const ASK: &str = "4 seconds";

const MAX_CANDIDATES: usize = 20;
const MAX_ARTISTS: usize = 8;
const MAX_RELEASE_GROUPS: usize = 20;
const MAX_TEXT: usize = 500;

#[derive(Default, sqlx::FromRow)]
pub(crate) struct Connection {
    /// waiting, connected or refused. Empty without a connection.
    pub(crate) state: String,
    sealed_key: Option<String>,
    pub(crate) link: Option<String>,
    pub(crate) code: Option<String>,
    pub(crate) expires_at: Option<DateTime<Utc>>,
    pub(crate) connected_at: Option<DateTime<Utc>>,
}

impl Connection {
    pub(crate) fn connected(&self) -> bool {
        self.state == "connected"
    }

    fn open(&self) -> bool {
        self.expires_at.is_some_and(|at| at > Utc::now())
    }

    fn key(&self) -> Result<HeaderValue> {
        let sealed = self.sealed_key.as_deref().context("no key for AcoustID")?;
        let mut value = HeaderValue::from_bytes(&secret::open(SCOPE, sealed, WHAT)?)?;
        value.set_sensitive(true);
        Ok(value)
    }
}

pub(crate) async fn connection(db: impl sqlx::PgExecutor<'_>) -> sqlx::Result<Connection> {
    Ok(sqlx::query_as(
        "SELECT state,sealed_key,link,code,expires_at,connected_at FROM acoustid_connection",
    )
    .fetch_optional(db)
    .await?
    .unwrap_or_default())
}

fn failure(status: u16, code: &str) -> Error {
    Error::Service {
        status,
        code: code.to_owned(),
        request_id: None,
    }
}

fn client(path: &str) -> Result<(reqwest::Client, String), Error> {
    let client = crate::outbound::builder()
        .user_agent("Heya")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?;
    let root = std::env::var("HEYA_TEST_ACOUSTID_URL").unwrap_or_else(|_| API.into());
    Ok((client, format!("{root}/v2/{path}")))
}

/// Send one request. The numbers are the error codes of AcoustID.
async fn send(request: RequestBuilder) -> Result<Value, Error> {
    let application =
        std::env::var("HEYA_ACOUSTID_APPLICATION").unwrap_or_else(|_| APPLICATION.into());
    let response = request
        .header("Acoustid-App-Key", application)
        .send()
        .await?;
    let status = response.status().as_u16();
    if status == 429 {
        return Err(failure(429, "lookup_rate_limited"));
    }
    let answer: Value = match response.json().await {
        Ok(answer) => answer,
        Err(_) if status >= 500 => return Err(failure(status, "acoustid_unavailable")),
        Err(error) => return Err(error.into()),
    };
    if status == 200 && answer["status"] == "ok" {
        return Ok(answer);
    }
    Err(match answer["error"]["code"].as_i64() {
        // The user key is unknown, or none was sent.
        Some(6 | 21) => failure(403, "credentials_rejected"),
        // The application key is wrong, unknown or not allowed.
        Some(4 | 12 | 17) => failure(403, "provider_disabled"),
        Some(14) => failure(429, "lookup_rate_limited"),
        Some(5 | 13) => failure(503, "acoustid_unavailable"),
        _ => failure(status.max(400), "acoustid_failed"),
    })
}

/// Ask AcoustID for a key and the link by which the owner approves it. A link
/// that is still open is given again.
pub(crate) async fn connect(pool: &PgPool) -> Result<Connection> {
    let now = connection(pool).await?;
    if now.state == "waiting" && now.open() {
        return Ok(now);
    }
    let (client, url) = client("user/request_link")?;
    let answer = send(client.get(url + "?device=Heya")).await?;
    let user = &answer["user"];
    let key = user["apikey"].as_str().context("AcoustID gave no key")?;
    let text = |name: &str| {
        user["link"][name]
            .as_str()
            .with_context(|| format!("AcoustID gave no {name}"))
    };
    let link = text("url")?;
    anyhow::ensure!(link.starts_with(SITE), "the link leads somewhere else");
    sqlx::query(
        "INSERT INTO acoustid_connection(state,sealed_key,link,code,expires_at)
         VALUES('waiting',$1,$2,$3,$4) ON CONFLICT(id) DO UPDATE SET state='waiting',
             sealed_key=excluded.sealed_key,link=excluded.link,code=excluded.code,
             expires_at=excluded.expires_at,connected_at=NULL,checked_at=now()",
    )
    .bind(secret::seal(SCOPE, key.as_bytes(), WHAT)?)
    .bind(link)
    .bind(text("code")?)
    .bind(text("expires")?.parse::<DateTime<Utc>>()?)
    .execute(pool)
    .await?;
    Ok(connection(pool).await?)
}

/// Look whether the owner has approved the key by now.
pub(crate) async fn settle(pool: &PgPool) -> Result<Connection> {
    let now = connection(pool).await?;
    if now.state != "waiting" {
        return Ok(now);
    }
    let turn = sqlx::query(
        "UPDATE acoustid_connection SET checked_at=now()
         WHERE state='waiting' AND checked_at<now()-$1::text::interval",
    )
    .bind(ASK)
    .execute(pool)
    .await?;
    if turn.rows_affected() == 0 {
        return Ok(now);
    }
    let (client, url) = client("user/link_status")?;
    let ask = client.get(url).header("Acoustid-User-Key", now.key()?);
    let answer = match send(ask).await {
        Ok(answer) => answer,
        // The next question can have an answer.
        Err(error) => {
            tracing::debug!(%error, "could not ask AcoustID for the approval");
            return Ok(now);
        }
    };
    match answer["key"]["state"].as_str() {
        Some("approved") => {
            let mut tx = pool.begin().await?;
            let done = sqlx::query(
                "UPDATE acoustid_connection SET state='connected',link=NULL,code=NULL,
                     expires_at=NULL,connected_at=now()
                 WHERE state='waiting' AND sealed_key=$1",
            )
            .bind(&now.sealed_key)
            .execute(&mut *tx)
            .await?;
            if done.rows_affected() == 1 {
                // Nobody waits any longer for what a refusal held back.
                sqlx::query(
                    "UPDATE sonic_analysis SET acoustid_retry_at=now(),acoustid_error=NULL,
                         acoustid_key=NULL,acoustid_attempts=0
                     WHERE acoustid_retry_at IS NOT NULL",
                )
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        }
        Some("pending") if now.open() => {}
        // Declined, expired, withdrawn or unknown.
        _ => {
            sqlx::query("DELETE FROM acoustid_connection WHERE state='waiting' AND sealed_key=$1")
                .bind(&now.sealed_key)
                .execute(pool)
                .await?;
        }
    }
    Ok(connection(pool).await?)
}

/// The candidates for one version of a file. The answer is kept, so a second
/// step for the same song asks nobody.
pub(super) async fn ask(
    pool: &PgPool,
    file: Uuid,
    input: &super::items::Sound,
) -> Result<Result<LookupResult, Error>> {
    let kept: Option<(Uuid, Value)> = sqlx::query_as(
        "SELECT receipt,candidates FROM acoustid_answers
         WHERE file_id=$1 AND stamp=$2 AND asked_at>now()-interval '1 day'",
    )
    .bind(file)
    .bind(&input.stamp)
    .fetch_optional(pool)
    .await?;
    if let Some((receipt, candidates)) = kept {
        return Ok(Ok(found(receipt, serde_json::from_value(candidates)?)));
    }
    let connection = connection(pool).await?;
    if !connection.connected() {
        return Ok(Err(failure(403, "acoustid_not_connected")));
    }
    let (client, url) = match client("lookup") {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let ask = client
        .post(url)
        .header("Acoustid-User-Key", connection.key()?)
        .form(&[
            ("meta", "recordings releasegroups"),
            ("duration", &input.seconds.to_string()),
            ("fingerprint", &input.fingerprint),
        ]);
    static LAST: Mutex<Option<Instant>> = Mutex::const_new(None);
    let answer = {
        let mut last = LAST.lock().await;
        if let Some(last) = *last {
            tokio::time::sleep_until(last + PACE).await;
        }
        let answer = send(ask).await;
        *last = Some(Instant::now());
        answer
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            if super::work::code(&error) == "credentials_rejected" {
                refused(pool, &connection).await?;
            }
            return Ok(Err(error));
        }
    };
    let Some(candidates) = parse(&answer) else {
        return Ok(Err(Error::Protocol));
    };
    let receipt = Uuid::now_v7();
    if !candidates.is_empty() {
        sqlx::query(
            "INSERT INTO acoustid_answers(file_id,stamp,receipt,candidates)
             SELECT id,$2,$3,$4 FROM library_files WHERE id=$1
             ON CONFLICT(file_id) DO UPDATE SET stamp=excluded.stamp,receipt=excluded.receipt,
                 candidates=excluded.candidates,asked_at=now()",
        )
        .bind(file)
        .bind(&input.stamp)
        .bind(receipt)
        .bind(serde_json::to_value(&candidates)?)
        .execute(pool)
        .await?;
    }
    Ok(Ok(found(receipt, candidates)))
}

/// The owner disconnected Heya at AcoustID, or the key was not used for a year.
async fn refused(pool: &PgPool, connection: &Connection) -> sqlx::Result<()> {
    tracing::warn!("AcoustID does not accept the key of this server any more");
    sqlx::query(
        "UPDATE acoustid_connection SET state='refused',sealed_key=NULL
         WHERE state='connected' AND sealed_key=$1",
    )
    .bind(&connection.sealed_key)
    .execute(pool)
    .await?;
    Ok(())
}

fn found(receipt: Uuid, candidates: Vec<Hit>) -> LookupResult {
    LookupResult {
        request_id: receipt,
        state: if candidates.is_empty() {
            LookupState::NoMatch
        } else {
            LookupState::NeedsSelection
        },
        entity_id: None,
        candidates,
        error_code: None,
    }
}

/// The answer behind a receipt: one of AcoustID, which this server keeps, or a
/// lookup of the metadata service.
pub(crate) async fn answer(
    pool: &PgPool,
    client: &Client,
    receipt: Uuid,
) -> Result<LookupResult, Error> {
    let kept: sqlx::Result<Option<Value>> =
        sqlx::query_scalar("SELECT candidates FROM acoustid_answers WHERE receipt=$1")
            .bind(receipt)
            .fetch_optional(pool)
            .await;
    match kept {
        Ok(None) => client.lookup_status(receipt).await,
        Ok(Some(candidates)) => serde_json::from_value(candidates)
            .map(|candidates| found(receipt, candidates))
            .map_err(|_| Error::Protocol),
        Err(error) => {
            tracing::warn!(%error, "could not read an answer of AcoustID");
            Err(failure(503, "service_unavailable"))
        }
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn short(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.chars().take(MAX_TEXT).collect())
}

fn mbid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(tag_mbid)
}

fn release_groups(value: &Value) -> Vec<FingerprintReleaseGroup> {
    let mut groups: Vec<_> = list(value)
        .iter()
        .filter_map(|group| {
            Some(FingerprintReleaseGroup {
                id: mbid(&group["id"])?,
                title: short(&group["title"])?,
                primary_type: short(&group["type"]),
                secondary_types: list(&group["secondarytypes"])
                    .iter()
                    .filter_map(short)
                    .take(8)
                    .collect(),
            })
        })
        .collect();
    // The cap must not drop a studio album in favor of compilations.
    groups.sort_by_key(|group| {
        let rank = match group.primary_type.as_deref() {
            _ if !group.secondary_types.is_empty() => 2,
            Some("Album") => 0,
            Some("EP" | "Single") => 1,
            _ => 2,
        };
        (rank, group.id)
    });
    groups.dedup_by_key(|group| group.id);
    groups.truncate(MAX_RELEASE_GROUPS);
    groups
}

/// The recordings of an answer, the best score first. The metadata service
/// knows a recording by its MusicBrainz ID.
fn parse(answer: &Value) -> Option<Vec<Hit>> {
    let mut hits = Vec::new();
    for result in answer["results"].as_array()? {
        let Some(score) = result["score"].as_f64().filter(|n| (0.0..=1.0).contains(n)) else {
            continue;
        };
        for recording in list(&result["recordings"]) {
            let (Some(id), Some(title)) = (mbid(&recording["id"]), short(&recording["title"]))
            else {
                continue;
            };
            let found = FingerprintRecording {
                score,
                duration_ms: recording["duration"]
                    .as_f64()
                    .filter(|seconds| *seconds > 0.0 && *seconds <= 86400.0)
                    .map(|seconds| (seconds * 1000.0).round() as i64),
                title,
                artists: list(&recording["artists"])
                    .iter()
                    .filter_map(|artist| short(&artist["name"]))
                    .take(MAX_ARTISTS)
                    .collect(),
                release_groups: release_groups(&recording["releasegroups"]),
            };
            hits.push((score, id, found));
        }
    }
    hits.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = std::collections::HashSet::new();
    Some(
        hits.into_iter()
            .filter(|(_, id, _)| seen.insert(*id))
            .take(MAX_CANDIDATES)
            .map(|(_, id, recording)| Hit {
                id: Some(id),
                musicbrainz: Some(id),
                kind: "recording".into(),
                title: if recording.artists.is_empty() {
                    recording.title.clone()
                } else {
                    format!("{} — {}", recording.artists.join(", "), recording.title)
                },
                recording: Some(recording),
                ..Default::default()
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(n: usize) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    fn evidence(hit: &Hit) -> &FingerprintRecording {
        hit.recording.as_ref().unwrap()
    }

    #[test]
    fn recordings_of_one_song_keep_their_own_length_and_albums() {
        let choices = parse(&json!({"status":"ok","results":[
            {"score":0.5,"recordings":[{"id":id(1),"title":"Song","duration":180}]},
            {"score":0.98,"recordings":[
                {"id":id(2),"title":"Song","duration":217.4,"artists":[{"name":"A"},{"name":"B"}],
                 "releasegroups":[
                    {"id":id(12),"title":"Hits","type":"Album","secondarytypes":["Compilation"]},
                    {"id":id(11),"title":"Song","type":"Single"},
                    {"id":id(13),"title":"Debut","type":"Album"},
                    {"id":id(13),"title":"Debut","type":"Album"},
                    {"id":"bad","title":"Skipped"},
                    {"id":id(14)}]},
                {"id":id(1),"title":"Song","duration":181}
            ]}
        ]}))
        .unwrap();
        assert_eq!(choices.len(), 2);
        // The better score wins for a recording listed twice.
        let first = evidence(&choices[0]);
        assert_eq!((first.score, first.duration_ms), (0.98, Some(181_000)));
        assert!(first.artists.is_empty() && first.release_groups.is_empty());
        assert_eq!(choices[0].title, "Song");
        let second = evidence(&choices[1]);
        assert_eq!(choices[1].title, "A, B — Song");
        assert_eq!(second.duration_ms, Some(217_400));
        assert_eq!(second.artists, ["A", "B"]);
        assert_eq!(
            second
                .release_groups
                .iter()
                .map(|g| g.title.as_str())
                .collect::<Vec<_>>(),
            ["Debut", "Song", "Hits"]
        );
        assert_eq!(second.release_groups[2].secondary_types, ["Compilation"]);
    }

    #[test]
    fn missing_fields_are_absent_and_lists_are_bounded() {
        let groups: Vec<_> = (0..30)
            .map(|n| json!({"id":id(100 + n),"title":"Compilation"}))
            .chain([json!({"id":id(999),"title":"Studio","type":"Album"})])
            .collect();
        let artists: Vec<_> = (0..12).map(|_| json!({"name":"x".repeat(900)})).collect();
        let mut recordings = vec![
            json!({"id":id(0),"title":"Full","duration":-1,"artists":artists,"releasegroups":groups}),
            json!({"id":id(1)}),
            json!({"title":"No ID"}),
        ];
        recordings.extend((2..40).map(|n| json!({"id":id(n),"title":"Song"})));
        let choices = parse(&json!({"status":"ok","results":[
            {"recordings":[{"id":id(50),"title":"No score"}]},
            {"score":1,"recordings":recordings},
            {"score":0.4}
        ]}))
        .unwrap();
        assert_eq!(choices.len(), 20);
        let full = evidence(&choices[0]);
        assert_eq!(full.duration_ms, None);
        assert_eq!(full.artists.len(), MAX_ARTISTS);
        assert_eq!(full.artists[0].len(), MAX_TEXT);
        assert_eq!(full.release_groups.len(), MAX_RELEASE_GROUPS);
        assert_eq!(full.release_groups[0].title, "Studio");
        let bare = serde_json::to_value(evidence(&choices[1])).unwrap();
        assert_eq!(
            bare,
            json!({"score":1.0,"title":"Song","artists":[],"release_groups":[]})
        );
        assert!(parse(&json!({"status":"error"})).is_none());
        assert_eq!(
            parse(&json!({"status":"ok","results":[]})).unwrap().len(),
            0
        );
    }
}
