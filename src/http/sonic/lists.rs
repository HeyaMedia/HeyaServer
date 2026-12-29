//! The fixed song list of each of an account's mixes.
//!
//! The made mixes are written when their set is made. A ranked mix gets its
//! list when it is first opened or played. A list stays until the day turns or
//! the account asks for new mixes, so a page shows what plays.
use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Path, State},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{
    ApiError, blend,
    made::{self, MixKind},
    mixes::{self, Mix, MixArtist},
    moment,
    reasons::{self, Reason},
    search_slot, snapshot,
};
use crate::http::client::{Item, Session, hidden, listed_songs};
use crate::http::say::Say;

/// The mixes ranked from the account's own signals. Their IDs are fixed.
const RANKED: [Mix; 4] = [Mix::Daily, Mix::Favorites, Mix::Rediscover, Mix::Discovery];
/// Songs in a ranked list.
const RANKED_SIZE: usize = 50;

#[derive(sqlx::FromRow)]
pub(super) struct List {
    pub(super) mix: String,
    pub(super) kind: String,
    pub(super) title: String,
    pub(super) description: String,
    pub(super) about: Option<Vec<String>>,
    pub(super) personal: Option<bool>,
    pub(super) made_at: DateTime<Utc>,
    pub(super) expires_at: DateTime<Utc>,
    pub(super) renew_at: DateTime<Utc>,
    pub(super) revision: i32,
    pub(super) turn: i32,
    pub(super) libraries: Vec<Uuid>,
    pub(super) songs: Vec<Uuid>,
}

/// Whether this ID names a ranked mix.
fn ranked_mix(id: &str) -> Option<Mix> {
    RANKED.into_iter().find(|mix| mix.id() == id)
}

/// The IDs that the made mixes never use.
pub(super) fn ranked_ids() -> Vec<String> {
    RANKED
        .iter()
        .map(|mix| mix.id())
        .chain([moment::ID])
        .map(str::to_owned)
        .collect()
}

macro_rules! read {
    ($filter:literal) => {
        concat!(
            "SELECT l.mix_key AS mix,l.kind,l.title,l.mix_description AS description,l.about,l.personal,l.made_at,l.expires_at,l.renew_at,
                    l.revision,l.turn,l.libraries,
                    ARRAY(SELECT s.entity_id FROM list_items s
                          WHERE s.origin='mix' AND s.account_id=l.account_id AND s.mix_key=l.mix_key
                          ORDER BY s.mix_position) AS songs
             FROM lists l WHERE l.origin='mix' AND l.account_id=$1 ",
            $filter
        )
    };
}

