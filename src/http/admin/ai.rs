//! Whether Heya may ask an AI provider, with which key, and for how much.
use super::*;
use crate::{
    http::ai::{self, Model, Prices, Question, Settings, Task, Trouble},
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
                admin(op, "adminTestAi")
                    .summary("Ask the AI provider one short question")
                    .description("It costs a fraction of a cent, which counts for the limit. It works while AI is off.")
                    .response::<200, Json<Tested>>()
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

/// Cents for a million tokens.
#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AiPrices")]
struct Cents {
    input_cents: f64,
    /// Input that the provider still has from the question before.
    cached_cents: f64,
    output_cents: f64,
}

impl From<Prices> for Cents {
    fn from(prices: Prices) -> Self {
        let cents = |micros: i64| micros as f64 / CENT;
        Self {
            input_cents: cents(prices.input),
            cached_cents: cents(prices.cached),
            output_cents: cents(prices.output),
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
    /// `model_unknown`, `waiting`, `unreachable` or `failed`.
    result: &'static str,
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
        let prices = match choice.prices {
            Some(cents) => Some(cents.prices().ok_or_else(invalid)?),
            None => None,
        };
        let model = Model::new(&choice.model, prices)
            .filter(|model| task.takes(model))
            .ok_or_else(invalid)?;
        if values.iter().any(|(name, _)| *name == task.setting()) {
            return Err(invalid());
        }
        values.push((task.setting(), model.stored()));
        if let Some(on) = choice.on {
            values.push((task.off_setting(), (!on).to_string()));
        }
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

async fn test(_: Admin, State(pool): State<PgPool>) -> Result<Json<Tested>> {
    ai::wake();
    let mut settings = Settings::read(&pool).await?;
    settings.on = true;
    let question = Question {
        task: Task::Assistant,
        instructions: "Answer with the word yes.",
        input: &[serde_json::json!({"role": "user", "content": "Do you hear me?"})],
        tools: &[],
        shape: None,
        most: 200,
    };
    // Shorter than the time that a change may take.
    let wait = std::time::Duration::from_secs(8);
    let asked = ai::ask(&pool, &settings, question, |_: &str| {});
    let answer = tokio::time::timeout(wait, asked)
        .await
        .unwrap_or(Err(Trouble::Unreachable));
    Ok(Json(Tested {
        result: answer.err().map_or("ready", Trouble::code),
    }))
}
