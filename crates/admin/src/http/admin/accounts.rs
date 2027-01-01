use super::*;
use crate::http::playback::Abilities;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/admin/users",
            get_with(users, |op| {
                admin(op, "adminUsers")
                    .summary("List local accounts, grants and session counts")
                    .response::<200, Json<Vec<User>>>()
            })
            .post_with(create, |op| {
                admin(op, "adminCreateUser")
                    .summary("Create an account without media access")
                    .response::<201, Json<Created>>()
            }),
        )
        .api_route(
            "/v1/admin/users/{id}",
            patch_with(change, |op| {
                errors::<422>(admin(op, "adminChangeUser"), &["invalid_username"])
                    .summary("Change username, access, role, password or enabled state")
                    .response::<204, ()>()
            })
            .delete_with(remove, |op| {
                admin(op, "adminDeleteUser")
                    .summary("Remove another account, its progress, grants and sessions")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/users/{id}/two-step",
            delete_with(disable_two_step, |op| {
                admin(op, "adminDisableTwoStep")
                    .summary("Turn off two-step sign-in for an account")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/sessions",
            get_with(sessions, |op| {
                admin(op, "adminSessions")
                    .summary("Inspect unexpired sign-ins and API tokens across accounts")
                    .response::<200, Json<Vec<SignIn>>>()
            }),
        )
        .api_route(
            "/v1/admin/sessions/{id}",
            delete_with(revoke, |op| {
                admin(op, "adminRevokeSession")
                    .summary("Revoke one sign-in or API token and its file tickets")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/sessions/{id}/abilities",
            put_with(set_abilities, |op| {
                admin(op, "adminSetDeviceAbilities")
                    .summary("Say what the device behind a sign-in can and cannot play")
                    .response::<204, ()>()
            }),
        )
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct User {
    id: Uuid,
    username: String,
    admin: bool,
    enabled: bool,
    two_step: bool,
    library_ids: Vec<Uuid>,
    /// The account gets every library, also the ones added later.
    all_libraries: bool,
    #[sqlx(flatten)]
    streaming: crate::rights::Streaming,
    /// The account's own limits outside the home networks. Null is what the
    /// server has, and 0 is no limit.
    #[sqlx(flatten)]
    outside: crate::rights::Outside,
    #[sqlx(flatten)]
    permissions: crate::rights::Permissions,
    #[sqlx(flatten)]
    age: crate::rights::Age,
    sessions: i64,
    /// Time played in the last 30 days, without pauses and seeks.
    played_ms_30d: i64,
    last_played_at: Option<crate::Timestamp>,
}

async fn users(_: AccountAdmin, State(pool): State<PgPool>) -> Result<Json<Vec<User>>> {
    Ok(Json(sqlx::query_as("SELECT id,username,is_admin admin,NOT disabled AS enabled,all_libraries,
        EXISTS(SELECT FROM account_two_step WHERE account_id=a.id AND enabled_at IS NOT NULL) two_step,
        max_video_height,max_video_kbps,max_music_kbps,may_convert_video,max_streams,
        outside_max_streams,outside_max_video_height,outside_max_video_kbps,outside_max_music_kbps,
        may_download,max_age,show_unrated,(is_admin OR may_edit_metadata) AS may_edit_metadata,
        (is_admin OR may_see_activity) AS may_see_activity,
        (is_admin OR may_translate) AS may_translate,
        (is_admin OR may_fetch_subtitles) AS may_fetch_subtitles,
        (is_admin OR may_use_ai) AS may_use_ai,
        (is_admin OR coalesce(may_share_playing,max_age IS NULL)) AS may_share_playing,
        (is_admin OR may_use_mcp) AS may_use_mcp,
        (is_admin OR may_request) AS may_request,
        ARRAY(SELECT library_id FROM library_access WHERE account_id=a.id ORDER BY library_id) library_ids,
        (SELECT count(*) FROM account_sessions WHERE account_id=a.id AND NOT api_token AND revoked_at IS NULL AND expires_at>now()) sessions,
        (SELECT coalesce(sum(played_ms),0)::bigint FROM play_events WHERE account_id=a.id AND started_at>now()-interval '30 days') played_ms_30d,
        (SELECT last_at FROM play_events WHERE account_id=a.id ORDER BY started_at DESC LIMIT 1) last_played_at
        FROM accounts a ORDER BY username").fetch_all(&pool).await?))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NewUser {
    username: String,
    password: String,
}
#[derive(Serialize, JsonSchema)]
struct Created {
    id: Uuid,
}

async fn password_hash(password: String) -> Result<String> {
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    crate::account::validate_new_password(&password).map_err(|_| invalid())?;
    let permit = LIMIT
        .try_acquire()
        .map_err(|_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::account::hash(&password)
    })
    .await
    .map_err(ApiError::unavailable)?
    .map_err(ApiError::unavailable)
}

async fn create(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<NewUser>,
) -> Result<(StatusCode, Json<Created>)> {
    if !crate::account::valid_username(&input.username) {
        return Err(invalid());
    }
    let hash = password_hash(input.password).await?;
    let mut tx = pool.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(username,password_hash) VALUES ($1,$2) RETURNING id",
    )
    .bind(input.username)
    .bind(hash)
    .fetch_one(&mut *tx)
    .await?;
    audit(&mut tx, &actor, "user.created", id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(Created { id })))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AccountChanges")]
struct Change {
    username: Option<String>,
    enabled: Option<bool>,
    admin: Option<bool>,
    /// Replace the complete set of library grants. Omit to keep existing grants.
    /// A list ends `all_libraries`.
    library_ids: Option<Vec<Uuid>>,
    /// Grant every library, also the ones added later. `false` keeps the
    /// libraries the account has now. Do not send `true` with a list.
    all_libraries: Option<bool>,
    /// Replace all streaming limits. Omit to keep them. A stricter limit ends
    /// the account's running streams. An administrator cannot have any.
    streaming: Option<crate::rights::Streaming>,
    /// Replace all limits outside the home networks. Omit to keep them. Null is
    /// what the server has, and 0 is no limit. A stricter one ends what the
    /// account plays outside.
    outside: Option<crate::rights::Outside>,
    /// Replace all permissions. Omit to keep them. An administrator has
    /// them all.
    permissions: Option<crate::rights::SetPermissions>,
    /// Replace the age limit. Omit to keep it. A stricter one ends the
    /// account's running streams. An administrator cannot have one, and an
    /// account with one cannot edit metadata.
    age: Option<crate::rights::Age>,
    /// Making an account with limits an administrator lifts them. Without
    /// this the request is refused with `clears_limits`.
    #[serde(default)]
    clears_limits: bool,
    /// Resetting the password revokes all current sessions.
    password: Option<String>,
}

async fn change(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Change>,
) -> Result<StatusCode> {
    if id == actor.0.user && (input.enabled == Some(false) || input.admin == Some(false)) {
        return Err(conflict("cannot_remove_own_admin_access"));
    }
    if input.all_libraries == Some(true) && input.library_ids.is_some() {
        return Err(invalid());
    }
    if let Some(username) = &input.username {
        client::validate_username(username)?;
    }
    let hash = match input.password {
        Some(p) => Some(password_hash(p).await?),
        None => None,
    };
    let mut tx = pool.begin().await?;
    let all = input
        .all_libraries
        .or(input.library_ids.as_ref().map(|_| false));
    if all.is_some() {
        crate::rights::lock_library_grants(&mut tx).await?;
    }
    check_actor(&mut tx, &actor).await?;
    let current: bool = sqlx::query_scalar("SELECT is_admin FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let admin_after = input.admin.unwrap_or(current);
    if let Some(streaming) = &input.streaming {
        if !streaming.valid() {
            return Err(invalid());
        }
        if admin_after && streaming.limited() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "admin_limit"));
        }
    }
    if let Some(outside) = &input.outside {
        if !outside.valid(true) {
            return Err(invalid());
        }
        if admin_after && *outside != crate::rights::Outside::default() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "admin_limit"));
        }
    }
    if admin_after && input.permissions.is_some_and(|may| !may.may_download) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "admin_limit"));
    }
    if let Some(age) = &input.age {
        if !age.valid() {
            return Err(invalid());
        }
        if admin_after && age.max_age.is_some() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "admin_limit"));
        }
    }
    // Editing shows every title of a library, so the two exclude each other.
    // An administrator's right to edit is its own, not a stored permission.
    if !admin_after {
        let (edits, limited): (bool, bool) = sqlx::query_as(
            "SELECT may_edit_metadata,max_age IS NOT NULL FROM accounts WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let edits = input.permissions.map_or(edits, |may| may.may_edit_metadata);
        let limited = input.age.map_or(limited, |age| age.max_age.is_some());
        if edits && limited {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "age_excludes_editing",
            ));
        }
        if let Some(share) = input.permissions.and_then(|may| may.may_share_playing) {
            crate::rights::choose_sharing(&mut tx, id, share, limited).await?;
        }
    }
    if admin_after && !current && crate::rights::has_limits(&mut tx, id).await? {
        if !input.clears_limits {
            return Err(conflict("clears_limits"));
        }
        crate::rights::clear_limits(&mut tx, id).await?;
        audit(&mut tx, &actor, "user.limits", id).await?;
    }
    sqlx::query(
        "UPDATE accounts SET disabled=coalesce(NOT $2,disabled),is_admin=coalesce($3,is_admin),
        password_hash=coalesce($4,password_hash) WHERE id=$1",
    )
    .bind(id)
    .bind(input.enabled)
    .bind(input.admin)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;
    if hash.is_some()
        || input.enabled == Some(false)
        || input.admin.is_some_and(|admin| admin != current)
    {
        crate::account::revoke(&mut *tx, crate::account::Revoke::All(id)).await?;
    }
    if let Some(streaming) = input.streaming {
        crate::rights::set_streaming(&mut tx, id, streaming).await?;
        audit(&mut tx, &actor, "user.limits", id).await?;
    }
    if let Some(outside) = input.outside {
        crate::rights::set_outside(&mut tx, id, outside).await?;
        audit(&mut tx, &actor, "user.limits", id).await?;
    }
    // The limit first: lifting it frees the permission to edit, and the other
    // way round the permission has to go first.
    if let Some(age) = input.age.filter(|age| age.max_age.is_none()) {
        crate::rights::set_age(&mut tx, id, age).await?;
        audit(&mut tx, &actor, "user.limits", id).await?;
    }
    if let Some(permissions) = input.permissions {
        crate::rights::set_permissions(&mut tx, id, permissions).await?;
        audit(&mut tx, &actor, "user.permissions", id).await?;
        if permissions.may_use_ai.is_some() {
            crate::http::note_change(&mut tx, Some(id), "/v1/account/ai").await?;
        }
        if permissions.may_use_mcp.is_some() {
            crate::http::note_change(&mut tx, Some(id), "/v1/account/mcp").await?;
        }
        if permissions.may_request.is_some() {
            crate::http::note_change(&mut tx, Some(id), "/v1/requests").await?;
        }
    }
    if let Some(age) = input.age.filter(|age| age.max_age.is_some()) {
        crate::rights::set_age(&mut tx, id, age).await?;
        audit(&mut tx, &actor, "user.limits", id).await?;
    }
    if let Some(all) = all {
        crate::rights::set_all_libraries(&mut tx, id, all).await?;
        if input.library_ids.is_none() {
            audit(&mut tx, &actor, "user.grants", id).await?;
        }
    }
    if let Some(grants) = input.library_ids {
        sqlx::query("DELETE FROM library_access WHERE account_id=$1 AND NOT(library_id=ANY($2))")
            .bind(id)
            .bind(&grants)
            .execute(&mut *tx)
            .await?;
        let available: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM libraries WHERE id=ANY($1) AND removed_at IS NULL ORDER BY id FOR SHARE",
        )
        .bind(&grants)
        .fetch_all(&mut *tx)
        .await?;
        if grants.iter().any(|id| !available.contains(id)) {
            return Err(invalid());
        }
        sqlx::query(
            "INSERT INTO library_access(account_id,library_id)
             SELECT $1,unnest($2::uuid[]) ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(&available)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM playbacks t USING library_files f,library_paths l
             WHERE t.account_id=$1 AND t.file_id=f.id AND l.id=f.library_path_id
               AND NOT(l.library_id=ANY($2))",
        )
        .bind(id)
        .bind(grants)
        .execute(&mut *tx)
        .await?;
        audit(&mut tx, &actor, "user.grants", id).await?;
    }
    if input.admin.is_some() {
        audit(&mut tx, &actor, "user.role", id).await?;
    }
    if input.enabled.is_some() {
        audit(&mut tx, &actor, "user.status", id).await?;
    }
    if hash.is_some() {
        audit(&mut tx, &actor, "user.password", id).await?;
    }
    if let Some(username) = &input.username {
        client::rename_account(&mut tx, id, actor.0.user, username, "user.username_changed")
            .await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn disable_two_step(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    check_actor(&mut tx, &actor).await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if crate::account::two_step::remove(&mut tx, id).await? {
        audit(&mut tx, &actor, "user.two_step_off", id).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn check_actor(tx: &mut PgConnection, actor: &Admin) -> Result<()> {
    // The acting administrator must still have access after concurrent edits.
    // Nobody can demote, disable or remove itself, so the actor stays.
    let admins = crate::rights::lock_administrators(tx).await?;
    if !admins.contains(&actor.0.user) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "admin_required"));
    }
    Ok(())
}

