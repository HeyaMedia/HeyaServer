//! One request to the Responses interface of OpenAI, or of a provider that has
//! the same one. The answer is read while it is written.
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex, PoisonError},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use rand_core::{OsRng, RngCore};
use reqwest::{Client, RequestBuilder, StatusCode, Upgraded, header};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use zeroize::Zeroizing;

use super::{Model, Settings, Task, Tokens, Trouble, count, rest, settle, voices};

/// A model that thinks can say nothing for a while.
const SILENCE: Duration = Duration::from_secs(90);
const LONGEST: Duration = Duration::from_secs(300);
/// A token has at least one byte, so this also stays below the length at which
/// the provider asks for more money.
const MAX_REQUEST: usize = 250_000;
const MAX_EVENT: usize = 4 << 20;
const MAX_ANSWER: usize = 16 << 20;

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    crate::outbound::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(SILENCE)
        .timeout(LONGEST)
        .user_agent(concat!("Heya/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

pub(in crate::http) struct Question<'a> {
    pub(in crate::http) task: Task,
    pub(in crate::http) instructions: &'a str,
    /// All items of the conversation. The provider keeps none of it.
    pub(in crate::http) input: &'a [Value],
    pub(in crate::http) tools: &'a [Value],
    /// The JSON schema that the text has to keep to.
    pub(in crate::http) shape: Option<&'a Value>,
    /// The most tokens of the answer, with the thinking.
    pub(in crate::http) most: i64,
}

/// One text, answered with one value of a fixed shape.
pub(in crate::http) struct Shaped<'a> {
    pub(in crate::http) task: Task,
    pub(in crate::http) instructions: &'a str,
    pub(in crate::http) text: &'a str,
    pub(in crate::http) shape: &'a Value,
    pub(in crate::http) most: i64,
}

pub(in crate::http) async fn ask_shaped<T: DeserializeOwned>(
    pool: &PgPool,
    settings: &Settings,
    shaped: Shaped<'_>,
) -> Result<T, Trouble> {
    let question = Question {
        task: shaped.task,
        instructions: shaped.instructions,
        input: &[json!({"role": "user", "content": shaped.text})],
        tools: &[],
        shape: Some(shaped.shape),
        most: shaped.most,
    };
    let mut answer = String::new();
    ask(pool, settings, question, |text: &str| answer.push_str(text)).await?;
    // It is no JSON when the model declined, or when it was cut off.
    serde_json::from_str(&answer).map_err(|_| Trouble::Failed)
}

/// What the model said: items to send again with the next question.
#[derive(Debug, Default)]
pub(in crate::http) struct Reply {
    pub(in crate::http) items: Vec<Value>,
    /// It was cut off at the most tokens.
    pub(in crate::http) cut: bool,
    /// What it cost in millionths of a dollar, when that is known.
    pub(in crate::http) micros: Option<i64>,
}

/// Ask, and hand on each piece of text as it comes. When the future is dropped,
/// the answer is read to its end without it: only that says what it cost.
pub(in crate::http) async fn ask(
    pool: &PgPool,
    settings: &Settings,
    question: Question<'_>,
    mut text: impl FnMut(&str) + Send,
) -> Result<Reply, Trouble> {
    settings.ready()?;
    let model = settings.model(question.task);
    let mut body = json!({
        "model": model.id,
        "instructions": question.instructions,
        "input": question.input,
        "max_output_tokens": question.most,
        "store": false,
        "stream": true,
    });
    if !PLAIN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&model.id)
    {
        body["reasoning"] = json!({"effort": "low"});
    }
    if !question.tools.is_empty() {
        body["tools"] = question.tools.into();
        body["parallel_tool_calls"] = false.into();
    }
    if let Some(shape) = question.shape {
        body["text"] = json!({"format": {
            "type": "json_schema", "name": "answer", "strict": true, "schema": shape}});
    }
    let size = body.to_string().len();
    if size > MAX_REQUEST {
        return Err(Trouble::TooLong);
    }
    let failed = |error: sqlx::Error| {
        tracing::error!(%error, "could not count what an AI request costs");
        Trouble::Failed
    };
    let size = size as i64;
    let most = Tokens {
        input: size,
        kept: size,
        cached: 0,
        output: question.most,
        ms: 0,
    };
    let counted = count(pool, settings, question.task, &model, most)
        .await
        .map_err(failed)?
        .ok_or(Trouble::LimitReached)?;
    let (pieces, mut heard) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (pool, settings) = (pool.clone(), settings.clone());
    let work = tokio::spawn(async move {
        let mut hand_on = |piece: &str| _ = pieces.send(piece.to_owned());
        let (mut reply, tokens) = send(&settings, body, &mut hand_on).await;
        if let Some(tokens) = tokens {
            settle(&pool, &counted, &model, tokens)
                .await
                .map_err(failed)?;
        }
        if let Ok(reply) = &mut reply {
            reply.micros = tokens.map(|tokens| model.cost(tokens));
        }
        reply
    });
    while let Some(piece) = heard.recv().await {
        text(&piece);
    }
    work.await.unwrap_or(Err(Trouble::Failed))
}

