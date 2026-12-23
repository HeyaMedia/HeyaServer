//! Browse music by contributor and by work. Neither needs a local artist.
//!
//! A person or work with a MusicBrainz ID is identified by it. Without one, a
//! person is their lowercase name and a work is its lowercase title with its
//! composers. Such a name counts under an ID when the visible credits give it
//! exactly one. A key with that name then finds the ID.
use super::{ApiError, Session, music_detail::MusicRole, protected};
use crate::{http::admin::errors, kept::Kept};
use aide::axum::{ApiRouter, routing::get_with};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::LazyLock;
use uuid::Uuid;

const PAGE: i64 = 60;
const MAX_PAGE: i64 = 200;
const MAX_QUERY: usize = 256;
/// PostgreSQL cannot index a longer name.
const MAX_NAME: usize = 2700;
const MAX_WORK_KEY: usize = 8192;

const ROLES: [MusicRole; 13] = [
    MusicRole::Composer,
    MusicRole::Lyricist,
    MusicRole::Conductor,
    MusicRole::Orchestra,
    MusicRole::Ensemble,
    MusicRole::Performer,
    MusicRole::Producer,
    MusicRole::Engineer,
    MusicRole::Mixer,
    MusicRole::Remixer,
    MusicRole::Arranger,
    MusicRole::Featured,
    MusicRole::Other,
];

/// Lets a lookup by name or ID use the indexes, which all start with the role.
macro_rules! any_role {
    () => {
        "role=ANY('{composer,lyricist,conductor,orchestra,ensemble,performer,producer,engineer,mixer,remixer,arranger,featured,other}'::text[])"
    };
}

/// The credits on available tracks and albums in the libraries of account `$1`.
/// PostgreSQL pushes the conditions of each use into the indexes.
macro_rules! credit {
    () => {
        "credit AS NOT MATERIALIZED (
            SELECT c.entity_id,c.role,c.name,lower(btrim(c.name)) AS folded,
                c.musicbrainz_key AS mbid,c.artist_id,
                CASE WHEN e.kind='track' THEN e.id END AS track_id,
                CASE WHEN e.kind='track' THEN al.id ELSE e.id END AS album_id
            FROM music_contributors c
            JOIN entities e ON e.id=c.entity_id AND e.available
            JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            LEFT JOIN entities al ON e.kind='track' AND al.id=e.parent_id AND al.available
            WHERE e.kind='album' OR (e.kind='track' AND al.id IS NOT NULL))"
    };
}

