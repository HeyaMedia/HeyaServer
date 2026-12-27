//! The Model Context Protocol over HTTP, for AI apps that the person runs. It is
//! a thin door to [`super::tools`]: a personal token signs in, and a token that
//! may only read sees no tool that changes something.
//!
//! The version of July 2026 has no sessions: each request says who asks in
//! `_meta`. Older apps begin with `initialize`. They get no session ID, so both
//! kinds are answered without a memory. Every answer is one piece of JSON.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError,
    apps::Switch,
    client::{Session, SignedIn, protected, signed_in},
    tools::{self, Caller, Change},
};

pub(super) const PATH: &str = "/mcp";

pub(super) const SWITCH: Switch = Switch {
    setting: "mcp",
    app: "mcp",
};

/// The version without sessions.
const NEWEST: &str = "2026-07-28";
/// Versions that begin with `initialize`, the newest first.
const OLDER: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MOST_BYTES: usize = 1024 * 1024;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const NO_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const LIMIT: i64 = -32000;
const HEADER_MISMATCH: i64 = -32020;
const NO_VERSION: i64 = -32022;

const ABOUT: &str = "Heya is the person's own media server with their music, films and shows. \
    Look things up before you name them: only titles from the answers of these tools are in the \
    library. IDs are for the other tools, so show the person titles and artists instead. \
    Lengths are in seconds. For a playlist, collect songs with find_songs or similar_music, add \
    up their lengths, then call create_playlist once with all songs in the order of its course.";

/// `/mcp` itself. It speaks JSON-RPC, so it is not in the description of the API.
pub(super) fn door(pool: PgPool) -> Router {
    Router::new().route(PATH, any(answer)).with_state(pool)
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/account/mcp",
        get_with(status, |op| {
            protected(op)
                .id("mcpStatus")
                .tag("Sessions")
                .summary("Show whether AI apps can use this server, and where")
                .description("An AI app connects to the path at the server's address and signs in with a personal API token as a bearer token.")
                .response::<200, Json<McpStatus>>()
        })
        .put_with(choose, |op| {
            signed_in(op)
                .id("setMcp")
                .tag("Sessions")
                .summary("Let AI apps use this server as the current account, or stop them")
                .description("Its tokens stay. They work for MCP only while this is on.")
                .response::<200, Json<McpStatus>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct McpStatus {
    /// An administrator turned it on for the server.
    enabled: bool,
    /// An administrator lets this account use it.
    allowed: bool,
    /// The account wants it. It works when all three are true.
    on: bool,
    /// The path to put behind the address of the server.
    path: &'static str,
}

async fn status(session: Session, State(pool): State<PgPool>) -> Result<Json<McpStatus>, ApiError> {
    Ok(Json(McpStatus {
        enabled: SWITCH.enabled(&pool).await?,
        allowed: session.rights.permissions.may_use_mcp,
        on: wanted(&pool, session.user).await?,
        path: PATH,
    }))
}

/// Whether the account itself has not turned MCP off.
async fn wanted(pool: &PgPool, account: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT NOT mcp_off FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(pool)
        .await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ChooseMcp {
    on: bool,
}

async fn choose(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<ChooseMcp>,
) -> Result<Json<McpStatus>, ApiError> {
    sqlx::query("UPDATE accounts SET mcp_off=NOT $2 WHERE id=$1")
        .bind(session.user)
        .bind(input.on)
        .execute(&pool)
        .await?;
    status(session, State(pool)).await
}

async fn answer(State(pool): State<PgPool>, request: Request) -> Response {
    let mut response = match reply(&pool, request).await {
        Ok(response) | Err(response) => response,
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn reply(pool: &PgPool, request: Request) -> Result<Response, Response> {
    let enabled = SWITCH.enabled(pool).await;
    if !enabled.map_err(|error| ApiError::unavailable(error).into_response())? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "mcp_off").into_response());
    }
    let (mut parts, body) = request.into_parts();
    // A web page of another site must not use the server from a browser.
    if !own_origin(&parts.headers, &parts.uri) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "origin_not_allowed").into_response());
    }
    if parts.method != Method::POST {
        let refused = ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
        return Err(([(header::ALLOW, "POST")], refused).into_response());
    }
    let session = Session::from_request_parts(&mut parts, pool).await;
    let session = match session {
        Ok(session) if session.api_token => session,
        Ok(_) => {
            return Err(signed_out(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "token_required",
            )));
        }
        Err(error) if error.status() == StatusCode::UNAUTHORIZED => return Err(signed_out(error)),
        Err(error) => return Err(error.into_response()),
    };
    let refused = |code| Err(ApiError::new(StatusCode::FORBIDDEN, code).into_response());
    if !session.rights.permissions.may_use_mcp {
        return refused("mcp_not_allowed");
    }
    let wanted = wanted(pool, session.user).await;
    if !wanted.map_err(|error| ApiError::unavailable(error).into_response())? {
        return refused("mcp_off_for_account");
    }
    if let Err(wait) = LIMITER.take(session.id, Instant::now()) {
        let body = failure(
            Value::Null,
            LIMIT,
            "Too many requests. Wait a moment.",
            None,
        );
        let wait = wait.as_secs() + 1;
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, wait.to_string())],
            body,
        )
            .into_response());
    }
    let bytes = to_bytes(body, MOST_BYTES).await.map_err(|_| {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large").into_response()
    })?;
    let message = Message::read(&bytes)?;
    let version = message.version(&parts.headers)?;
    let Some(id) = message.id.clone() else {
        // A notification, or an answer to a question that is never asked.
        return Ok(StatusCode::ACCEPTED.into_response());
    };
    if let Some(app) = message.app() {
        remember(pool, session.id, app).await;
    }
    let caller = Caller {
        change: if session.read_only {
            Change::None
        } else {
            Change::Save
        },
        history: true,
        session,
    };
    let mut result = run(pool, &caller, &message)
        .await
        .map_err(|fault| fault.response(id.clone(), version))?;
    if version == NEWEST {
        result.insert("resultType".into(), "complete".into());
    }
    Ok(Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response())
}