/// The answer, and what it used. None when nobody knows.
async fn send(
    settings: &Settings,
    mut body: Value,
    text: &mut (impl FnMut(&str) + Send),
) -> (Result<Reply, Trouble>, Option<Tokens>) {
    let mut sent = post(settings, "responses", &body).await;
    if matches!(&sent, Err(refused) if refused.reasoning)
        && let Some(object) = body.as_object_mut()
        && object.remove("reasoning").is_some()
    {
        if let Some(model) = object["model"].as_str() {
            PLAIN
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(model.to_owned());
        }
        sent = post(settings, "responses", &body).await;
    }
    let mut response = match sent {
        Ok(response) => response,
        Err(refused) => return (Err(refused.trouble), refused.tokens),
    };
    let mut events = Events::default();
    let mut said = Said::default();
    let mut size = 0;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            // It ended before the model was done.
            Ok(None) | Err(_) => return (Err(Trouble::Unreachable), said.tokens),
        };
        size += chunk.len();
        if size > MAX_ANSWER || !events.add(&chunk) {
            return (Err(Trouble::Failed), said.tokens);
        }
        while let Some(event) = events.next() {
            if let Some(end) = said.hear(event, text) {
                return (end.map(|()| said.reply), said.tokens);
            }
        }
    }
}

/// Models that do not take a wish for how long they think.
static PLAIN: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// What a refusal means.
struct Refused {
    trouble: Trouble,
    /// What the request used: None when nobody knows.
    tokens: Option<Tokens>,
    /// The model does not take what was said about its thinking.
    reasoning: bool,
    /// What it said about a voice that it does not take.
    voice: Option<String>,
}

impl Refused {
    /// Nothing was used.
    fn free(trouble: Trouble) -> Self {
        Self {
            trouble,
            tokens: Some(Tokens::default()),
            reasoning: false,
            voice: None,
        }
    }
}

fn signed(settings: &Settings, request: RequestBuilder) -> Result<RequestBuilder, Trouble> {
    let Some(key) = &settings.key else {
        return Ok(request);
    };
    let bearer = Zeroizing::new(format!("Bearer {}", key.expose()));
    let mut value = header::HeaderValue::from_str(&bearer).map_err(|_| Trouble::KeyRefused)?;
    value.set_sensitive(true);
    Ok(request.header(header::AUTHORIZATION, value))
}

/// The names of the models that the key can use. It costs nothing. A provider
/// without such a list has an empty one.
pub(super) async fn models(settings: &Settings) -> Result<Value, Trouble> {
    let client = CLIENT.as_ref().ok_or(Trouble::Failed)?;
    let request = client
        .get(format!("{}/models", settings.address))
        .timeout(Duration::from_secs(15));
    let mut response = signed(settings, request)?
        .send()
        .await
        .map_err(|_| Trouble::Unreachable)?;
    let status = response.status();
    match status.as_u16() {
        200..=299 => whole(response).await.ok_or(Trouble::Failed),
        404 | 405 | 501 => Ok(Value::Null),
        // A key can be good for questions and not for this.
        403 => Err(Trouble::Failed),
        _ => {
            let answer = error_body(&mut response).await;
            Err(refusal(status, &answer["error"], 0).0)
        }
    }
}

/// Something that the provider lists for the key, or nothing. It costs nothing.
pub(super) async fn list(settings: &Settings, path: &str) -> Option<Value> {
    let request = CLIENT
        .as_ref()?
        .get(format!("{}/{path}", settings.address))
        .timeout(Duration::from_secs(10));
    let response = signed(settings, request).ok()?.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    whole(response).await
}