/// The credits of one person, by ID `$2` or by name `$3`.
macro_rules! person {
    () => {
        concat!(
            "WITH ",
            credit!(),
            ",
            wanted AS (
                SELECT folded,count(DISTINCT mbid) AS mbids FROM credit
                WHERE ",
            any_role!(),
            " AND folded IN (
                    SELECT $3::text UNION
                    SELECT folded FROM credit WHERE ",
            any_role!(),
            " AND mbid=$2)
                GROUP BY folded),
            mine AS MATERIALIZED (
                SELECT * FROM credit WHERE ",
            any_role!(),
            " AND mbid=$2
                UNION ALL
                SELECT credit.* FROM credit JOIN wanted USING(folded)
                WHERE ",
            any_role!(),
            " AND credit.mbid IS NULL AND (wanted.mbids=1)=($2::uuid IS NOT NULL))"
        )
    };
}

/// An artist the account can see. A different MusicBrainz ID rejects the link.
macro_rules! visible_artist {
    ($link:literal, $mbid:literal) => {
        concat!(
            "JOIN entities a ON a.id=",
            $link,
            " AND a.available AND a.kind='artist'
             JOIN library_access ag ON ag.library_id=a.library_id AND ag.account_id=$1
             JOIN libraries al ON al.id=a.library_id AND al.removed_at IS NULL
             AND NOT EXISTS (SELECT FROM entities_details d WHERE d.entity_id=a.id
                 AND d.key='musicbrainz' AND lower(d.value)<>",
            $mbid,
            "::text)"
        )
    };
}

/// Visible work credits matching `$filter`, each with its identity and the
/// keys of the track's composers. A track without composers takes its album's.
macro_rules! works {
    ($filter:literal) => {
        concat!(
            "WITH ",
            credit!(),
            ",
            work AS MATERIALIZED (
                SELECT w.entity_id AS track_id,al.id AS album_id,w.musicbrainz_key AS mbid,
                    nullif(btrim(w.title),'') AS title,lower(nullif(btrim(w.title),'')) AS folded,
                    nullif(btrim(w.movement),'') AS movement,w.movement_number AS number,
                    CASE w.source WHEN 'user' THEN 0 WHEN 'local' THEN 1 ELSE 2 END AS priority,
                    w.ordinal
                FROM music_works w
                JOIN entities t ON t.id=w.entity_id AND t.available
                JOIN library_access g ON g.library_id=t.library_id AND g.account_id=$1
                JOIN libraries l ON l.id=t.library_id AND l.removed_at IS NULL
                JOIN entities al ON al.id=t.parent_id AND al.available
                WHERE ",
            $filter,
            "),
            own AS MATERIALIZED (
                SELECT entity_id AS track_id,folded,name,mbid FROM credit
                WHERE role='composer' AND entity_id IN (SELECT track_id FROM work)),
            borrowed AS (
                SELECT w.track_id,c.folded,c.name,c.mbid
                FROM (SELECT DISTINCT track_id,album_id FROM work) w
                JOIN credit c ON c.entity_id=w.album_id AND c.role='composer'
                WHERE NOT EXISTS (SELECT FROM own WHERE own.track_id=w.track_id)),
            composer AS MATERIALIZED (SELECT * FROM own UNION ALL SELECT * FROM borrowed),
            alias AS (
                SELECT folded,min(mbid::text)::uuid AS mbid FROM credit
                WHERE ",
            any_role!(),
            " AND mbid IS NOT NULL
                    AND folded IN (SELECT folded FROM composer WHERE mbid IS NULL)
                GROUP BY folded HAVING count(DISTINCT mbid)=1),
            composed AS MATERIALIZED (
                SELECT c.track_id,c.name,
                    coalesce('mbid:'||coalesce(c.mbid,a.mbid)::text,'name:'||c.folded) AS key
                FROM composer c LEFT JOIN alias a ON c.mbid IS NULL AND a.folded=c.folded),
            sets AS (
                SELECT track_id,array_agg(DISTINCT key ORDER BY key) AS keys
                FROM composed GROUP BY track_id),
            credited AS MATERIALIZED (
                SELECT work.*,coalesce(sets.keys,'{}') AS keys
                FROM work LEFT JOIN sets USING(track_id)),
            same AS (
                SELECT folded,keys,min(mbid::text)::uuid AS mbid FROM credited
                WHERE mbid IS NOT NULL AND folded IS NOT NULL
                GROUP BY folded,keys HAVING count(DISTINCT mbid)=1),
            identified AS MATERIALIZED (
                SELECT r.track_id,r.album_id,r.title,r.folded,r.movement,r.number,r.priority,r.ordinal,
                    r.keys,coalesce(r.mbid,s.mbid) AS mbid,
                    coalesce('mbid:'||coalesce(r.mbid,s.mbid)::text,
                        'name:'||(jsonb_build_array(r.folded)||to_jsonb(r.keys))::text) AS key
                FROM credited r
                LEFT JOIN same s ON r.mbid IS NULL AND s.folded=r.folded AND s.keys=r.keys
                WHERE r.mbid IS NOT NULL OR r.folded IS NOT NULL),
            names AS (
                SELECT key,mode() WITHIN GROUP (ORDER BY name) AS name FROM composed GROUP BY key)"
        )
    };
}

pub(super) fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/music/people",
            get_with(people, |op| {
                errors::<400>(protected(op), &["invalid_input"])
                    .id("musicPeople")
                    .tag("Library")
                    .summary("List the music contributors with a role")
                    .response::<200, Json<MusicPeople>>()
            }),
        )
        .api_route(
            "/v1/music/credits",
            get_with(credits, |op| {
                protected(op)
                    .id("musicCreditTotals")
                    .tag("Library")
                    .summary("Count music contributors by role and titled works")
                    .response::<200, Json<MusicCredits>>()
            }),
        )
        .api_route(
            "/v1/music/person",
            get_with(person, |op| {
                errors::<400>(protected(op), &["invalid_input"])
                    .id("musicPerson")
                    .tag("Library")
                    .summary("Read a contributor's roles, albums and tracks")
                    .response::<200, Json<MusicPerson>>()
            }),
        )
        .api_route(
            "/v1/music/works",
            get_with(works, |op| {
                errors::<400>(protected(op), &["invalid_input"])
                    .id("musicWorks")
                    .tag("Library")
                    .summary("List musical works with a title")
                    .response::<200, Json<MusicWorks>>()
            }),
        )
        .api_route(
            "/v1/music/work",
            get_with(work, |op| {
                errors::<400>(protected(op), &["invalid_input"])
                    .id("musicWork")
                    .tag("Library")
                    .summary("Read the recordings of a musical work")
                    .response::<200, Json<MusicWorkDetail>>()
            }),
        )
}

#[derive(Clone, Copy, Default, Deserialize, Eq, Hash, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
enum MusicPeopleSort {
    #[default]
    Name,
    Tracks,
}

#[derive(Deserialize, JsonSchema)]
struct PeopleQuery {
    #[schemars(with = "MusicRole")]
    role: String,
    /// Part of the name, ignoring case.
    q: Option<String>,
    sort: Option<MusicPeopleSort>,
    /// Defaults to 60, at most 200.
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct MusicPeople {
    people: Vec<MusicPersonSummary>,
    total: i64,
    next: Option<i64>,
}

#[derive(Clone, Serialize, JsonSchema)]
struct MusicCredits {
    /// Every role with contributors.
    roles: Vec<MusicRolePeople>,
    /// The visible works that have a title.
    works: i64,
}

#[derive(Clone, Serialize, JsonSchema)]
struct MusicRolePeople {
    role: MusicRole,
    people: i64,
}

#[derive(Serialize, JsonSchema)]
struct MusicPersonSummary {
    key: String,
    name: String,
    #[schemars(with = "MusicRole")]
    role: MusicRole,
    artist_id: Option<Uuid>,
    mbid: Option<Uuid>,
    tracks: i64,
    albums: i64,
}

#[derive(Deserialize, JsonSchema)]
struct PersonQuery {
    key: String,
    /// Limits the albums and tracks, not the list of roles.
    #[schemars(with = "Option<MusicRole>")]
    role: Option<String>,
    /// Tracks per page. Defaults to 60, at most 200.
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct MusicPerson {
    key: String,
    name: String,
    artist_id: Option<Uuid>,
    mbid: Option<Uuid>,
    roles: Vec<MusicRoleCount>,
    /// Newest release first, at most 500.
    album_ids: Vec<Uuid>,
    /// One page in album, disc and track order.
    track_ids: Vec<Uuid>,
    next: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct MusicRoleCount {
    role: MusicRole,
    tracks: i64,
    albums: i64,
}

#[derive(Deserialize, JsonSchema)]
struct WorksQuery {
    /// Part of the title, ignoring case.
    q: Option<String>,
    /// A person key.
    composer: Option<String>,
    /// Defaults to 60, at most 200.
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct MusicWorks {
    works: Vec<MusicWorkSummary>,
    total: i64,
    next: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct MusicWorkSummary {
    key: String,
    title: String,
    mbid: Option<Uuid>,
    composers: Vec<String>,
    /// Albums that hold the work.
    recordings: i64,
    /// Different movements, by number or else by name.
    movements: i64,
}

#[derive(Deserialize, JsonSchema)]
struct WorkQuery {
    key: String,
}

#[derive(Serialize, JsonSchema)]
struct MusicWorkDetail {
    key: String,
    title: String,
    mbid: Option<Uuid>,
    composers: Vec<MusicComposer>,
    /// One entry for each album, newest release first.
    recordings: Vec<MusicRecording>,
}

#[derive(Serialize, JsonSchema)]
struct MusicComposer {
    key: String,
    name: String,
}

#[derive(Serialize, JsonSchema)]
struct MusicRecording {
    album_id: Uuid,
    /// In movement order, then disc and track order.
    tracks: Vec<MusicRecordingTrack>,
}

#[derive(Serialize, JsonSchema)]
struct MusicRecordingTrack {
    id: Uuid,
    movement: Option<String>,
    number: Option<i32>,
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

fn missing() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found")
}

fn role(name: &str) -> Result<MusicRole, ApiError> {
    ROLES
        .into_iter()
        .find(|role| serde_json::to_value(role).is_ok_and(|value| value == name))
        .ok_or_else(invalid)
}

fn stored_role(name: &str) -> Result<MusicRole, ApiError> {
    role(name).map_err(|_| ApiError::unavailable("unknown music role"))
}

/// Roles are listed in the order of the enum.
fn position(role: MusicRole) -> Option<usize> {
    ROLES.iter().position(|other| *other == role)
}

/// The page size and start.
fn page(limit: Option<i64>, offset: Option<i64>) -> (i64, i64) {
    (
        limit.unwrap_or(PAGE).clamp(1, MAX_PAGE),
        offset.unwrap_or_default().max(0),
    )
}

fn next(limit: i64, offset: i64, total: i64) -> Option<i64> {
    offset.checked_add(limit).filter(|end| *end < total)
}

/// An `ILIKE` pattern with `!` as the escape, or nothing for an empty search.
fn pattern(q: Option<&str>) -> Result<String, ApiError> {
    let q = q.unwrap_or_default().trim();
    if q.len() > MAX_QUERY || q.contains('\0') {
        return Err(invalid());
    }
    if q.is_empty() {
        return Ok(String::new());
    }
    Ok(format!(
        "%{}%",
        q.replace('!', "!!").replace('%', "!%").replace('_', "!_")
    ))
}

enum Key {
    Mbid(Uuid),
    Name(String),
}

fn mbid(value: &str) -> Result<Uuid, ApiError> {
    Uuid::try_parse(value)
        .ok()
        .filter(|_| value.len() == 36)
        .ok_or_else(invalid)
}

fn person_key(key: &str) -> Result<Key, ApiError> {
    if let Some(id) = key.strip_prefix("mbid:") {
        return mbid(id).map(Key::Mbid);
    }
    let name = key.strip_prefix("name:").ok_or_else(invalid)?;
    if name.is_empty()
        || name.len() > MAX_NAME
        || name.starts_with(' ')
        || name.ends_with(' ')
        || name.contains('\0')
    {
        return Err(invalid());
    }
    Ok(Key::Name(name.to_owned()))
}

enum WorkKey {
    Mbid(Uuid),
    Name { title: String, composers: Vec<Key> },
}

/// A work name key holds its title and then its composers' keys.
fn work_key(key: &str) -> Result<WorkKey, ApiError> {
    if key.len() > MAX_WORK_KEY {
        return Err(invalid());
    }
    if let Some(id) = key.strip_prefix("mbid:") {
        return mbid(id).map(WorkKey::Mbid);
    }
    let parts: Vec<String> = key
        .strip_prefix("name:")
        .and_then(|list| serde_json::from_str(list).ok())
        .ok_or_else(invalid)?;
    if parts.iter().any(|part| part.contains('\0')) {
        return Err(invalid());
    }
    let mut parts = parts.into_iter();
    let title = parts
        .next()
        .filter(|title| !title.is_empty())
        .ok_or_else(invalid)?;
    let composers = parts
        .map(|composer| person_key(&composer))
        .collect::<Result<_, _>>()?;
    Ok(WorkKey::Name { title, composers })
}

impl Key {
    fn parts(&self) -> (Option<Uuid>, Option<&str>) {
        match self {
            Self::Mbid(id) => (Some(*id), None),
            Self::Name(name) => (None, Some(name)),
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Mbid(id) => format!("mbid:{id}"),
            Self::Name(name) => format!("name:{name}"),
        }
    }
}

/// Folds each name key as PostgreSQL does, and gives the ID of a name that has
/// exactly one.
async fn canonical(pool: &PgPool, account: Uuid, keys: Vec<Key>) -> Result<Vec<Key>, ApiError> {
    let names: Vec<&str> = keys.iter().filter_map(|key| key.parts().1).collect();
    if names.is_empty() {
        return Ok(keys);
    }
    let found: Vec<(String, Vec<Uuid>)> = sqlx::query_as(concat!(
        "WITH ",
        credit!(),
        " SELECT lower(btrim(n.name)),
            ARRAY(SELECT DISTINCT mbid FROM credit WHERE ",
        any_role!(),
        " AND folded=lower(btrim(n.name)) AND mbid IS NOT NULL LIMIT 2)
        FROM unnest($2::text[]) WITH ORDINALITY AS n(name,position) ORDER BY n.position"
    ))
    .bind(account)
    .bind(names)
    .fetch_all(pool)
    .await?;
    let mut found = found.into_iter().map(|(name, ids)| match ids[..] {
        [id] => Key::Mbid(id),
        _ => Key::Name(name),
    });
    Ok(keys
        .into_iter()
        .filter_map(|key| match key {
            Key::Name(_) => found.next(),
            id => Some(id),
        })
        .collect())
}

async fn canonical_person(pool: &PgPool, account: Uuid, key: Key) -> Result<Key, ApiError> {
    canonical(pool, account, vec![key])
        .await?
        .pop()
        .ok_or_else(missing)
}

#[derive(Clone, sqlx::FromRow)]
struct PersonRow {
    total: i64,
    key: Option<String>,
    name: Option<String>,
    mbid: Option<Uuid>,
    artist_id: Option<Uuid>,
    tracks: Option<i64>,
    albums: Option<i64>,
}

/// The account, its libraries, the role, the order, and the page.
type PeoplePage = (Uuid, Vec<Uuid>, String, bool, i64, i64);

async fn granted(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("SELECT library_id FROM library_access WHERE account_id=$1 ORDER BY 1")
        .bind(user)
        .fetch_all(pool)
        .await
}

async fn people(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<PeopleQuery>,
) -> Result<Json<MusicPeople>, ApiError> {
    let wanted = role(&query.role)?;
    let pattern = pattern(query.q.as_deref())?;
    let (limit, offset) = page(query.limit, query.offset);
    let by_tracks = query.sort.unwrap_or_default() == MusicPeopleSort::Tracks;
    // The single row of `count` keeps the total for a page past the end.
    let read = sqlx::query_as(concat!(
        "WITH ",
        credit!(),
        ",
        mine AS MATERIALIZED (SELECT * FROM credit WHERE role=$2),
        alias AS (
            SELECT folded,min(mbid::text)::uuid AS mbid FROM credit
            WHERE ",
        any_role!(),
        " AND mbid IS NOT NULL AND folded IN (SELECT folded FROM mine WHERE mbid IS NULL)
            GROUP BY folded HAVING count(DISTINCT mbid)=1),
        person AS MATERIALIZED (
            SELECT coalesce('mbid:'||coalesce(m.mbid,a.mbid)::text,'name:'||m.folded) AS key,
                coalesce(m.mbid,a.mbid) AS mbid,m.name,m.artist_id,m.track_id,m.album_id
            FROM mine m LEFT JOIN alias a ON m.mbid IS NULL AND a.folded=m.folded),
        found AS MATERIALIZED (
            SELECT key,mbid,mode() WITHIN GROUP (ORDER BY name) AS name,
                count(DISTINCT track_id) AS tracks,count(DISTINCT album_id) AS albums
            FROM person GROUP BY key,mbid
            HAVING $3='' OR bool_or(name ILIKE $3 ESCAPE '!')),
        page AS (
            SELECT * FROM found
            ORDER BY CASE WHEN $4 THEN tracks END DESC,lower(name),key LIMIT $5 OFFSET $6),
        linked AS (
            SELECT DISTINCT ON (p.key) p.key,a.id AS artist_id
            FROM (SELECT key,mbid,artist_id,count(*) AS uses FROM person
                WHERE artist_id IS NOT NULL AND key IN (SELECT key FROM page)
                GROUP BY key,mbid,artist_id) p ",
        visible_artist!("p.artist_id", "p.mbid"),
        " ORDER BY p.key,p.uses DESC,a.id)
        SELECT count.total,page.key,page.name,page.mbid,linked.artist_id,page.tracks,page.albums
        FROM (SELECT count(*) AS total FROM found) count
        LEFT JOIN page ON true LEFT JOIN linked ON linked.key=page.key
        ORDER BY CASE WHEN $4 THEN page.tracks END DESC,lower(page.name),page.key"
    ))
    .bind(session.user)
    .bind(wanted)
    .bind(pattern)
    .bind(by_tracks)
    .bind(limit)
    .bind(offset);
    let rows: Vec<PersonRow> = if query.q.as_deref().is_none_or(str::is_empty) {
        static KEPT: LazyLock<Kept<PeoplePage, Vec<PersonRow>>> = LazyLock::new(Default::default);
        let libs = granted(&pool, session.user).await?;
        let key = (session.user, libs, query.role, by_tracks, limit, offset);
        let reader = pool.clone();
        KEPT.get(key, async move { read.fetch_all(&reader).await })
            .await?
    } else {
        read.fetch_all(&pool).await?
    };
    let total = rows.first().map_or(0, |row| row.total);
    let people = rows
        .into_iter()
        .filter_map(|row| {
            Some(MusicPersonSummary {
                key: row.key?,
                name: row.name?,
                role: wanted,
                artist_id: row.artist_id,
                mbid: row.mbid,
                tracks: row.tracks?,
                albums: row.albums?,
            })
        })
        .collect();
    Ok(Json(MusicPeople {
        people,
        total,
        next: next(limit, offset, total),
    }))
}

async fn credits(
    session: Session,
    State(pool): State<PgPool>,
) -> Result<Json<MusicCredits>, ApiError> {
    static KEPT: LazyLock<Kept<(Uuid, Vec<Uuid>), MusicCredits>> = LazyLock::new(Default::default);
    let libs = granted(&pool, session.user).await?;
    let user = session.user;
    KEPT.get(
        (user, libs),
        async move { count_credits(&pool, user).await },
    )
    .await
    .map(Json)
}

async fn count_credits(pool: &PgPool, user: Uuid) -> Result<MusicCredits, ApiError> {
    let works = sqlx::query_scalar(concat!(
        works!("true"),
        " SELECT count(*) FROM (SELECT FROM identified GROUP BY key HAVING count(title)>0) found"
    ))
    .bind(user)
    .fetch_one(pool);
    let (roles, works) = tokio::try_join!(role_people(pool, user), async {
        works.await.map_err(ApiError::from)
    })?;
    Ok(MusicCredits { roles, works })
}

/// The number of people in each role, with the identity rules of the list.
async fn role_people(pool: &PgPool, account: Uuid) -> Result<Vec<MusicRolePeople>, ApiError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(concat!(
        "WITH ",
        credit!(),
        ",
        mine AS MATERIALIZED (
            SELECT role,folded,mbid,count(*) FROM credit GROUP BY role,folded,mbid),
        alias AS (
            SELECT folded,min(mbid::text)::uuid AS mbid FROM mine WHERE mbid IS NOT NULL
            GROUP BY folded HAVING count(DISTINCT mbid)=1)
        SELECT m.role,count(DISTINCT coalesce('mbid:'||coalesce(m.mbid,a.mbid)::text,
                'name:'||m.folded))
        FROM mine m LEFT JOIN alias a ON m.mbid IS NULL AND a.folded=m.folded
        GROUP BY m.role"
    ))
    .bind(account)
    .fetch_all(pool)
    .await?;
    let mut roles = rows
        .into_iter()
        .map(|(name, people)| {
            Ok(MusicRolePeople {
                role: stored_role(&name)?,
                people,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    roles.sort_by_key(|count| position(count.role));
    Ok(roles)
}

#[derive(sqlx::FromRow)]
struct PersonDetailRow {
    name: Option<String>,
    artist_id: Option<Uuid>,
    roles: Vec<String>,
    role_tracks: Vec<i64>,
    role_albums: Vec<i64>,
    album_ids: Vec<Uuid>,
    track_ids: Vec<Uuid>,
}

async fn person(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<PersonQuery>,
) -> Result<Json<MusicPerson>, ApiError> {
    let key = person_key(&query.key)?;
    let wanted = query.role.as_deref().map(role).transpose()?;
    let (limit, offset) = page(query.limit, query.offset);
    let key = canonical_person(&pool, session.user, key).await?;
    let (id, name) = key.parts();
    let row: PersonDetailRow = sqlx::query_as(concat!(
        person!(),
        ",
        counts AS (
            SELECT role,count(DISTINCT track_id) AS tracks,count(DISTINCT album_id) AS albums
            FROM mine GROUP BY role),
        chosen AS (SELECT track_id,album_id FROM mine WHERE $4::text IS NULL OR role=$4)
        SELECT (SELECT mode() WITHIN GROUP (ORDER BY name) FROM mine) AS name,
            (SELECT a.id FROM mine ",
        visible_artist!("mine.artist_id", "$2"),
        " GROUP BY a.id ORDER BY count(*) DESC,a.id LIMIT 1) AS artist_id,
            ARRAY(SELECT role FROM counts ORDER BY role) AS roles,
            ARRAY(SELECT tracks FROM counts ORDER BY role) AS role_tracks,
            ARRAY(SELECT albums FROM counts ORDER BY role) AS role_albums,
            ARRAY(SELECT b.id FROM entities b WHERE b.id IN (SELECT album_id FROM chosen)
                ORDER BY b.release_date DESC NULLS LAST,b.year DESC NULLS LAST,b.sort_title,b.id
                LIMIT 500) AS album_ids,
            ARRAY(SELECT t.id FROM (SELECT DISTINCT track_id,album_id FROM chosen
                    WHERE track_id IS NOT NULL) c
                JOIN entities t ON t.id=c.track_id JOIN entities b ON b.id=c.album_id
                LEFT JOIN music_tracks n ON n.id=t.id
                ORDER BY b.release_date DESC NULLS LAST,b.year DESC NULLS LAST,b.sort_title,b.id,
                    n.disc_number,n.track_number,t.sort_title,t.id
                LIMIT $5 OFFSET $6) AS track_ids"
    ))
    .bind(session.user)
    .bind(id)
    .bind(name)
    .bind(wanted)
    // One extra track shows that another page follows.
    .bind(limit + 1)
    .bind(offset)
    .fetch_one(&pool)
    .await?;
    let display = row.name.ok_or_else(missing)?;
    let mut roles = row
        .roles
        .iter()
        .zip(row.role_tracks)
        .zip(row.role_albums)
        .map(|((name, tracks), albums)| {
            Ok(MusicRoleCount {
                role: stored_role(name)?,
                tracks,
                albums,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    roles.sort_by_key(|count| position(count.role));
    let mut track_ids = row.track_ids;
    let more = track_ids.len() as i64 > limit;
    track_ids.truncate(limit as usize);
    Ok(Json(MusicPerson {
        key: key.text(),
        name: display,
        artist_id: row.artist_id,
        mbid: id,
        roles,
        album_ids: row.album_ids,
        track_ids,
        next: more.then(|| offset.saturating_add(limit)),
    }))
}

#[derive(Clone, sqlx::FromRow)]
struct WorkRow {
    total: i64,
    key: Option<String>,
    title: Option<String>,
    mbid: Option<Uuid>,
    composers: Option<Vec<String>>,
    recordings: Option<i64>,
    movements: Option<i64>,
}

/// The account, its libraries, and the page.
type WorksPage = (Uuid, Vec<Uuid>, i64, i64);

async fn works(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<WorksQuery>,
) -> Result<Json<MusicWorks>, ApiError> {
    let pattern = pattern(query.q.as_deref())?;
    let (limit, offset) = page(query.limit, query.offset);
    let composer = query.composer.as_deref().map(person_key).transpose()?;
    let (mut tracks, mut composer_key) = (None::<Vec<Uuid>>, None);
    if let Some(key) = composer {
        let key = canonical_person(&pool, session.user, key).await?;
        let (id, name) = key.parts();
        tracks = Some(
            sqlx::query_scalar(concat!(
                person!(),
                " SELECT track_id FROM mine WHERE role='composer' AND track_id IS NOT NULL
                  UNION SELECT t.id FROM mine m
                  JOIN entities t ON t.parent_id=m.album_id AND t.kind='track' AND t.available
                  WHERE m.role='composer' AND m.track_id IS NULL"
            ))
            .bind(session.user)
            .bind(id)
            .bind(name)
            .fetch_all(&pool)
            .await?,
        );
        composer_key = Some(key.text());
    }
    let all = tracks.is_none() && pattern.is_empty();
    let read = sqlx::query_as(concat!(
        works!("($2::uuid[] IS NULL OR w.entity_id=ANY($2))"),
        ",
        found AS MATERIALIZED (
            SELECT key,mbid,mode() WITHIN GROUP (ORDER BY title) AS title,
                count(DISTINCT album_id) AS recordings,
                count(DISTINCT coalesce(number::text,lower(movement))) AS movements
            FROM identified GROUP BY key,mbid
            HAVING count(title)>0 AND ($3='' OR bool_or(title ILIKE $3 ESCAPE '!'))
                AND ($4::text IS NULL OR bool_or($4=ANY(keys)))),
        page AS (SELECT * FROM found ORDER BY lower(title),key LIMIT $5 OFFSET $6),
        listed AS (
            SELECT m.key,array_agg(names.name ORDER BY lower(names.name),names.key) AS composers
            FROM (SELECT DISTINCT i.key,k.composer FROM identified i
                CROSS JOIN unnest(i.keys) AS k(composer)
                WHERE i.key IN (SELECT key FROM page)) m
            JOIN names ON names.key=m.composer GROUP BY m.key)
        SELECT count.total,page.key,page.title,page.mbid,listed.composers,
            page.recordings,page.movements
        FROM (SELECT count(*) AS total FROM found) count
        LEFT JOIN page ON true LEFT JOIN listed ON listed.key=page.key
        ORDER BY lower(page.title),page.key"
    ))
    .bind(session.user)
    .bind(tracks)
    .bind(pattern)
    .bind(composer_key)
    .bind(limit)
    .bind(offset);
    let rows: Vec<WorkRow> = if all {
        static KEPT: LazyLock<Kept<WorksPage, Vec<WorkRow>>> = LazyLock::new(Default::default);
        let libs = granted(&pool, session.user).await?;
        let reader = pool.clone();
        KEPT.get((session.user, libs, limit, offset), async move {
            read.fetch_all(&reader).await
        })
        .await?
    } else {
        read.fetch_all(&pool).await?
    };
    let total = rows.first().map_or(0, |row| row.total);
    let works = rows
        .into_iter()
        .filter_map(|row| {
            Some(MusicWorkSummary {
                key: row.key?,
                title: row.title?,
                mbid: row.mbid,
                composers: row.composers.unwrap_or_default(),
                recordings: row.recordings?,
                movements: row.movements?,
            })
        })
        .collect();
    Ok(Json(MusicWorks {
        works,
        total,
        next: next(limit, offset, total),
    }))
}

/// The work that a title and composers stand for: its ID or folded title, and
/// its key. That is the name key itself, or else the only ID they count under.
async fn named_work(
    pool: &PgPool,
    account: Uuid,
    title: String,
    composers: Vec<Key>,
) -> Result<(Option<Uuid>, Option<String>, String), ApiError> {
    let composers: Vec<String> = canonical(pool, account, composers)
        .await?
        .iter()
        .map(Key::text)
        .collect();
    let found: Vec<(String, String)> = sqlx::query_as(concat!(
        works!("lower(btrim(w.title))=lower(btrim($2))"),
        " SELECT DISTINCT key,folded FROM identified
          WHERE folded=lower(btrim($2)) AND keys@>$3 AND keys<@$3"
    ))
    .bind(account)
    .bind(title)
    .bind(composers)
    .fetch_all(pool)
    .await?;
    if let Some((key, folded)) = found.iter().find(|(key, _)| key.starts_with("name:")) {
        return Ok((None, Some(folded.clone()), key.clone()));
    }
    match &found[..] {
        [(key, _)] => {
            let id = key.strip_prefix("mbid:").ok_or_else(missing)?;
            Ok((Some(mbid(id)?), None, key.clone()))
        }
        _ => Err(missing()),
    }
}

#[derive(sqlx::FromRow)]
struct WorkTrackRow {
    title: Option<String>,
    mbid: Option<Uuid>,
    composer_keys: Vec<String>,
    composer_names: Vec<String>,
    album_id: Uuid,
    track_id: Uuid,
    movement: Option<String>,
    number: Option<i32>,
}

async fn work(
    session: Session,
    State(pool): State<PgPool>,
    Query(query): Query<WorkQuery>,
) -> Result<Json<MusicWorkDetail>, ApiError> {
    let (id, title, wanted) = match work_key(&query.key)? {
        WorkKey::Mbid(id) => (Some(id), None, format!("mbid:{id}")),
        WorkKey::Name { title, composers } => {
            named_work(&pool, session.user, title, composers).await?
        }
    };
    // Other works with the same title decide whether a name has a single ID.
    let rows: Vec<WorkTrackRow> = sqlx::query_as(concat!(
        works!(
            "w.musicbrainz_key=$2 OR lower(btrim(w.title))=ANY(ARRAY(
                SELECT lower(btrim(title)) FROM music_works
                WHERE musicbrainz_key=$2 AND title IS NOT NULL) || $3::text)"
        ),
        ",
        found AS MATERIALIZED (SELECT * FROM identified WHERE key=$4),
        composers AS (
            SELECT names.key,names.name FROM names
            WHERE names.key IN (SELECT unnest(keys) FROM found)),
        entry AS (
            SELECT DISTINCT ON (track_id) track_id,album_id,movement,number FROM found
            ORDER BY track_id,priority,ordinal)
        SELECT (SELECT mode() WITHIN GROUP (ORDER BY title) FROM found) AS title,
            (SELECT mbid FROM found LIMIT 1) AS mbid,
            ARRAY(SELECT key FROM composers ORDER BY lower(name),key) AS composer_keys,
            ARRAY(SELECT name FROM composers ORDER BY lower(name),key) AS composer_names,
            entry.album_id,entry.track_id,entry.movement,entry.number
        FROM entry
        JOIN entities t ON t.id=entry.track_id JOIN entities b ON b.id=entry.album_id
        LEFT JOIN music_tracks n ON n.id=t.id
        ORDER BY b.release_date DESC NULLS LAST,b.year DESC NULLS LAST,b.sort_title,b.id,
            entry.number,n.disc_number,n.track_number,t.sort_title,t.id"
    ))
    .bind(session.user)
    .bind(id)
    .bind(title)
    .bind(&wanted)
    .fetch_all(&pool)
    .await?;
    let first = rows.first().ok_or_else(missing)?;
    let title = first.title.clone().ok_or_else(missing)?;
    let mbid = first.mbid;
    let composers = first
        .composer_keys
        .iter()
        .zip(&first.composer_names)
        .map(|(key, name)| MusicComposer {
            key: key.clone(),
            name: name.clone(),
        })
        .collect();
    let mut recordings: Vec<MusicRecording> = Vec::new();
    for row in rows {
        let track = MusicRecordingTrack {
            id: row.track_id,
            movement: row.movement,
            number: row.number,
        };
        match recordings.last_mut() {
            Some(recording) if recording.album_id == row.album_id => recording.tracks.push(track),
            _ => recordings.push(MusicRecording {
                album_id: row.album_id,
                tracks: vec![track],
            }),
        }
    }
    Ok(Json(MusicWorkDetail {
        key: wanted,
        title,
        mbid,
        composers,
        recordings,
    }))
}
