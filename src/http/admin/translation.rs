//! Which service translates lyrics, with which key and how much.
use super::*;
use crate::{
    http::client::lyrics_translation::{self as translation, Maker, Secret, Settings},
    jobs::settings,
};

/// More than any plan of one server needs.
const MOST: i64 = 1_000_000_000;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/translation",
            get_with(read, |op| {
                admin(op, "adminTranslation")
                    .summary("Read which services translate lyrics and how much they were used")
                    .response::<200, Json<Translation>>()
            })
            .put_with(set, |op| {
                let op = admin(op, "adminSetTranslation")
                    .summary("Choose the order and limits of the translators")
                    .response::<200, Json<Translation>>();
                errors::<400>(op, &["invalid_input"])
            }),
        )
        .api_route(
            "/v1/admin/translation/{translator}/key",
            put_with(set_key, |op| {
                let op = admin(op, "adminSetTranslationKey")
                    .summary("Store the API key of a translator")
                    .response::<200, Json<Translation>>();
                errors::<400>(op, &["invalid_input"])
            })
            .delete_with(remove_key, |op| {
                admin(op, "adminRemoveTranslationKey")
                    .summary("Remove the API key of a translator")
                    .response::<204, ()>()
            }),
        )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "TranslationSettings")]
struct Translation {
    /// The translators to use, the preferred one first. One without a key is
    /// passed over.
    order: Vec<&'static str>,
    /// The most characters that each translator gets in a month.
    characters_per_month: i64,
    /// The most characters that one account can use in a day.
    characters_per_account_and_day: i64,
    translators: Vec<Translator>,
}

#[derive(Serialize, JsonSchema)]
struct Translator {
    /// `deepl` or `google`.
    name: &'static str,
    label: &'static str,
    /// `no_key`, `ready`, `key_refused`, `limit_reached` or `waiting`. The key
    /// itself is never returned.
    state: &'static str,
    /// What it got in this month (UTC).
    characters_this_month: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TranslationChange")]
struct Change {
    /// Empty turns translation off. What was translated before still shows.
    order: Vec<String>,
    characters_per_month: i64,
    characters_per_account_and_day: i64,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TranslationKey")]
struct Key {
    /// It is stored encrypted and sent to its own service only.
    #[schemars(with = "String")]
    key: Secret,
}

#[derive(Deserialize, JsonSchema)]
struct Which {
    /// `deepl` or `google`.
    translator: String,
}

impl Which {
    fn maker(&self) -> Result<Maker> {
        Maker::named(&self.translator).ok_or_else(hidden)
    }
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<Translation>> {
    let settings = Settings::read(&pool).await?;
    let mut translators = Vec::new();
    for maker in Maker::ALL {
        translators.push(Translator {
            name: maker.name(),
            label: maker.label(),
            state: translation::state(&settings, maker),
            characters_this_month: translation::used(&pool, maker).await?,
        });
    }
    Ok(Json(Translation {
        order: settings.order.iter().map(|maker| maker.name()).collect(),
        characters_per_month: settings.month,
        characters_per_account_and_day: settings.day,
        translators,
    }))
}

async fn set(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<Change>,
) -> Result<Json<Translation>> {
    let twice = data
        .order
        .iter()
        .enumerate()
        .any(|(at, name)| data.order[..at].contains(name));
    let known = data.order.iter().all(|name| Maker::named(name).is_some());
    let limits = [
        data.characters_per_month,
        data.characters_per_account_and_day,
    ];
    if twice || !known || limits.iter().any(|limit| !(0..=MOST).contains(limit)) {
        return Err(invalid());
    }
    let order = match data.order.as_slice() {
        [] => "none".to_owned(),
        order => order.join(","),
    };
    let mut tx = pool.begin().await?;
    for (name, value) in [
        (translation::ORDER_SETTING, order),
        (translation::MONTH_SETTING, limits[0].to_string()),
        (translation::DAY_SETTING, limits[1].to_string()),
    ] {
        settings::store(&mut tx, name, Some(&value))
            .await
            .map_err(ApiError::unavailable)?;
        let subject = format!("{name}={value}");
        audit(&mut tx, &actor, "translation.configured", subject).await?;
    }
    tx.commit().await?;
    read(actor, State(pool)).await
}

async fn store(pool: &PgPool, actor: &Admin, maker: Maker, key: Option<&Secret>) -> Result<()> {
    let action = match key {
        Some(_) => "translation.key_stored",
        None => "translation.key_removed",
    };
    let mut tx = pool.begin().await?;
    translation::set_key(&mut tx, maker, key)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, actor, action, maker.name()).await?;
    tx.commit().await?;
    translation::wake(maker);
    Ok(())
}

async fn set_key(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(which): Path<Which>,
    Json(data): Json<Key>,
) -> Result<Json<Translation>> {
    let maker = which.maker()?;
    if !data.key.sound() {
        return Err(invalid());
    }
    store(&pool, &actor, maker, Some(&data.key)).await?;
    read(actor, State(pool)).await
}

async fn remove_key(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(which): Path<Which>,
) -> Result<StatusCode> {
    store(&pool, &actor, which.maker()?, None).await?;
    Ok(StatusCode::NO_CONTENT)
}