/// Open a WebSocket, with the key and through the proxy like every request.
pub(super) async fn socket(settings: &Settings, path: &str) -> Result<Upgraded, Trouble> {
    let client = CLIENT.as_ref().ok_or(Trouble::Failed)?;
    let mut key = [0; 16];
    OsRng.fill_bytes(&mut key);
    let key = STANDARD.encode(key);
    let request = client
        .get(format!("{}/{path}", settings.address))
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, &key);
    let response = signed(settings, request)?
        .send()
        .await
        .map_err(|_| Trouble::Unreachable)?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(refused(settings, response).await.trouble);
    }
    let accepts = response
        .headers()
        .get(header::SEC_WEBSOCKET_ACCEPT)
        .is_some_and(|value| value.as_bytes() == derive_accept_key(key.as_bytes()).as_bytes());
    if !accepts {
        return Err(Trouble::Failed);
    }
    response.upgrade().await.map_err(|_| Trouble::Unreachable)
}

/// What an error means that came over an open connection.
pub(super) fn broken(settings: &Settings, error: &Value) -> Trouble {
    let code = error["code"].as_str().unwrap_or_default();
    let after = |seconds| Some(Duration::from_secs(seconds));
    let (trouble, pause) = match code {
        _ if about_voice(error) => (Trouble::VoiceRefused, None),
        "insufficient_quota" | "credit_balance_exhausted" => (Trouble::NoCredit, after(300)),
        "rate_limit_exceeded" | "slow_down" => (Trouble::Waiting, after(20)),
        "model_not_found" => (Trouble::ModelUnknown, None),
        "forbidden" => (Trouble::KeyRefused, None),
        _ => (Trouble::Failed, None),
    };
    tracing::warn!(code, "the AI provider broke off");
    if pause.is_some() {
        rest(settings, trouble, pause);
    }
    trouble
}

fn about_voice(error: &Value) -> bool {
    error["param"]
        .as_str()
        .is_some_and(|name| name.contains("voice"))
}

/// What an answer in one piece cost, in millionths of a dollar.
pub(super) fn cost(model: &Model, answer: &Value) -> Option<i64> {
    Some(model.cost(tokens(&answer["usage"])?))
}

/// Send a request with the key.
async fn post(settings: &Settings, path: &str, body: &Value) -> Result<reqwest::Response, Refused> {
    let client = CLIENT.as_ref().ok_or(Refused::free(Trouble::Failed))?;
    let request = client
        .post(format!("{}/{path}", settings.address))
        .json(body);
    let request = signed(settings, request).map_err(Refused::free)?;
    // Without a connection it got nothing.
    let response = request.send().await.map_err(|error| Refused {
        trouble: Trouble::Unreachable,
        tokens: error.is_connect().then(Tokens::default),
        reasoning: false,
        voice: None,
    })?;
    if response.status().is_success() {
        return Ok(response);
    }
    Err(refused(settings, response).await)
}

/// Read why the provider did not do it, and rest when it wants that.
async fn refused(settings: &Settings, mut response: reqwest::Response) -> Refused {
    let status = response.status();
    let wait = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.trim().parse().ok())
        .unwrap_or(20)
        .clamp(1, 3_600);
    let answer = error_body(&mut response).await;
    let (mut trouble, pause) = refusal(status, &answer["error"], wait);
    let voice = (status == StatusCode::BAD_REQUEST && about_voice(&answer["error"])).then(|| {
        trouble = Trouble::VoiceRefused;
        answer["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    });
    if let Some(pause) = pause {
        rest(settings, trouble, pause);
    }
    // One that broke down may have done some of the work.
    Refused {
        trouble,
        voice,
        tokens: (!status.is_server_error()).then(Tokens::default),
        reasoning: status == StatusCode::BAD_REQUEST
            && answer["error"]["param"]
                .as_str()
                .is_some_and(|name| name.starts_with("reasoning")),
    }
}

/// Ask with a request that is answered in one piece, such as a picture. The
/// caller leaves out the model. Dropping the future works as with `ask`.
pub(super) async fn ask_whole(
    pool: &PgPool,
    settings: &Settings,
    task: Task,
    path: &str,
    mut body: Value,
    most: i64,
) -> Result<Value, Trouble> {
    settings.ready()?;
    let model = settings.model(task);
    body["model"] = model.id.as_str().into();
    let size = body.to_string().len();
    if size > MAX_REQUEST {
        return Err(Trouble::TooLong);
    }
    let failed = |error: sqlx::Error| {
        tracing::error!(%error, "could not count what an AI request costs");
        Trouble::Failed
    };
    let size = size as i64;
    let most = Tokens {
        input: size,
        kept: 0,
        cached: 0,
        output: most,
        ms: 0,
    };
    let counted = count(pool, settings, task, &model, most)
        .await
        .map_err(failed)?
        .ok_or(Trouble::LimitReached)?;
    let (answer, tokens) = match post(settings, path, &body).await {
        Ok(response) => match whole(response).await {
            Some(answer) => {
                let tokens = tokens(&answer["usage"]);
                (Ok(answer), tokens)
            }
            None => (Err(Trouble::Unreachable), None),
        },
        Err(refused) => {
            if let Some(said) = &refused.voice {
                let voice = &body["audio"]["voice"];
                let voice = voice.as_str().or(voice["id"].as_str()).unwrap_or_default();
                voices::refuse(settings, &model.id, voice, said);
            }
            (Err(refused.trouble), refused.tokens)
        }
    };
    if let Some(tokens) = tokens {
        settle(pool, &counted, &model, tokens)
            .await
            .map_err(failed)?;
    }
    answer
}

async fn whole(mut response: reqwest::Response) -> Option<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_ANSWER {
            return None;
        }
    }
    serde_json::from_slice(&body).ok()
}

