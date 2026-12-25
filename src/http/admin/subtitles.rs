//! The OpenSubtitles account of the server and how much each account may use.
use super::*;
use crate::{
    http::playback::opensubtitles::{self, Account, Secret},
    jobs::settings,
};
use heya_metadata_client::api::subtitles::SubtitleAccount;

/// More than any plan allows.
const MOST: i32 = 10_000;

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/subtitles",
            get_with(read, |op| {
                admin(op, "adminSubtitles")
                    .summary("Read whether an OpenSubtitles account is stored and the share of each account")
                    .response::<200, Json<Subtitles>>()
            })
            .put_with(store, |op| {
                let op = admin(op, "adminSetSubtitleAccount")
                    .summary("Store the OpenSubtitles account of this server")
                    .response::<200, Json<Subtitles>>();
                errors::<400>(op, &["invalid_input"])
            })
            .patch_with(share, |op| {
                let op = admin(op, "adminSetSubtitleShare")
                    .summary("Set how many subtitles each account may download in a day")
                    .response::<200, Json<Subtitles>>();
                errors::<400>(op, &["invalid_input"])
            })
            .delete_with(remove, |op| {
                admin(op, "adminRemoveSubtitleAccount")
                    .summary("Remove the OpenSubtitles account of this server")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/subtitles/account",
            get_with(check, |op| {
                admin(op, "adminSubtitleAccount")
                    .summary("Check the OpenSubtitles account and its remaining downloads")
                    .response::<200, Json<SubtitleAccount>>()
            }),
        )
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "SubtitleSettings")]
struct Subtitles {
    /// Whether an account is stored. It is never returned.
    configured: bool,
    downloads_per_account_and_day: i32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SubtitleCredentials")]
struct Credentials {
    /// The key of an application, from the profile on opensubtitles.com.
    #[schemars(with = "String")]
    api_key: Secret,
    #[schemars(with = "String")]
    username: Secret,
    #[schemars(with = "String")]
    password: Secret,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SubtitleShare")]
struct Share {
    downloads_per_account_and_day: i32,
}

async fn shown(pool: &PgPool) -> Result<Json<Subtitles>> {
    Ok(Json(Subtitles {
        configured: Account::read(pool).await?.is_some(),
        downloads_per_account_and_day: opensubtitles::daily(pool).await?,
    }))
}

async fn read(_: Admin, State(pool): State<PgPool>) -> Result<Json<Subtitles>> {
    shown(&pool).await
}

async fn change(pool: &PgPool, actor: &Admin, account: Option<&Account>) -> Result<()> {
    let action = match account {
        Some(_) => "subtitles.account_stored",
        None => "subtitles.account_removed",
    };
    let mut tx = pool.begin().await?;
    opensubtitles::set_account(&mut tx, account)
        .await
        .map_err(ApiError::unavailable)?;
    audit(&mut tx, actor, action, "opensubtitles").await?;
    tx.commit().await?;
    opensubtitles::wake();
    Ok(())
}

async fn store(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(data): Json<Credentials>,
) -> Result<Json<Subtitles>> {
    let account = Account {
        key: data.api_key,
        username: data.username,
        password: data.password,
    };
    if !account.sound() {
        return Err(invalid());
    }
    change(&pool, &actor, Some(&account)).await?;
    shown(&pool).await
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<StatusCode> {
    change(&pool, &actor, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn share(
    actor: Admin,
    State(pool): State<PgPool>,
    Json(data): Json<Share>,
) -> Result<Json<Subtitles>> {
    let most = data.downloads_per_account_and_day;
    if !(0..=MOST).contains(&most) {
        return Err(invalid());
    }
    let mut tx = pool.begin().await?;
    settings::store(&mut tx, opensubtitles::DAY_SETTING, Some(&most.to_string()))
        .await
        .map_err(ApiError::unavailable)?;
    let subject = format!("{}={most}", opensubtitles::DAY_SETTING);
    audit(&mut tx, &actor, "subtitles.configured", subject).await?;
    tx.commit().await?;
    shown(&pool).await
}

/// The answer is kept for five minutes, so repeated checks do not reach
/// OpenSubtitles. Without an account here, the metadata service may have one.
async fn check(_: Admin, State(pool): State<PgPool>) -> Result<Json<SubtitleAccount>> {
    if let Some(account) = Account::read(&pool).await? {
        return Ok(Json(opensubtitles::status(&account).await));
    }
    let Ok(client) = crate::metadata::review_client() else {
        return Ok(Json(SubtitleAccount::default()));
    };
    let account = client
        .subtitle_account()
        .await
        .map_err(|error| ApiError::unavailable(anyhow::Error::from(error)))?;
    Ok(Json(account))
}