fn signed_out(error: ApiError) -> Response {
    ([(header::WWW_AUTHENTICATE, "Bearer")], error).into_response()
}

/// Whether the request comes from no web page, or from one of this server.
fn own_origin(headers: &HeaderMap, uri: &Uri) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok());
    let host = host.or_else(|| uri.authority().map(|host| host.as_str()));
    let from = origin.to_str().ok().and_then(|origin| {
        origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
    });
    origins.next().is_none()
        && from
            .zip(host)
            .is_some_and(|(from, host)| from.eq_ignore_ascii_case(host))
}

/// Requests that a token may send at once, and in a minute after that. An app
/// that builds a playlist sends some dozens.
const BURST: f64 = 60.0;
const PER_SECOND: f64 = 2.0;

struct Limiter(Mutex<HashMap<Uuid, (f64, Instant)>>);

static LIMITER: LazyLock<Limiter> = LazyLock::new(|| Limiter(Mutex::default()));

impl Limiter {
    /// Take one request of the token, or say how long to wait.
    fn take(&self, token: Uuid, now: Instant) -> Result<(), Duration> {
        let mut all = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let refilled = |left: f64, at: Instant| {
            (left + now.saturating_duration_since(at).as_secs_f64() * PER_SECOND).min(BURST)
        };
        if all.len() > 1000 {
            all.retain(|_, (left, at)| refilled(*left, *at) < BURST);
        }
        let (left, at) = all.entry(token).or_insert((BURST, now));
        let there = refilled(*left, *at);
        *at = now;
        if there < 1.0 {
            *left = there;
            return Err(Duration::from_secs_f64((1.0 - there) / PER_SECOND));
        }
        *left = there - 1.0;
        Ok(())
    }
}

/// Keep what the app calls itself, for the list of tokens.
async fn remember(pool: &PgPool, token: Uuid, app: String) {
    let kept = sqlx::query(
        "UPDATE account_sessions SET used_by=$2 WHERE id=$1 AND used_by IS DISTINCT FROM $2",
    )
    .bind(token)
    .bind(app)
    .execute(pool)
    .await;
    if let Err(error) = kept {
        tracing::warn!(%error, "could not keep the name of an AI app");
    }
}

/// What a method cannot do, with its status and code.
struct Fault {
    status: StatusCode,
    code: i64,
    message: &'static str,
    data: Option<Value>,
}

impl Fault {
    fn new(status: StatusCode, code: i64, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
            data: None,
        }
    }

    /// Older apps take the status of a failed request for that of the
    /// connection, so they get the error with 200.
    fn response(self, id: Value, version: &str) -> Response {
        let status = if version == NEWEST {
            self.status
        } else {
            StatusCode::OK
        };
        (status, failure(id, self.code, self.message, self.data)).into_response()
    }
}