/// The account's made mixes, in the order of the list.
pub(super) async fn made(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<List>> {
    sqlx::query_as(read!(
        "AND l.kind<>'blend' AND l.mix_key NOT IN (SELECT unnest($2::text[])) ORDER BY l.place"
    ))
    .bind(user)
    .bind(ranked_ids())
    .fetch_all(pool)
    .await
}

pub(super) async fn one(
    conn: &mut PgConnection,
    user: Uuid,
    id: &str,
) -> sqlx::Result<Option<List>> {
    sqlx::query_as(read!("AND l.mix_key=$2"))
        .bind(user)
        .bind(id)
        .fetch_optional(conn)
        .await
}

/// Keep one list in place of the old one, and count the change. `why` has a
/// reason for each of its songs, in their order.
pub(super) async fn save(
    conn: &mut PgConnection,
    user: Uuid,
    list: &List,
    why: &[Option<Reason>],
    place: i32,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO lists(origin,revision,account_id,mix_key,kind,title,mix_description,made_at,expires_at,renew_at,turn,libraries,place,
              about,personal)
         VALUES('mix',1,$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         ON CONFLICT(account_id,mix_key) DO UPDATE SET kind=excluded.kind,title=excluded.title,
             mix_description=excluded.mix_description,made_at=excluded.made_at,
             expires_at=excluded.expires_at,renew_at=excluded.renew_at,turn=excluded.turn,
             libraries=excluded.libraries,place=excluded.place,
             about=excluded.about,personal=excluded.personal,
             revision=lists.revision+1 WHERE lists.origin='mix'",
    )
    .bind(user)
    .bind(&list.mix)
    .bind(&list.kind)
    .bind(&list.title)
    .bind(&list.description)
    .bind(list.made_at)
    .bind(list.expires_at)
    .bind(list.renew_at)
    .bind(list.turn)
    .bind(&list.libraries)
    .bind(place)
    .bind(&list.about)
    .bind(list.personal)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM list_items WHERE origin='mix' AND account_id=$1 AND mix_key=$2")
        .bind(user)
        .bind(&list.mix)
        .execute(&mut *conn)
        .await?;
    // A song that was removed while the list was drawn is left out.
    sqlx::query(
        "INSERT INTO list_items(origin,account_id,mix_key,mix_position,entity_id,reason,reason_values)
         SELECT 'mix',$1,$2,u.position,e.id,u.reason,
                CASE WHEN u.reason IS NOT NULL THEN array_remove(ARRAY[u.one,u.two],NULL) END
         FROM unnest($3::uuid[],$4::text[],$5::text[],$6::text[]) WITH ORDINALITY u(id,reason,one,two,position)
         JOIN entities e ON e.id=u.id",
    )
    .bind(user)
    .bind(&list.mix)
    .bind(&list.songs)
    .bind(each(why, |reason| Some(reason.code)))
    .bind(each(why, |reason| reason.about.first().map(String::as_str)))
    .bind(each(why, |reason| reason.about.get(1).map(String::as_str)))
    .execute(conn)
    .await?;
    Ok(())
}

fn each<'a>(
    why: &'a [Option<Reason>],
    part: impl Fn(&'a Reason) -> Option<&'a str>,
) -> Vec<Option<&'a str>> {
    why.iter()
        .map(|reason| reason.as_ref().and_then(&part))
        .collect()
}

/// The list of a ranked mix, drawn now if there is none or it has ended.
/// `None` when the mix has no songs for this account.
async fn ranked(pool: &PgPool, user: Uuid, mix: Mix) -> Result<Option<List>, ApiError> {
    let libraries = made::granted(pool, user).await?;
    let fresh = |list: &List| list.renew_at > Utc::now() && list.libraries == libraries;
    let mut conn = pool.acquire().await?;
    if let Some(list) = one(&mut conn, user, mix.id()).await?.filter(fresh) {
        return Ok(Some(list));
    }
    drop(conn);
    // One list per account and mix, so that two clicks give the same one.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,1))")
        .bind(format!("mix:{user}:{}", mix.id()))
        .execute(&mut *tx)
        .await?;
    if let Some(list) = one(&mut tx, user, mix.id()).await?.filter(fresh) {
        return Ok(Some(list));
    }
    let _slot = search_slot()?;
    let mut read = snapshot(pool).await?;
    let Some((kind, title, description)) = mixes::named(&mut read, user, mix).await? else {
        return Ok(None);
    };
    let songs = mixes::queue(&mut read, user, mix, None, RANKED_SIZE).await?;
    let why = mixes::reasons(&mut read, user, mix, &songs).await?;
    read.commit().await?;
    if songs.is_empty() {
        return Ok(None);
    }
    let now = Utc::now();
    let ends = made::day_end(now);
    let list = List {
        mix: mix.id().to_string(),
        kind,
        title,
        description,
        // The ranked mixes have fixed titles and descriptions.
        about: None,
        personal: None,
        made_at: now,
        expires_at: ends,
        renew_at: ends,
        revision: 1,
        turn: 0,
        libraries,
        songs,
    };
    save(&mut tx, user, &list, &why, 0).await?;
    let kept = one(&mut tx, user, mix.id()).await?;
    tx.commit().await?;
    Ok(kept)
}

/// The list under this ID, made if it is due. 404 for an ID that names no mix.
async fn open(pool: &PgPool, user: Uuid, id: &str) -> Result<Option<List>, ApiError> {
    if let Some(mix) = ranked_mix(id) {
        return ranked(pool, user, mix).await;
    }
    if let Some(list) = blend::open(pool, user, id).await? {
        return Ok(Some(list));
    }
    made::current(pool, user).await?;
    let mut conn = pool.acquire().await?;
    Ok(Some(one(&mut conn, user, id).await?.ok_or_else(hidden)?))
}

