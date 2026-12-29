//! The Import/Export page: outside services, previews and imports of their
//! lists, linked lists, and the servers that an administrator allows.
use aide::{
    axum::{
        ApiRouter,
        routing::{delete_with, get_with, patch_with, post_with, put_with},
    },
    transform::TransformOperation,
};
use axum::{
    Json,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::{
    ApiError,
    admin::{self, AccountAdmin, Admin, errors},
    client::{self, SignedIn},
};
use crate::{
    scrobble::playlists,
    services::{
        self, connect, files,
        links::{self, Choice, Filter},
        plays, plex, runs, write,
    },
};

/// The rows of one page at most.
const MAX_PAGE: usize = 500;
/// A Google Takeout with playlists, music library and history fits easily.
const MAX_FILE: usize = 64 << 20;
/// What stops a write.
const WRITE_ERRORS: &[&str] = &[
    "not_linked",
    "not_connected",
    "unsupported",
    "smart_playlist",
    "read_only",
    "storage_unavailable",
    "remote_changed",
    "changed",
    "busy",
    "write_unfinished",
];

fn signed_in(op: TransformOperation<'_>) -> TransformOperation<'_> {
    client::signed_in(op).tag("Services")
}

fn failed(error: anyhow::Error) -> ApiError {
    let Some(code) = services::code(&error) else {
        return ApiError::unavailable(error);
    };
    let status = match code {
        "not_found" | "remote_missing" => StatusCode::NOT_FOUND,
        "invalid_input" | "not_plex" | "unreadable_file" | "file_too_large" | "no_playlists"
        | "too_many_lists" => StatusCode::BAD_REQUEST,
        "server_unreachable" | "service_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "too_soon" => StatusCode::TOO_MANY_REQUESTS,
        "write_failed" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
    };
    ApiError::new(status, code)
}

fn database(error: sqlx::Error) -> ApiError {
    ApiError::unavailable(error)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceContent")]
struct Content {
    kind: &'static str,
    /// `in` brings lists from the service here.
    directions: Vec<&'static str>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceServerChoice")]
struct ServerChoice {
    id: Uuid,
    name: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceCard")]
struct Card {
    service: &'static str,
    name: &'static str,
    sign_in: &'static str,
    contents: Vec<Content>,
    /// The servers that an account can choose. Empty until an administrator
    /// adds one.
    servers: Vec<ServerChoice>,
    connection: Option<connect::Connection>,
    /// The newest run of this account that the server still knows.
    run: Option<runs::View>,
    /// The preview or import of plays that the server still knows.
    play_preview: Option<plays::View>,
    /// The last import of plays.
    plays: Option<plays::Last>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceCards")]
struct Cards {
    services: Vec<Card>,
}

async fn cards(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<Cards>, ApiError> {
    let servers: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,name FROM service_servers ORDER BY lower(name),id")
            .fetch_all(&pool)
            .await
            .map_err(database)?;
    Ok(Json(Cards {
        services: vec![Card {
            service: connect::PLEX,
            name: "Plex",
            sign_in: "pin",
            contents: vec![Content {
                kind: "playlists",
                directions: vec!["in"],
            }],
            servers: servers
                .into_iter()
                .map(|(id, name)| ServerChoice { id, name })
                .collect(),
            connection: connect::connection(&pool, session.user)
                .await
                .map_err(database)?,
            run: runs::latest(session.user),
            play_preview: plays::latest(session.user),
            plays: plays::last(&pool, session.user).await.map_err(failed)?,
        }],
    }))
}

async fn disconnect(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<StatusCode, ApiError> {
    runs::forget(&pool, session.user).await.map_err(database)?;
    plays::forget(session.user);
    connect::disconnect(&pool, session.user)
        .await
        .map_err(database)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "StartServiceSignIn")]
struct StartSignIn {}

async fn start_sign_in(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(StartSignIn {}): Json<StartSignIn>,
) -> Result<Json<connect::SignIn>, ApiError> {
    connect::start_sign_in(&pool, session.user, session.admin)
        .await
        .map(Json)
        .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ChooseServiceServer")]
struct ChooseServer {
    machine_id: String,
}

async fn choose_server(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Json(input): Json<ChooseServer>,
) -> Result<Json<connect::SignIn>, ApiError> {
    connect::choose(
        &pool,
        session.user,
        session.admin,
        path.id,
        &input.machine_id,
    )
    .map(Json)
    .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ServiceIdPath")]
struct IdPath {
    id: Uuid,
}

async fn read_sign_in(
    SignedIn(session): SignedIn,
    Path(path): Path<IdPath>,
) -> Result<Json<connect::SignIn>, ApiError> {
    connect::sign_in(session.user, path.id)
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found"))
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceListLink")]
struct RemoteLink {
    list_id: Uuid,
    list_name: String,
    direction: String,
    synced_at: Option<DateTime<Utc>>,
    error: Option<String>,
    waiting: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceList")]
struct RemoteList {
    remote_id: String,
    name: String,
    /// `audio` or `video`.
    kind: &'static str,
    smart: bool,
    /// About how many entries it has: Plex also counts entries whose file is
    /// gone. A run gives the exact number.
    count: usize,
    changed_at: Option<DateTime<Utc>>,
    /// `too_long` or `empty` when it cannot be offered.
    reason: Option<&'static str>,
    link: Option<RemoteLink>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceLists")]
struct RemoteLists {
    lists: Vec<RemoteList>,
}

type LinkRow = (
    String,
    Uuid,
    Option<String>,
    String,
    Option<DateTime<Utc>>,
    Option<String>,
    Option<String>,
);

async fn remote_lists(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<RemoteLists>, ApiError> {
    let opened = connect::open(&pool, session.user).await.map_err(failed)?;
    let remote = opened.server.playlists().await;
    connect::note(&pool, opened.id, remote.as_ref().err().map(|stop| stop.0))
        .await
        .map_err(database)?;
    let remote = remote.map_err(|stop| failed(stop.into()))?;
    let links: Vec<LinkRow> = sqlx::query_as(
        "SELECT k.remote_id,l.id,l.name,k.direction,k.synced_at,k.error,k.waiting
         FROM list_links k JOIN lists l ON l.origin='saved' AND l.id=k.list_id
         WHERE k.connection_id=$1 AND l.account_id=$2",
    )
    .bind(opened.id)
    .bind(session.user)
    .fetch_all(&pool)
    .await
    .map_err(database)?;
    Ok(Json(RemoteLists {
        lists: remote
            .into_iter()
            .map(|list: plex::Playlist| {
                let link = links
                    .iter()
                    .find(|link| link.0 == list.id)
                    .map(|link| RemoteLink {
                        list_id: link.1,
                        list_name: link.2.clone().unwrap_or_default(),
                        direction: link.3.clone(),
                        synced_at: link.4,
                        error: link.5.clone(),
                        waiting: link.6.clone(),
                    });
                RemoteList {
                    reason: runs::reason(&list),
                    remote_id: list.id,
                    name: list.name,
                    kind: list.kind,
                    smart: list.smart,
                    count: list.count,
                    changed_at: list.changed_at,
                    link,
                }
            })
            .collect(),
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "StartImportRun")]
struct StartRun {
    preview: bool,
    /// An earlier preview, whose choices made by hand the import takes over.
    #[serde(default)]
    from_run: Option<Uuid>,
    lists: Vec<runs::Wanted>,
}

async fn start_run(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Json(input): Json<StartRun>,
) -> Result<(StatusCode, Json<runs::View>), ApiError> {
    let view = runs::start(
        &pool,
        session.user,
        input.preview,
        input.from_run,
        input.lists,
    )
    .await
    .map_err(failed)?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ImportFileQuery")]
struct FileQuery {
    /// The name of the file. A playlist without a name takes it.
    name: String,
}

async fn preview_file(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Query(query): Query<FileQuery>,
    body: Bytes,
) -> Result<(StatusCode, Json<runs::View>), ApiError> {
    // One file at a time: unpacked, each takes much memory.
    static READING: Semaphore = Semaphore::const_new(1);
    let turn = READING.acquire().await.map_err(ApiError::unavailable)?;
    let read = move || {
        let _turn = turn;
        files::read(&query.name, &body)
    };
    let lists = tokio::task::spawn_blocking(read)
        .await
        .map_err(ApiError::unavailable)?
        .map_err(|stop| failed(stop.into()))?;
    let view =
        runs::preview_file(&pool, session.user, lists).map_err(|stop| failed(stop.into()))?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ImportFileLists")]
struct FileLists {
    lists: Vec<runs::Wanted>,
}

async fn import_file(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<RunPath>,
    Json(input): Json<FileLists>,
) -> Result<(StatusCode, Json<runs::View>), ApiError> {
    let view = runs::import_file(&pool, session.user, path.run, input.lists)
        .map_err(|stop| failed(stop.into()))?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ImportRunPath")]
struct RunPath {
    run: Uuid,
}

async fn read_run(
    SignedIn(session): SignedIn,
    Path(path): Path<RunPath>,
) -> Result<Json<runs::View>, ApiError> {
    runs::view(session.user, path.run)
        .map(Json)
        .map_err(|stop| failed(stop.into()))
}

async fn stop_run(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<RunPath>,
) -> Result<Json<runs::View>, ApiError> {
    runs::stop(&pool, session.user, path.run)
        .await
        .map(Json)
        .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ImportRowsQuery")]
struct PageQuery {
    filter: Option<Filter>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

impl PageQuery {
    fn limit(&self) -> usize {
        self.limit.unwrap_or(100).clamp(1, MAX_PAGE)
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ImportRunListPath")]
struct RunListPath {
    run: Uuid,
    remote: String,
}

async fn run_rows(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<RunListPath>,
    Query(query): Query<PageQuery>,
) -> Result<Json<links::Rows>, ApiError> {
    runs::read_rows(
        &pool,
        session.user,
        path.run,
        &path.remote,
        query.filter,
        query.offset,
        query.limit(),
    )
    .await
    .map(Json)
    .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ImportRunRowPath")]
struct RunRowPath {
    run: Uuid,
    remote: String,
    position: usize,
}

async fn choose_in_run(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<RunRowPath>,
    Json(choice): Json<Choice>,
) -> Result<Json<links::Row>, ApiError> {
    runs::choose(
        &pool,
        session.user,
        path.run,
        &path.remote,
        path.position,
        choice,
    )
    .await
    .map(Json)
    .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PlayImportPath")]
struct PlayPath {
    id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "PlayImportRowPath")]
struct PlayRowPath {
    id: Uuid,
    position: usize,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "PlayImportWanted")]
struct PlaysWanted {
    kinds: Vec<plays::Kind>,
}

async fn start_plays(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<(StatusCode, Json<plays::View>), ApiError> {
    let view = plays::start(&pool, session.user).await.map_err(failed)?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

async fn read_plays(
    SignedIn(session): SignedIn,
    Path(path): Path<PlayPath>,
) -> Result<Json<plays::View>, ApiError> {
    plays::view(session.user, path.id)
        .map(Json)
        .map_err(|stop| failed(stop.into()))
}

async fn stop_plays(
    SignedIn(session): SignedIn,
    Path(path): Path<PlayPath>,
) -> Result<Json<plays::View>, ApiError> {
    plays::stop(session.user, path.id)
        .map(Json)
        .map_err(|stop| failed(stop.into()))
}

async fn play_rows(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlayPath>,
    Query(query): Query<PageQuery>,
) -> Result<Json<links::Rows>, ApiError> {
    plays::rows(
        &pool,
        session.user,
        path.id,
        query.filter.unwrap_or(Filter::Unsure),
        query.offset,
        query.limit(),
    )
    .await
    .map(Json)
    .map_err(failed)
}

async fn choose_play(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlayRowPath>,
    Json(choice): Json<Choice>,
) -> Result<Json<plays::View>, ApiError> {
    plays::choose(&pool, session.user, path.id, path.position, choice)
        .await
        .map(Json)
        .map_err(failed)
}

async fn import_plays(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<PlayPath>,
    Json(input): Json<PlaysWanted>,
) -> Result<(StatusCode, Json<plays::View>), ApiError> {
    let view = plays::import(&pool, session.user, path.id, input.kinds)
        .await
        .map_err(failed)?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

async fn undo_plays(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
) -> Result<Json<plays::Undone>, ApiError> {
    plays::undo(&pool, session.user)
        .await
        .map(Json)
        .map_err(failed)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ListLinkState")]
struct ListLinkState {
    /// Null when the list is not linked.
    link: Option<links::Status>,
}

async fn link_state(
    pool: &PgPool,
    account: Uuid,
    list: Uuid,
) -> Result<Json<ListLinkState>, ApiError> {
    Ok(Json(ListLinkState {
        link: links::status(pool, account, list).await.map_err(failed)?,
    }))
}

async fn read_link(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<Json<ListLinkState>, ApiError> {
    link_state(&pool, session.user, path.id).await
}

/// The service of a link, to leave ListenBrainz to its own sync.
async fn service_of(pool: &PgPool, account: Uuid, list: Uuid) -> Result<String, ApiError> {
    Ok(links::status(pool, account, list)
        .await
        .map_err(failed)?
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "not_linked"))?
        .service)
}

async fn run_link(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<Json<ListLinkState>, ApiError> {
    let service = service_of(&pool, session.user, path.id).await?;
    if service == connect::FILE {
        return Err(ApiError::new(StatusCode::CONFLICT, "unsupported"));
    }
    if service == connect::PLEX {
        links::run(&pool, session.user, path.id, links::Consent::Ask)
            .await
            .map_err(failed)?;
    } else {
        // It writes to ListenBrainz, so it goes on without the request.
        let (own, user, list) = (pool.clone(), session.user, path.id);
        write::detached(async move { playlists::run(&own, user, list).await.map(drop) })
            .await
            .map_err(failed)?;
    }
    link_state(&pool, session.user, path.id).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ListLinkDecision")]
struct Decision {
    /// The token of the waiting state that was shown.
    token: Uuid,
    accept: bool,
}

async fn decide_link(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Json(input): Json<Decision>,
) -> Result<Json<ListLinkState>, ApiError> {
    links::decide(&pool, session.user, path.id, input.token, input.accept)
        .await
        .map_err(failed)?;
    link_state(&pool, session.user, path.id).await
}

async fn unlink(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<StatusCode, ApiError> {
    links::unlink(&pool, session.user, path.id)
        .await
        .map_err(failed)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn preview_write(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<Json<write::Preview>, ApiError> {
    write::preview(&pool, session.user, path.id)
        .await
        .map(Json)
        .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ListWriteConfirm")]
struct Confirm {
    /// The token of the preview that was shown.
    token: String,
}

async fn confirm_write(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Json(input): Json<Confirm>,
) -> Result<Json<ListLinkState>, ApiError> {
    write::confirm(&pool, session.user, path.id, &input.token)
        .await
        .map_err(failed)?;
    link_state(&pool, session.user, path.id).await
}

async fn stop_write(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<Json<ListLinkState>, ApiError> {
    write::stop(&pool, session.user, path.id)
        .await
        .map_err(failed)?;
    link_state(&pool, session.user, path.id).await
}

async fn preview_original(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<Json<write::Preview>, ApiError> {
    write::preview_back(&pool, session.user, path.id)
        .await
        .map(Json)
        .map_err(failed)
}

async fn put_original_back(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Json(input): Json<Confirm>,
) -> Result<Json<ListLinkState>, ApiError> {
    write::put_back(&pool, session.user, path.id, &input.token)
        .await
        .map_err(failed)?;
    link_state(&pool, session.user, path.id).await
}

async fn link_rows(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Query(query): Query<PageQuery>,
) -> Result<Json<links::Rows>, ApiError> {
    links::read_rows(
        &pool,
        session.user,
        path.id,
        query.filter,
        query.offset,
        query.limit(),
    )
    .await
    .map(Json)
    .map_err(failed)
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ListLinkRowPath")]
struct LinkRowPath {
    id: Uuid,
    position: usize,
}

async fn choose_in_link(
    SignedIn(session): SignedIn,
    State(pool): State<PgPool>,
    Path(path): Path<LinkRowPath>,
    Json(choice): Json<Choice>,
) -> Result<Json<links::Row>, ApiError> {
    let service = service_of(&pool, session.user, path.id).await?;
    if service != connect::PLEX && service != connect::FILE {
        return Err(ApiError::new(StatusCode::CONFLICT, "unsupported"));
    }
    links::choose_stored(&pool, session.user, path.id, path.position, choice)
        .await
        .map(Json)
        .map_err(failed)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceServers")]
struct Servers {
    servers: Vec<connect::ServerInfo>,
}

async fn admin_servers(_: Admin, State(pool): State<PgPool>) -> Result<Json<Servers>, ApiError> {
    Ok(Json(Servers {
        servers: connect::servers(&pool).await.map_err(database)?,
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ServiceName")]
enum ServiceName {
    Plex,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AddServiceServer")]
struct AddServer {
    #[expect(dead_code, reason = "Plex is the only service with its own servers")]
    service: ServiceName,
    /// Such as `http://192.168.1.2:32400`.
    url: String,
    name: String,
}

async fn admin_add_server(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Json(input): Json<AddServer>,
) -> Result<(StatusCode, Json<connect::ServerInfo>), ApiError> {
    let new = connect::check_server(&input.url, &input.name)
        .await
        .map_err(failed)?;
    let mut tx = pool.begin().await?;
    let id = connect::add_server(&mut tx, &new).await.map_err(failed)?;
    let subject = format!("{id} {}", new.url);
    admin::audit(&mut tx, &actor, "service_server.added", subject).await?;
    tx.commit().await?;
    let server = connect::server(&pool, id).await.map_err(failed)?;
    Ok((StatusCode::CREATED, Json(server)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ChangeServiceServer")]
struct ChangeServer {
    url: Option<String>,
    name: Option<String>,
}

async fn admin_change_server(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Json(input): Json<ChangeServer>,
) -> Result<Json<connect::ServerInfo>, ApiError> {
    let change = connect::check_change(&pool, path.id, input.url.as_deref(), input.name.as_deref())
        .await
        .map_err(failed)?;
    let mut tx = pool.begin().await?;
    let (old, new) = connect::change_server(&mut tx, path.id, &change)
        .await
        .map_err(failed)?;
    let subject = format!("{} {old} -> {new}", path.id);
    admin::audit(&mut tx, &actor, "service_server.changed", subject).await?;
    tx.commit().await?;
    connect::server(&pool, path.id)
        .await
        .map(Json)
        .map_err(failed)
}

async fn admin_remove_server(
    AccountAdmin(actor): AccountAdmin,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<StatusCode, ApiError> {
    let mut tx = pool.begin().await?;
    let old = connect::remove_server(&mut tx, path.id)
        .await
        .map_err(failed)?;
    let subject = format!("{} {old}", path.id);
    admin::audit(&mut tx, &actor, "service_server.removed", subject).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceFolderExample")]
struct Example {
    remote: String,
    local: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceFolder")]
struct Folder {
    remote_root: String,
    library_path_id: Uuid,
    library: String,
    path: String,
    /// How many entries agreed. 0 for a folder entered by hand.
    agreed: i32,
    by_hand: bool,
    example: Option<Example>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ServiceFolders")]
struct Folders {
    roots: Vec<Folder>,
}

type FolderRow = (
    String,
    Uuid,
    String,
    String,
    i32,
    bool,
    Option<String>,
    Option<String>,
);

async fn folders(pool: &PgPool, server: Uuid) -> Result<Json<Folders>, ApiError> {
    connect::server(pool, server).await.map_err(failed)?;
    let rows: Vec<FolderRow> = sqlx::query_as(
        "SELECT r.remote_root,r.library_path_id,l.name,p.path,r.agreed,r.by_hand,
            r.example_remote,r.example_local
         FROM service_roots r JOIN library_paths p ON p.id=r.library_path_id
         JOIN libraries l ON l.id=p.library_id AND l.removed_at IS NULL
         WHERE r.server_id=$1 ORDER BY r.remote_root,l.name,p.path",
    )
    .bind(server)
    .fetch_all(pool)
    .await
    .map_err(database)?;
    Ok(Json(Folders {
        roots: rows
            .into_iter()
            .map(|row| Folder {
                remote_root: row.0,
                library_path_id: row.1,
                library: row.2,
                path: row.3,
                agreed: row.4,
                by_hand: row.5,
                example: row
                    .6
                    .zip(row.7)
                    .map(|(remote, local)| Example { remote, local }),
            })
            .collect(),
    }))
}

async fn admin_folders(
    _: Admin,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
) -> Result<Json<Folders>, ApiError> {
    folders(&pool, path.id).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "HandServiceFolder")]
struct HandFolder {
    remote_root: String,
    library_path_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "HandServiceFolders")]
struct HandFolders {
    roots: Vec<HandFolder>,
}

async fn admin_set_folders(
    actor: Admin,
    State(pool): State<PgPool>,
    Path(path): Path<IdPath>,
    Json(input): Json<HandFolders>,
) -> Result<Json<Folders>, ApiError> {
    let invalid = || ApiError::new(StatusCode::BAD_REQUEST, "invalid_input");
    if input.roots.len() > 100
        || input.roots.iter().any(|root| {
            root.remote_root.is_empty()
                || root.remote_root.len() > 2500
                || root.remote_root.chars().any(char::is_control)
        })
    {
        return Err(invalid());
    }
    connect::server(&pool, path.id).await.map_err(failed)?;
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM service_roots WHERE server_id=$1 AND by_hand")
        .bind(path.id)
        .execute(&mut *tx)
        .await?;
    for root in &input.roots {
        let trimmed = root.remote_root.trim_end_matches(['/', '\\']);
        let remote = if trimmed.is_empty() { "/" } else { trimmed };
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT FROM library_paths WHERE id=$1)")
                .bind(root.library_path_id)
                .fetch_one(&mut *tx)
                .await?;
        if !known {
            return Err(invalid());
        }
        sqlx::query(
            "INSERT INTO service_roots(server_id,remote_root,library_path_id,by_hand)
             VALUES($1,$2,$3,true)
             ON CONFLICT(server_id,remote_root,library_path_id) DO UPDATE SET by_hand=true,agreed=0",
        )
        .bind(path.id)
        .bind(remote)
        .bind(root.library_path_id)
        .execute(&mut *tx)
        .await?;
    }
    admin::audit(
        &mut tx,
        &actor,
        "service_server.folders",
        &path.id.to_string(),
    )
    .await?;
    tx.commit().await?;
    folders(&pool, path.id).await
}

/// The runs of an uploaded file. They work like those of Plex.
fn file_routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/services/file/runs",
            post_with(preview_file, |op| {
                errors::<409>(
                    errors::<400>(
                        signed_in(op),
                        &[
                            "unreadable_file",
                            "file_too_large",
                            "no_playlists",
                            "too_many_lists",
                        ],
                    ),
                    &["busy"],
                )
                .id("previewImportFile")
                .summary("Preview the playlists in a file from Spotify, Google Takeout, CSV or M3U")
                .response::<202, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/file/runs/{run}",
            get_with(read_run, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("readFileRun")
                    .summary("Read the progress of a run of a file")
                    .response::<200, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/file/runs/{run}/stop",
            post_with(stop_run, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("stopFileRun")
                    .summary("Stop a run of a file. Finished lists stay")
                    .response::<200, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/file/runs/{run}/import",
            post_with(import_file, |op| {
                errors::<404>(errors::<409>(signed_in(op), &["busy"]), &["not_found"])
                    .id("importFileLists")
                    .summary("Make playlists from a preview, with the choices made in it")
                    .response::<202, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/file/runs/{run}/lists/{remote}/items",
            get_with(run_rows, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("listFilePreviewItems")
                    .summary("Read a page of a previewed playlist of a file")
                    .response::<200, Json<links::Rows>>()
            }),
        )
        .api_route(
            "/v1/services/file/runs/{run}/lists/{remote}/items/{position}",
            put_with(choose_in_run, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("chooseFilePreviewItem")
                    .summary("Choose a title for a previewed entry, leave it out or undo that")
                    .response::<200, Json<links::Row>>()
            }),
        )
        .layer(DefaultBodyLimit::max(MAX_FILE))
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .merge(file_routes())
        .api_route(
            "/v1/services",
            get_with(cards, |op| {
                signed_in(op)
                    .id("listServices")
                    .summary("Read the outside services, the own connection and the newest run")
                    .response::<200, Json<Cards>>()
            }),
        )
        .api_route(
            "/v1/services/plex",
            delete_with(disconnect, |op| {
                signed_in(op)
                    .id("disconnectPlex")
                    .summary("Forget the Plex token. Lists stay, their links go")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/services/plex/sign-in",
            post_with(start_sign_in, |op| {
                errors::<429>(signed_in(op), &["too_soon"])
                    .id("startPlexSignIn")
                    .summary("Get a code and the Plex page where the person allows Heya")
                    .response::<200, Json<connect::SignIn>>()
            }),
        )
        .api_route(
            "/v1/services/plex/sign-in/{id}",
            get_with(read_sign_in, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("readPlexSignIn")
                    .summary("Read whether the person has allowed Heya")
                    .response::<200, Json<connect::SignIn>>()
            }),
        )
        .api_route(
            "/v1/services/plex/sign-in/{id}/server",
            post_with(choose_server, |op| {
                errors::<404>(errors::<409>(signed_in(op), &["ask_admin"]), &["not_found"])
                    .id("choosePlexServer")
                    .summary("Connect to one of the servers of the sign-in")
                    .response::<200, Json<connect::SignIn>>()
            }),
        )
        .api_route(
            "/v1/services/plex/lists",
            get_with(remote_lists, |op| {
                errors::<409>(
                    signed_in(op),
                    &[
                        "not_connected",
                        "token_refused",
                        "no_access",
                        "not_this_server",
                        "needs_https",
                    ],
                )
                .id("listPlexLists")
                .summary("List the audio and video playlists of the account on the server")
                .response::<200, Json<RemoteLists>>()
            }),
        )
        .api_route(
            "/v1/services/plex/runs",
            post_with(start_run, |op| {
                errors::<409>(signed_in(op), &["not_connected", "busy"])
                    .id("startPlexRun")
                    .summary("Preview or import several playlists")
                    .response::<202, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/runs/{run}",
            get_with(read_run, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("readPlexRun")
                    .summary("Read the progress of a run")
                    .response::<200, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/runs/{run}/stop",
            post_with(stop_run, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("stopPlexRun")
                    .summary("Stop a run. Finished lists stay")
                    .response::<200, Json<runs::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/runs/{run}/lists/{remote}/items",
            get_with(run_rows, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("listPlexPreviewItems")
                    .summary("Read a page of a previewed playlist")
                    .response::<200, Json<links::Rows>>()
            }),
        )
        .api_route(
            "/v1/services/plex/runs/{run}/lists/{remote}/items/{position}",
            put_with(choose_in_run, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("choosePlexPreviewItem")
                    .summary("Choose a title for a previewed entry, leave it out or undo that")
                    .response::<200, Json<links::Row>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays",
            delete_with(undo_plays, |op| {
                signed_in(op)
                    .id("undoPlexPlays")
                    .summary("Take back what imports of plays brought and what is still so")
                    .response::<200, Json<plays::Undone>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays/preview",
            post_with(start_plays, |op| {
                errors::<409>(signed_in(op), &["not_connected", "busy"])
                    .id("startPlexPlays")
                    .summary("Read what Plex says was watched and listened to, and preview it")
                    .response::<202, Json<plays::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays/preview/{id}",
            get_with(read_plays, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("readPlexPlays")
                    .summary("Read the progress and the numbers of a preview of plays")
                    .response::<200, Json<plays::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays/preview/{id}/stop",
            post_with(stop_plays, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("stopPlexPlays")
                    .summary("Stop reading")
                    .response::<200, Json<plays::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays/preview/{id}/items",
            get_with(play_rows, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("listPlexPlayItems")
                    .summary("Read a page of the unsure or missing titles of a preview")
                    .response::<200, Json<links::Rows>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays/preview/{id}/items/{position}",
            put_with(choose_play, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("choosePlexPlayItem")
                    .summary("Choose a title for an unsure entry or leave it out")
                    .response::<200, Json<plays::View>>()
            }),
        )
        .api_route(
            "/v1/services/plex/plays/preview/{id}/import",
            post_with(import_plays, |op| {
                errors::<409>(signed_in(op), &["preview_gone", "not_connected"])
                    .id("importPlexPlays")
                    .summary("Import the ticked kinds of a preview")
                    .response::<202, Json<plays::View>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link",
            get_with(read_link, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("readListLink")
                    .summary("Read the link of a list to another service")
                    .response::<200, Json<ListLinkState>>()
            })
            .delete_with(unlink, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("unlinkList")
                    .summary("Stop following. Both lists stay")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/run",
            post_with(run_link, |op| {
                errors::<409>(
                    signed_in(op),
                    &["not_linked", "not_connected", "busy", "unsupported"],
                )
                .id("runListLink")
                .summary("Read a linked list again now")
                .response::<200, Json<ListLinkState>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/decision",
            post_with(decide_link, |op| {
                errors::<409>(signed_in(op), &["not_linked", "changed"])
                    .id("decideListLink")
                    .summary("Accept or refuse the removals that wait")
                    .response::<200, Json<ListLinkState>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/write",
            put_with(confirm_write, |op| {
                errors::<409>(signed_in(op), WRITE_ERRORS)
                    .id("confirmListWrite")
                    .summary("Turn writing on for this list and write the preview that was shown")
                    .response::<200, Json<ListLinkState>>()
            })
            .delete_with(stop_write, |op| {
                errors::<409>(signed_in(op), WRITE_ERRORS)
                    .id("stopListWrite")
                    .summary("Stop writing to the other side")
                    .response::<200, Json<ListLinkState>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/write/preview",
            post_with(preview_write, |op| {
                errors::<409>(signed_in(op), WRITE_ERRORS)
                    .id("previewListWrite")
                    .summary("Show what writing would add, remove and move")
                    .response::<200, Json<write::Preview>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/original",
            put_with(put_original_back, |op| {
                errors::<409>(signed_in(op), WRITE_ERRORS)
                    .id("restoreListOriginal")
                    .summary("Put the playlist there back as it was before the first write")
                    .response::<200, Json<ListLinkState>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/original/preview",
            post_with(preview_original, |op| {
                errors::<409>(signed_in(op), WRITE_ERRORS)
                    .id("previewListOriginal")
                    .summary("Show what putting back would change")
                    .response::<200, Json<write::Preview>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/items",
            get_with(link_rows, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("listLinkItems")
                    .summary("Read a page of the entries of a linked list")
                    .response::<200, Json<links::Rows>>()
            }),
        )
        .api_route(
            "/v1/lists/{id}/link/items/{position}",
            put_with(choose_in_link, |op| {
                errors::<404>(signed_in(op), &["not_found"])
                    .id("chooseListLinkItem")
                    .summary("Choose a title for an entry, leave it out or undo that")
                    .response::<200, Json<links::Row>>()
            }),
        )
        .api_route(
            "/v1/admin/service-servers",
            get_with(admin_servers, |op| {
                admin::admin(op, "adminListServiceServers")
                    .summary("List the servers that accounts may connect to")
                    .response::<200, Json<Servers>>()
            })
            .post_with(admin_add_server, |op| {
                errors::<409>(
                    errors::<400>(
                        admin::admin(op, "adminAddServiceServer"),
                        &["invalid_input", "not_plex"],
                    ),
                    &["already_added", "needs_https"],
                )
                .summary("Add a server after it has answered as Plex")
                .response::<201, Json<connect::ServerInfo>>()
            }),
        )
        .api_route(
            "/v1/admin/service-servers/{id}",
            patch_with(admin_change_server, |op| {
                errors::<409>(
                    admin::admin(op, "adminChangeServiceServer"),
                    &["not_this_server", "needs_https"],
                )
                .summary("Change the name or the address of a server")
                .response::<200, Json<connect::ServerInfo>>()
            })
            .delete_with(admin_remove_server, |op| {
                admin::admin(op, "adminRemoveServiceServer")
                    .summary("Remove a server with its connections. Lists stay")
                    .response::<204, ()>()
            }),
        )
        .api_route(
            "/v1/admin/service-servers/{id}/roots",
            get_with(admin_folders, |op| {
                admin::admin(op, "adminListServiceFolders")
                    .summary("Read how a server names the folders of the libraries")
                    .response::<200, Json<Folders>>()
            })
            .put_with(admin_set_folders, |op| {
                errors::<400>(
                    admin::admin(op, "adminSetServiceFolders"),
                    &["invalid_input"],
                )
                .summary("Replace the folders that were entered by hand")
                .response::<200, Json<Folders>>()
            }),
        )
}