fn failure(id: Value, code: i64, message: &str, data: Option<Value>) -> Json<Value> {
    let mut error = json!({"code": code, "message": message});
    if let Some(data) = data {
        error["data"] = data;
    }
    Json(json!({"jsonrpc": "2.0", "id": id, "error": error}))
}

struct Message {
    id: Option<Value>,
    method: String,
    params: Map<String, Value>,
}

const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT: &str = "io.modelcontextprotocol/clientInfo";

impl Message {
    fn read(bytes: &[u8]) -> Result<Self, Response> {
        let refuse = |code, message| {
            (
                StatusCode::BAD_REQUEST,
                failure(Value::Null, code, message, None),
            )
                .into_response()
        };
        let value: Value =
            serde_json::from_slice(bytes).map_err(|_| refuse(PARSE_ERROR, "This is no JSON."))?;
        let Value::Object(mut value) = value else {
            return Err(refuse(INVALID_REQUEST, "Send one JSON-RPC message."));
        };
        let id = value.remove("id");
        let params = match value.remove("params") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(params)) => params,
            Some(_) => return Err(refuse(INVALID_PARAMS, "params must be an object.")),
        };
        let method = match value.remove("method") {
            Some(Value::String(method)) => method,
            None if value.contains_key("result") || value.contains_key("error") => {
                return Ok(Self {
                    id: None,
                    method: String::new(),
                    params,
                });
            }
            _ => return Err(refuse(INVALID_REQUEST, "The message has no method.")),
        };
        if value.get("jsonrpc") != Some(&json!("2.0"))
            || id
                .as_ref()
                .is_some_and(|id| !id.is_string() && !id.is_number())
        {
            return Err(refuse(INVALID_REQUEST, "This is no JSON-RPC 2.0 message."));
        }
        Ok(Self { id, method, params })
    }

    fn meta(&self, name: &str) -> Option<&Value> {
        self.params.get("_meta")?.get(name)
    }

    /// The version that this message speaks. A request says it in `_meta` since
    /// the version without sessions, and the headers must say the same.
    fn version(&self, headers: &HeaderMap) -> Result<&'static str, Response> {
        let id = self.id.clone().unwrap_or(Value::Null);
        let refuse = |code, message: &str, data| {
            (
                StatusCode::BAD_REQUEST,
                failure(id.clone(), code, message, data),
            )
                .into_response()
        };
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let said = header("mcp-protocol-version");
        let asked = self.meta(VERSION);
        // Only the older versions have this method.
        if self.method == "initialize" || (asked.is_none() && said != Some(NEWEST)) {
            return match said {
                Some(said) if self.method != "initialize" => OLDER
                    .into_iter()
                    .find(|version| *version == said)
                    .ok_or_else(|| {
                        refuse(NO_VERSION, "Unsupported protocol version", supported(said))
                    }),
                _ => Ok(OLDER[0]),
            };
        }
        // A notification has nothing to answer, so nothing to check.
        if self.id.is_none() {
            return Ok(NEWEST);
        }
        let Some(asked) = asked.and_then(Value::as_str) else {
            let message = "_meta must hold the protocol version.";
            return Err(refuse(INVALID_PARAMS, message, None));
        };
        if said != Some(asked) {
            let message = "Header mismatch: MCP-Protocol-Version and _meta must be the same.";
            return Err(refuse(HEADER_MISMATCH, message, None));
        }
        if asked != NEWEST {
            let message = "Unsupported protocol version";
            return Err(refuse(NO_VERSION, message, supported(asked)));
        }
        if !self.meta(CAPABILITIES).is_some_and(Value::is_object) {
            let message = "_meta must hold the client capabilities.";
            return Err(refuse(INVALID_PARAMS, message, None));
        }
        if header("mcp-method") != Some(&self.method) {
            let message = "Header mismatch: Mcp-Method must name the method of the body.";
            return Err(refuse(HEADER_MISMATCH, message, None));
        }
        if self.method == "tools/call" {
            let name = self.params.get("name").and_then(Value::as_str);
            let said = header("mcp-name").and_then(plain);
            if said.is_none() || said.as_deref() != name {
                let message = "Header mismatch: Mcp-Name must name the tool of the body.";
                return Err(refuse(HEADER_MISMATCH, message, None));
            }
        }
        Ok(NEWEST)
    }

    /// What the app calls itself, in a form that fits the list of tokens.
    fn app(&self) -> Option<String> {
        let client = self.meta(CLIENT).or_else(|| {
            let begins = self.method == "initialize";
            self.params.get("clientInfo").filter(|_| begins)
        })?;
        let name = ["title", "name"]
            .into_iter()
            .find_map(|key| client[key].as_str())?;
        let name: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_owned())
    }
}