/// The songs of a mix that the account can play now, in the list's order.
pub(super) async fn queue(pool: &PgPool, user: Uuid, id: &str) -> Result<Vec<Uuid>, ApiError> {
    let Some(list) = open(pool, user, id).await? else {
        return Ok(Vec::new());
    };
    let mut tx = snapshot(pool).await?;
    let playable = mixes::tracks(&mut tx, user, &list.songs).await?;
    tx.commit().await?;
    let playable: std::collections::HashSet<Uuid> =
        playable.into_iter().map(|track| track.id).collect();
    Ok(list
        .songs
        .into_iter()
        .filter(|id| playable.contains(id))
        .collect())
}

#[derive(Serialize, JsonSchema)]
pub struct MixPage {
    id: String,
    /// The `mix` value of its queue. `made` also takes `mix_id`.
    mix: Mix,
    kind: MixKind,
    title: String,
    /// Why the mix is there.
    description: String,
    /// The title and the description for other languages. Null when there is no
    /// value inside, and for a mix that was made before they were kept.
    title_say: Option<Say>,
    description_say: Option<Say>,
    artist: Option<MixArtist>,
    made_at: DateTime<Utc>,
    /// Songs on the page.
    total: usize,
    duration_ms: i64,
    /// Grows each time the list is drawn anew.
    revision: i32,
    /// The songs with their albums and artists, as `POST /v1/browse/resolve`
    /// gives them.
    items: Vec<Item>,
    /// `results` has the songs in the order in which they play.
    shelves: BTreeMap<String, Vec<Uuid>>,
    /// Why a song is in the mix, by its ID. A song without one was drawn by
    /// chance, or before the server kept reasons.
    reasons: BTreeMap<Uuid, Say>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MixPath {
    /// The `id` of a listed mix.
    id: String,
}

/// One mix with the songs that its queue plays.
pub async fn page(
    session: Session,
    State(pool): State<PgPool>,
    Path(MixPath { id }): Path<MixPath>,
) -> Result<Json<MixPage>, ApiError> {
    let list = open(&pool, session.user, &id).await?.ok_or_else(hidden)?;
    let kind: MixKind = serde_json::from_value(list.kind.clone().into())
        .map_err(|error| sqlx::Error::Decode(error.into()))?;
    let mut tx = snapshot(&pool).await?;
    let playable: std::collections::HashMap<Uuid, Uuid> =
        mixes::tracks(&mut tx, session.user, &list.songs)
            .await?
            .into_iter()
            .map(|track| (track.id, track.album))
            .collect();
    let songs: Vec<Uuid> = list
        .songs
        .iter()
        .copied()
        .filter(|id| playable.contains_key(id))
        .collect();
    let seeds = songs
        .iter()
        .filter_map(|id| playable.get(id).copied())
        .collect();
    let artist = mixes::artist_of(&mut tx, session.user, kind, seeds).await?;
    let kept: Vec<(Uuid, String, Vec<String>)> = sqlx::query_as(
        "SELECT entity_id,reason,coalesce(reason_values,'{}') FROM list_items
         WHERE origin='mix' AND account_id=$1 AND mix_key=$2 AND reason IS NOT NULL",
    )
    .bind(session.user)
    .bind(&list.mix)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let reasons = kept
        .into_iter()
        .filter(|(id, ..)| playable.contains_key(id))
        .filter_map(|(id, code, about)| Some((id, reasons::said(&code, &about)?)))
        .collect();
    let (title_say, description_say) = made::said(kind, list.about.as_deref(), list.personal);
    let listed = listed_songs(&pool, session.user, songs).await?;
    Ok(Json(MixPage {
        mix: ranked_mix(&list.mix).unwrap_or(Mix::Made),
        id: list.mix,
        kind,
        title: list.title,
        description: list.description,
        title_say,
        description_say,
        artist,
        made_at: list.made_at,
        total: listed.total,
        duration_ms: listed.duration_ms,
        revision: list.revision,
        items: listed.items,
        shelves: listed.shelves,
        reasons,
    }))
}
