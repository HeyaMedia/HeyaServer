//! Whether Heya may ask an AI provider, with which key, and for how much.
use super::*;
use crate::{
    http::ai::{self, Fit, Model, Offered, Prices, Question, Settings, Task, Trouble, Voice},
    jobs::settings,
    smb::Password,
};

/// Millionths of a dollar in a cent.
const CENT: f64 = 10_000.0;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/ai",
            get_with(read, |op| {
                admin(op, "adminAi")
                    .summary("Read how Heya may use an AI provider and what it cost")
                    .response::<200, Json<View>>()
            })
            .put_with(set, |op| {
                let op = admin(op, "adminSetAi")
                    .summary("Turn AI on or off, and choose the provider, the models and the limit")
                    .description("Another address removes the stored key.")
                    .response::<200, Json<View>>();
                errors::<400>(op, &["invalid_input"])
            }),
        )
        .api_route(
            "/v1/admin/ai/key",
            put_with(set_key, |op| {
                let op = admin(op, "adminSetAiKey")
                    .summary("Store the API key of the AI provider")
                    .response::<200, Json<View>>();
                errors::<400>(op, &["invalid_input"])
            })
            .delete_with(remove_key, |op| {
                admin(op, "adminRemoveAiKey")
                    .summary("Remove the API key of the AI provider")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/ai/test",
            post_with(test, |op| {
                let op = admin(op, "adminTestAi")
                    .summary("Ask the AI provider one short question")
                    .description("With a task, its model makes something small of the kind that the task needs: a sentence, a picture or a spoken word. What it costs counts for the limit. It works while AI is off.")
                    .response::<200, Json<Tested>>();
                errors::<400>(op, &["invalid_input"])
            }),
        )
        .api_route(
            "/v1/admin/ai/models",
            get_with(models, |op| {
                admin(op, "adminAiModels")
                    .summary("List the models that can be chosen for each task")
                    .description("The names come from the provider. They are kept for a day, or until the address or the key changes.")
                    .response::<200, Json<Choosable>>()
            }),
        )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiSettings")]
struct View {
    on: bool,
    address: String,
    /// `ready`, `off`, `no_key`, `key_refused`, `no_credit`, `limit_reached`
    /// or `waiting`. The key itself is never returned.
    state: &'static str,
    has_key: bool,
    /// Nothing is asked once this much is used in a month. 0 allows nothing.
    cents_per_month: i64,
    /// Rounded up.
    cents_used: i64,
    /// When the next month begins (UTC).
    month_ends_at: crate::Timestamp,
    tasks: Vec<TaskView>,
    /// The models that need no prices.
    models: Vec<KnownView>,
    /// Who speaks for each character of the radio host.
    host_voices: Vec<VoiceView>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiHostVoice")]
struct VoiceView {
    character: &'static str,
    /// The chosen voice. Null is the suggested one. A person can choose
    /// another one for their own host.
    voice: Option<String>,
    suggested: &'static str,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiTask")]
struct TaskView {
    name: &'static str,
    /// In English, for a client that does not know the name.
    title: &'static str,
    on: bool,
    /// `text`, `pictures` or `speech`: what its model has to make.
    needs: &'static str,
    #[serde(flatten)]
    model: ModelView,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiKnownModel")]
struct KnownView {
    /// `text`, `pictures` or `speech`. It fits the tasks that need the same.
    makes: &'static str,
    #[serde(flatten)]
    model: ModelView,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiModel")]
struct ModelView {
    model: String,
    #[serde(flatten)]
    prices: Cents,
}

/// Cents for a million tokens, and for a minute.
#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiPrices")]
struct Cents {
    input_cents: f64,
    /// Input that the provider still has from the question before.
    cached_cents: f64,
    output_cents: f64,
    /// For a model that is paid by the time it listens and speaks.
    #[serde(default)]
    minute_cents: f64,
}

impl From<Prices> for Cents {
    fn from(prices: Prices) -> Self {
        let cents = |micros: i64| micros as f64 / CENT;
        Self {
            input_cents: cents(prices.input),
            cached_cents: cents(prices.cached),
            output_cents: cents(prices.output),
            minute_cents: cents(prices.minute),
        }
    }
}

impl Cents {
    /// None for what is no price.
    fn prices(self) -> Option<Prices> {
        let micros = |cents: f64| {
            (0.0..=100_000.0)
                .contains(&cents)
                .then(|| (cents * CENT).ceil() as i64)
        };
        Some(Prices {
            input: micros(self.input_cents)?,
            cached: micros(self.cached_cents)?,
            output: micros(self.output_cents)?,
            minute: micros(self.minute_cents)?,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiChange")]
struct Change {
    on: bool,
    /// HTTPS, or HTTP to a machine of the home network. The provider must have
    /// the Responses interface of OpenAI.
    address: String,
    /// Whole cents. 0 allows nothing.
    cents_per_month: i64,
    /// Those that are left out stay as they are.
    #[serde(default)]
    tasks: Vec<Choice>,
    /// Those that are left out stay as they are.
    #[serde(default)]
    host_voices: Vec<VoiceChoice>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiHostVoiceChoice")]
struct VoiceChoice {
    character: String,
    /// Any name, also one that is not in the list. Null is the suggested one.
    voice: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiChoice")]
struct Choice {
    name: String,
    /// Left out, it stays as it is.
    on: Option<bool>,
    model: String,
    /// Needed for a model that is not listed: without a price no limit holds.
    prices: Option<Cents>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiKey")]
struct Key {
    /// It is stored encrypted and sent to the chosen address only.
    #[schemars(with = "String")]
    key: Password,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiTest")]
struct Tested {
    /// `ready`, `no_key`, `key_refused`, `no_credit`, `limit_reached`,
    /// `model_unknown`, `no_tools`, `waiting`, `unreachable` or `failed`.
    /// `no_tools`: the model answers, but does not use what Heya offers it.
    result: &'static str,
    /// What it cost. Missing when nobody knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    cents: Option<f64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiTry")]
struct Try {
    task: String,
    /// Try this one before it is saved. Without it, the chosen one.
    model: Option<String>,
    /// Needed for a model whose prices are not known.
    prices: Option<Cents>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "AiModelsWish")]
struct Wish {
    /// Ask the provider again, at most every ten seconds.
    #[serde(default)]
    again: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiModels")]
struct Choosable {
    /// When the provider was asked.
    asked_at: Option<crate::Timestamp>,
    /// False when the provider names no models. `tasks` then has those that
    /// Heya knows, or none.
    listed: bool,
    /// Why the provider did not answer now: `no_key`, `key_refused`,
    /// `no_credit`, `waiting`, `unreachable` or `failed`. The last list stays.
    problem: Option<&'static str>,
    tasks: Vec<TaskModels>,
    /// The voices of the chosen model for the radio host. Another name can be
    /// chosen as well.
    voice_list: Vec<Voice>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiTaskModels")]
struct TaskModels {
    name: &'static str,
    /// The provider does not list the chosen model. Heya keeps asking for it.
    gone: bool,
    /// The provider shuts the chosen model down on this day.
    ends_on: Option<chrono::NaiveDate>,
    /// The best known first. Another name can be chosen as well.
    models: Vec<FitView>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "AiFit")]
struct FitView {
    model: String,
    /// `fits` when Heya knows that it can do the task well, or `other`.
    group: &'static str,
    /// `recommended`, `best` or `cheapest`.
    mark: Option<&'static str>,
    /// Missing when Heya does not know them. They are then needed to choose it.
    prices: Option<Cents>,
    ends_on: Option<chrono::NaiveDate>,
    /// About what a test of it costs.
    test_cents: Option<f64>,
}

impl From<Fit> for FitView {
    fn from(fit: Fit) -> Self {
        Self {
            model: fit.model,
            group: if fit.fits { "fits" } else { "other" },
            mark: fit.mark,
            prices: fit.prices.map(Cents::from),
            ends_on: fit.ends_on,
            test_cents: fit.try_cents,
        }
    }
}

async fn models(
    _: Admin,
    State(pool): State<PgPool>,
    Query(wish): Query<Wish>,
) -> Result<Json<Choosable>> {
    let settings = Settings::read(&pool).await?;
    let (offered, voice_list) = tokio::join!(
        Offered::read(&settings, wish.again),
        ai::voices(&settings, wish.again)
    );
    Ok(Json(Choosable {
        asked_at: offered.asked_at,
        listed: offered.listed(),
        problem: offered.trouble.map(Trouble::code),
        voice_list,
        tasks: Task::ALL
            .into_iter()
            .map(|task| {
                let chosen = settings.model(task).id;
                TaskModels {
                    name: task.name(),
                    gone: offered.gone(&chosen),
                    ends_on: offered.ends_on(&chosen),
                    models: offered.fits(task).into_iter().map(FitView::from).collect(),
                }
            })
            .collect(),
    }))
}

/// A model that the task can use, with prices that hold the limit.
fn chosen(task: Task, model: &str, prices: Option<Cents>) -> Result<Model> {
    let prices = match prices {
        Some(cents) => Some(cents.prices().ok_or_else(invalid)?),
        None => None,
    };
    Model::new(model, prices)
        .filter(|model| task.takes(model))
        .ok_or_else(invalid)
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<View>> {
    let settings = Settings::read(&pool).await?;
    let trouble = settings.state(&pool, Task::Assistant).await?;
    let month_ends_at = sqlx::query_scalar(
        "SELECT (date_trunc('month',now() AT TIME ZONE 'utc')+interval '1 month') AT TIME ZONE 'utc'",
    )
    .fetch_one(&pool)
    .await?;
    let model = |model: Model| ModelView {
        prices: model.prices.into(),
        model: model.id,
    };
    Ok(Json(View {
        on: settings.on,
        state: trouble.map_or("ready", Trouble::code),
        has_key: settings.has_key(),
        cents_per_month: settings.month,
        cents_used: ai::used_cents(&pool).await?,
        month_ends_at,
        tasks: Task::ALL
            .into_iter()
            .map(|task| TaskView {
                name: task.name(),
                title: task.title(),
                on: settings.has(task),
                needs: task.needs().name(),
                model: model(settings.model(task)),
            })
            .collect(),
        models: ai::MODELS
            .iter()
            .map(|known| KnownView {
                makes: known.makes.name(),
                model: ModelView {
                    model: known.id.into(),
                    prices: known.prices.into(),
                },
            })
            .collect(),
        host_voices: ai::CHARACTERS
            .iter()
            .map(|one| VoiceView {
                character: one.code,
                voice: settings.voice(one.code).map(str::to_owned),
                suggested: ai::suggested(one.code, &settings.model(Task::Host)),
            })
            .collect(),
        address: settings.address,
    }))
}

// The limit is money, so a personal token cannot change it.
async fn set(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(data): Json<Change>,
) -> Result<Json<View>> {
    let address = ai::address(&data.address).ok_or_else(invalid)?;
    if !(0..=ai::MOST_CENTS).contains(&data.cents_per_month) {
        return Err(invalid());
    }
    let mut values = vec![
        (ai::ON_SETTING, data.on.to_string()),
        (ai::ADDRESS_SETTING, address.clone()),
        (ai::MONTH_SETTING, data.cents_per_month.to_string()),
    ];
    for choice in &data.tasks {
        let task = Task::named(&choice.name).ok_or_else(invalid)?;
        let model = chosen(task, &choice.model, choice.prices)?;
        if values.iter().any(|(name, _)| *name == task.setting()) {
            return Err(invalid());
        }
        values.push((task.setting(), model.stored()));
        if let Some(on) = choice.on {
            values.push((task.off_setting(), (!on).to_string()));
        }
    }
    let mut voices: Vec<(String, Option<String>)> = Vec::new();
    for choice in data.host_voices {
        let character = ai::CHARACTERS
            .iter()
            .find(|one| one.code == choice.character)
            .ok_or_else(invalid)?;
        let name = ai::voice_setting(character.code);
        let voice = choice.voice.map(|voice| voice.trim().to_owned());
        if voice.as_deref().is_some_and(|voice| !ai::is_voice(voice))
            || voices.iter().any(|(one, _)| *one == name)
        {
            return Err(invalid());
        }
        voices.push((name, voice));
    }
    let moved = Settings::read(&pool).await?.address != address;
    let mut tx = pool.begin().await?;
    if moved {
        ai::set_key(&mut tx, &address, None)
            .await
            .map_err(ApiError::unavailable)?;
    }
    for (name, value) in values {
        settings::store(&mut tx, name, Some(&value))
            .await
            .map_err(ApiError::unavailable)?;
        audit(&mut tx, &actor, "ai.configured", format!("{name}={value}")).await?;
    }
    for (name, voice) in voices {
        settings::store(&mut tx, &name, voice.as_deref())
            .await
            .map_err(ApiError::unavailable)?;
        let voice = voice.unwrap_or_default();
        audit(&mut tx, &actor, "ai.configured", format!("{name}={voice}")).await?;
    }
    ai::tell_accounts(&mut tx).await?;
    tx.commit().await?;
    read(actor, State(pool)).await
}

async fn store(pool: &PgPool, actor: &Admin, key: Option<&Password>) -> Result<()> {
    let action = match key {
        Some(_) => "ai.key_stored",
        None => "ai.key_removed",
    };
    let address = Settings::read(pool).await?.address;
    let mut tx = pool.begin().await?;
    ai::set_key(&mut tx, &address, key)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, actor, action, &address).await?;
    ai::tell_accounts(&mut tx).await?;
    tx.commit().await?;
    ai::wake();
    Ok(())
}

async fn set_key(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(data): Json<Key>,
) -> Result<Json<View>> {
    if !ai::sound(&data.key) {
        return Err(invalid());
    }
    store(&pool, &actor, Some(&data.key)).await?;
    read(actor, State(pool)).await
}

async fn remove_key(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<StatusCode> {
    store(&pool, &actor, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

// The caller can say what a model costs, so a personal token cannot do this.
async fn test(
    AccountAdmin(_): AccountAdmin,
    State(pool): State<PgPool>,
    wish: Option<Json<Try>>,
) -> Result<Json<Tested>> {
    ai::wake();
    let mut settings = Settings::read(&pool).await?;
    settings.on = true;
    // The app waits for a minute.
    let wait = std::time::Duration::from_secs(55);
    let Some(Json(wish)) = wish else {
        return first(&pool, &settings, wait).await;
    };
    let task = Task::named(&wish.task).ok_or_else(invalid)?;
    if let Some(model) = &wish.model {
        settings = settings.with(task, chosen(task, model, wish.prices)?);
    }
    let tried = tokio::time::timeout(wait, ai::attempt(&pool, &settings, task)).await;
    Ok(Json(match tried {
        Ok(tried) => Tested {
            result: tried.result,
            cents: tried.cents,
        },
        Err(_) => Tested {
            result: Trouble::Unreachable.code(),
            cents: None,
        },
    }))
}

/// Whether there is an answer at all.
async fn first(
    pool: &PgPool,
    settings: &Settings,
    wait: std::time::Duration,
) -> Result<Json<Tested>> {
    let question = Question {
        task: Task::Assistant,
        instructions: "Answer with the word yes.",
        input: &[serde_json::json!({"role": "user", "content": "Do you hear me?"})],
        tools: &[],
        shape: None,
        most: 200,
    };
    let asked = ai::ask(pool, settings, question, |_: &str| {});
    let answer = tokio::time::timeout(wait, asked)
        .await
        .unwrap_or(Err(Trouble::Unreachable));
    Ok(Json(match answer {
        Ok(reply) => Tested {
            result: "ready",
            cents: reply.micros.map(|micros| micros as f64 / CENT),
        },
        Err(trouble) => Tested {
            result: trouble.code(),
            cents: None,
        },
    }))
}