/// A header value, which is in Base64 when it is not plain ASCII.
fn plain(value: &str) -> Option<String> {
    use base64::{Engine, prelude::BASE64_STANDARD};
    let coded = value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="));
    match coded {
        None => Some(value.to_owned()),
        Some(coded) => String::from_utf8(BASE64_STANDARD.decode(coded).ok()?).ok(),
    }
}

fn versions() -> Vec<&'static str> {
    [NEWEST].into_iter().chain(OLDER).collect()
}

fn supported(requested: &str) -> Option<Value> {
    Some(json!({"supported": versions(), "requested": requested}))
}

fn server() -> Value {
    json!({"name": "heya", "title": crate::TITLE, "version": crate::VERSION})
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        _ => Map::new(),
    }
}

async fn run(
    pool: &PgPool,
    caller: &Caller,
    message: &Message,
) -> Result<Map<String, Value>, Fault> {
    let abilities = json!({"tools": {}});
    Ok(object(match message.method.as_str() {
        "server/discover" => json!({
            "supportedVersions": versions(),
            "capabilities": abilities,
            "instructions": ABOUT,
            "ttlMs": 3_600_000,
            "cacheScope": "private",
            "_meta": {"io.modelcontextprotocol/serverInfo": server()},
        }),
        "initialize" => {
            let wish = message
                .params
                .get("protocolVersion")
                .and_then(Value::as_str);
            let version = OLDER.into_iter().find(|version| Some(*version) == wish);
            json!({
                "protocolVersion": version.unwrap_or(OLDER[0]),
                "capabilities": abilities,
                "serverInfo": server(),
                "instructions": ABOUT,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({
            "tools": tools::list(caller).into_iter().map(shown).collect::<Vec<_>>(),
            "ttlMs": 300_000,
            "cacheScope": "private",
        }),
        "tools/call" => called(pool, caller, message).await?,
        _ => {
            return Err(Fault::new(
                StatusCode::NOT_FOUND,
                NO_METHOD,
                "Method not found",
            ));
        }
    }))
}

/// Models of other makers do better when they can leave out what they do not
/// need, so only the properties that take no null stay required.
fn relaxed(mut input: Value) -> Value {
    let optional = |property: &Value| {
        let types = property["type"].as_array().into_iter().flatten();
        let choices = property["anyOf"].as_array().into_iter().flatten();
        types
            .chain(choices.map(|one| &one["type"]))
            .any(|one| one == "null")
    };
    let properties = input["properties"].as_object().into_iter().flatten();
    let required: Vec<String> = properties
        .filter(|(_, property)| !optional(property))
        .map(|(name, _)| name.clone())
        .collect();
    input["required"] = required.into();
    input
}

fn shown(tool: tools::Tool) -> Value {
    json!({
        "name": tool.name,
        "title": tool.title,
        "description": tool.description,
        "inputSchema": relaxed(tool.input),
        "annotations": {
            "readOnlyHint": !tool.changes,
            // Playing now replaces the queue, and an order cannot be taken back.
            "destructiveHint": matches!(
                tool.name,
                "change_playlist" | "order_playlist" | "play_songs"
            ),
            "openWorldHint": false,
        },
    })
}

async fn called(pool: &PgPool, caller: &Caller, message: &Message) -> Result<Value, Fault> {
    let invalid = |text| Fault::new(StatusCode::BAD_REQUEST, INVALID_PARAMS, text);
    let name = message.params.get("name").and_then(Value::as_str);
    let name = name.ok_or_else(|| invalid("The call names no tool."))?;
    let arguments = message.params.get("arguments").cloned();
    let (value, failed) = match tools::call(pool, caller, name, arguments.unwrap_or_default()).await
    {
        Ok(answer) => (answer.value, false),
        Err(refusal) if refusal.code == "unknown_tool" => return Err(invalid("Unknown tool")),
        // The model reads this and can do better.
        Err(refusal) => (
            json!({"error": refusal.code, "message": refusal.message}),
            true,
        ),
    };
    Ok(json!({
        "content": [{"type": "text", "text": value.to_string()}],
        "structuredContent": value,
        "isError": failed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(all: &[(&'static str, &str)]) -> HeaderMap {
        all.iter()
            .map(|(name, value)| {
                let name = header::HeaderName::from_static(name);
                (name, HeaderValue::from_str(value).unwrap())
            })
            .collect()
    }

    #[test]
    fn only_a_page_of_this_server_may_ask_from_a_browser() {
        let uri = Uri::from_static("/mcp");
        let own = |all: &[(&'static str, &str)]| own_origin(&headers(all), &uri);
        assert!(own(&[("host", "media.example")]));
        assert!(own(&[
            ("host", "Media.example"),
            ("origin", "https://media.example")
        ]));
        assert!(own(&[
            ("host", "10.0.0.2:3070"),
            ("origin", "http://10.0.0.2:3070")
        ]));
        for origin in [
            "https://evil.example",
            "null",
            "http://media.example:81",
            "media.example",
        ] {
            assert!(
                !own(&[("host", "media.example"), ("origin", origin)]),
                "{origin}"
            );
        }
        assert!(!own(&[("origin", "https://media.example")]));
    }

    #[test]
    fn a_token_that_asks_too_often_waits() {
        let limiter = Limiter(Mutex::default());
        let (start, token) = (Instant::now(), Uuid::from_u128(1));
        for _ in 0..BURST as usize {
            limiter.take(token, start).unwrap();
        }
        let wait = limiter.take(token, start).unwrap_err();
        assert!(wait <= Duration::from_secs(1));
        assert!(limiter.take(Uuid::from_u128(2), start).is_ok());
        assert!(limiter.take(token, start + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn the_version_comes_from_the_message_and_its_headers() {
        let told = |body: Value, all: &[(&'static str, &str)]| {
            let message = Message::read(body.to_string().as_bytes()).ok().unwrap();
            message
                .version(&headers(all))
                .map_err(|response| response.status().as_u16())
        };
        let meta = json!({"_meta": {VERSION: NEWEST, CAPABILITIES: {}}, "name": "søg"});
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": meta});
        let version = ("mcp-protocol-version", NEWEST);
        let method = ("mcp-method", "tools/call");
        let name = ("mcp-name", "=?base64?c8O4Zw==?=");
        assert_eq!(told(call.clone(), &[version, method, name]), Ok(NEWEST));
        for wrong in [
            &[version, method][..],
            &[version, name],
            &[method, name],
            &[version, method, ("mcp-name", "search")],
            &[("mcp-protocol-version", "2025-11-25"), method, name],
        ] {
            assert_eq!(told(call.clone(), wrong), Err(400));
        }
        let bare = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        assert_eq!(told(bare.clone(), &[version]), Err(400));
        assert_eq!(told(bare.clone(), &[]), Ok(OLDER[0]));
        let older = [("mcp-protocol-version", "2025-06-18")];
        assert_eq!(told(bare.clone(), &older), Ok("2025-06-18"));
        assert_eq!(
            told(bare, &[("mcp-protocol-version", "1999-01-01")]),
            Err(400)
        );
        let begin = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        assert_eq!(told(begin, &[]), Ok(OLDER[0]));
    }

    #[test]
    fn an_app_may_leave_out_what_it_does_not_need() {
        let caller = Caller {
            session: Session::nobody(),
            change: Change::Save,
            history: true,
        };
        let required = |name: &str| {
            let tool = tools::list(&caller)
                .into_iter()
                .find(|tool| tool.name == name);
            shown(tool.unwrap())["inputSchema"]["required"].clone()
        };
        assert_eq!(required("find_songs"), json!([]));
        assert_eq!(required("find_films_and_shows"), json!(["of"]));
        assert_eq!(required("create_playlist"), json!(["name", "songs"]));
        assert_eq!(required("play_songs"), json!(["songs", "when"]));
    }

    #[test]
    fn a_message_must_be_one_of_json_rpc() {
        let read = |text: &str| Message::read(text.as_bytes()).is_ok();
        assert!(read(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        ));
        assert!(read(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#));
        for text in [
            "{",
            "[]",
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":[]}"#,
        ] {
            assert!(!read(text), "{text}");
        }
    }
}