async fn error_body(response: &mut reqwest::Response) -> Value {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() > 64 << 10 {
            break;
        }
    }
    serde_json::from_slice(&body).unwrap_or_default()
}

/// What a refusal means, and how long nothing more is asked: until another key
/// comes, or for a time.
fn refusal(status: StatusCode, error: &Value, wait: u64) -> (Trouble, Option<Option<Duration>>) {
    let is = |names: &[&str]| {
        [&error["code"], &error["type"]]
            .iter()
            .any(|value| value.as_str().is_some_and(|value| names.contains(&value)))
    };
    let after = |seconds| Some(Some(Duration::from_secs(seconds)));
    match status.as_u16() {
        401 => (Trouble::KeyRefused, Some(None)),
        400 | 403 if is(&["moderation_blocked", "content_policy_violation"]) => {
            (Trouble::Declined, None)
        }
        404 => (Trouble::ModelUnknown, None),
        400 | 403 if is(&["model_not_found"]) => (Trouble::ModelUnknown, None),
        403 => (Trouble::KeyRefused, None),
        402 => (Trouble::NoCredit, after(300)),
        429 if is(&["insufficient_quota", "credit_balance_exhausted"]) => {
            (Trouble::NoCredit, after(300))
        }
        429 => (Trouble::Waiting, after(wait)),
        500..=599 => (Trouble::Unreachable, None),
        _ => {
            // The message can hold a part of the question, so only the code.
            let code = error["code"].as_str().unwrap_or_default();
            tracing::warn!(%status, code, "the AI provider refused a request");
            (Trouble::Failed, None)
        }
    }
}

/// What came so far.
#[derive(Default)]
struct Said {
    reply: Reply,
    tokens: Option<Tokens>,
}

impl Said {
    /// Take in one event. Some when it was the last.
    fn hear(
        &mut self,
        mut event: Value,
        text: &mut impl FnMut(&str),
    ) -> Option<Result<(), Trouble>> {
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(piece) = event["delta"].as_str() {
                    text(piece);
                }
                None
            }
            "response.output_item.done" => {
                self.reply.items.push(event["item"].take());
                None
            }
            "response.completed" | "response.incomplete" => {
                self.reply.cut = kind == "response.incomplete";
                self.tokens = tokens(&event["response"]["usage"]);
                Some(Ok(()))
            }
            "response.failed" | "error" => {
                self.tokens = tokens(&event["response"]["usage"]);
                let error = [&event["response"]["error"], &event["error"]]
                    .into_iter()
                    .find(|error| error.is_object())
                    .unwrap_or(&event);
                // It did not begin with a request that it does not accept.
                if error["type"] == "invalid_request_error" {
                    self.tokens.get_or_insert_default();
                }
                let code = error["code"].as_str().unwrap_or_default();
                tracing::warn!(code, "the AI provider broke off");
                Some(Err(match code {
                    "rate_limit_exceeded" | "slow_down" => Trouble::Waiting,
                    "insufficient_quota" | "credit_balance_exhausted" => Trouble::NoCredit,
                    _ => Trouble::Failed,
                }))
            }
            _ => None,
        }
    }
}