async fn remove(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    if id == actor.0.user {
        return Err(conflict("cannot_remove_own_admin_access"));
    }
    let mut tx = pool.begin().await?;
    check_actor(&mut tx, &actor).await?;
    audit(&mut tx, &actor, "user.deleted", id).await?;
    sqlx::query("DELETE FROM accounts WHERE id=$1 RETURNING id")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct SignIn {
    client_name: Option<String>,
    id: Uuid,
    user_id: Uuid,
    username: String,
    current: bool,
    created_at: crate::Timestamp,
    /// The year 9999 when an API token does not expire.
    expires_at: crate::Timestamp,
    valid_tickets: i64,
    api_token: bool,
    /// `jellyfin` or `subsonic`. Null is one of Heya's own apps, or a token.
    app: Option<String>,
    /// What an administrator says of the device. Null leaves it to the app.
    #[sqlx(flatten)]
    abilities: Abilities,
}

async fn sessions(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<SignIn>>> {
    Ok(Json(sqlx::query_as("SELECT s.id,s.device_name AS client_name,s.account_id user_id,a.username,s.id=$1 AS current,s.created_at,s.expires_at,s.api_token,s.app,
        d.av1,d.hevc,d.ten_bit,d.hdr,d.dts,d.truehd,d.max_height,
        (SELECT count(*) FROM playbacks t WHERE t.account_session_id=s.id AND t.expires_at>now()) valid_tickets
        FROM account_sessions s JOIN accounts a ON a.id=s.account_id
        LEFT JOIN device_abilities d ON d.account_id=s.account_id AND d.app=coalesce(s.app,'') AND d.device_name=s.device_name
        WHERE s.revoked_at IS NULL AND s.expires_at>now() ORDER BY s.created_at DESC")
        .bind(actor.0.id).fetch_all(&pool).await?))
}

/// It holds from the next start of a film.
async fn set_abilities(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(new): Json<Abilities>,
) -> Result<StatusCode> {
    if new
        .max_height
        .is_some_and(|height| ![480, 720, 1080, 1440, 2160].contains(&height))
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_height"));
    }
    let mut tx = pool.begin().await?;
    audit(&mut tx, &actor, "device.abilities", id).await?;
    if !new.keep(&mut tx, id).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "device_unnamed"));
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<StatusCode> {
    let mut tx = pool.begin().await?;
    audit(&mut tx, &actor, "session.revoked", id).await?;
    let target = crate::account::Revoke::One { id, owner: None };
    if crate::account::revoke(&mut *tx, target).await? == 0 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