fn tokens(usage: &Value) -> Option<Tokens> {
    // Speech comes from an older request, which has other names for them.
    let of = |name: &str, older: &str| usage[name].as_i64().or_else(|| usage[older].as_i64());
    let details = &usage["input_tokens_details"];
    Some(Tokens {
        input: of("input_tokens", "prompt_tokens")?,
        cached: details["cached_tokens"].as_i64().unwrap_or_default(),
        kept: details["cache_write_tokens"].as_i64().unwrap_or_default(),
        output: of("output_tokens", "completion_tokens")?,
        ms: 0,
    })
}

/// Server-sent events out of pieces that end anywhere.
#[derive(Default)]
struct Events {
    bytes: Vec<u8>,
    /// The data of the event that is not finished.
    data: Vec<u8>,
    /// Up to here there is no end of a line.
    looked: usize,
}

impl Events {
    /// False when an event is longer than any real one.
    fn add(&mut self, bytes: &[u8]) -> bool {
        self.bytes.extend_from_slice(bytes);
        self.bytes.len() + self.data.len() <= MAX_EVENT
    }

    fn next(&mut self) -> Option<Value> {
        while let Some(at) = self.bytes[self.looked..].iter().position(|c| *c == b'\n') {
            let end = self.looked + at;
            let line: Vec<u8> = self.bytes.drain(..=end).collect();
            self.looked = 0;
            let line = line.trim_ascii_end();
            if let Some(data) = line.strip_prefix(b"data:") {
                self.data.extend_from_slice(data.trim_ascii_start());
                self.data.push(b'\n');
            } else if line.is_empty()
                && let Ok(event) = serde_json::from_slice(&std::mem::take(&mut self.data))
            {
                return Some(event);
            }
        }
        self.looked = self.bytes.len();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = concat!(
        "event: response.output_text.delta\r\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hé\"}\r\n\r\n",
        ": still here\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ya\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":175,",
        "\"input_tokens_details\":{\"cached_tokens\":100,\"cache_write_tokens\":5},",
        "\"output_tokens\":36}}}\n\n",
    );

    #[test]
    fn an_answer_can_be_cut_anywhere() {
        for size in [1, 2, 7, 64, ANSWER.len()] {
            let (mut events, mut said, mut heard) =
                (Events::default(), Said::default(), String::new());
            let mut end = None;
            for piece in ANSWER.as_bytes().chunks(size) {
                assert!(events.add(piece));
                while let Some(event) = events.next() {
                    end = end.or(said.hear(event, &mut |text: &str| heard.push_str(text)));
                }
            }
            assert_eq!((heard.as_str(), end), ("Héya", Some(Ok(()))), "{size}");
            assert_eq!(said.reply.items.len(), 1);
            let used = said.tokens.unwrap();
            assert_eq!(
                (used.input, used.cached, used.kept, used.output),
                (175, 100, 5, 36)
            );
        }
    }

    #[test]
    fn a_request_that_is_not_accepted_costs_nothing() {
        let hear = |event: Value| {
            let mut said = Said::default();
            let end = said.hear(event, &mut |_: &str| {});
            (end, said.tokens.map(|used| used.input))
        };
        let refused = json!({"type": "error", "error": {
            "type": "invalid_request_error", "code": "invalid_function_parameters"}});
        assert_eq!(hear(refused), (Some(Err(Trouble::Failed)), Some(0)));
        // Of one that broke off nobody knows it.
        let busy = json!({"type": "error", "code": "rate_limit_exceeded"});
        assert_eq!(hear(busy), (Some(Err(Trouble::Waiting)), None));
        let empty = json!({"type": "response.failed", "response": {"error": {"code": "insufficient_quota"}}});
        assert_eq!(hear(empty), (Some(Err(Trouble::NoCredit)), None));
    }

    #[test]
    fn refusals_say_what_comes_next() {
        let said = |status, code: &str| {
            refusal(
                StatusCode::from_u16(status).unwrap(),
                &json!({"code": code, "type": "invalid_request_error"}),
                7,
            )
        };
        assert_eq!(
            said(401, "invalid_api_key"),
            (Trouble::KeyRefused, Some(None))
        );
        assert_eq!(said(404, "model_not_found").0, Trouble::ModelUnknown);
        assert_eq!(said(429, "credit_balance_exhausted").0, Trouble::NoCredit);
        assert_eq!(
            said(429, "rate_limit_exceeded"),
            (Trouble::Waiting, Some(Some(Duration::from_secs(7))))
        );
        assert_eq!(said(503, "").0, Trouble::Unreachable);
        assert_eq!(said(400, "invalid_value").0, Trouble::Failed);
    }
}
