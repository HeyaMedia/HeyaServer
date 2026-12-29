//! The mix of two accounts: songs that both play, and then some from each. It
//! shows what the other one plays, so there is none until both have said yes,
//! and either can end it.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::PgConnection;

use super::{
    draw,
    flow::Flow,
    lists,
    made::{self, Made, MixKind},
    mixes,
    reasons::Reason,
    *,
};
use crate::http::events::note_change;

const ROUTE: &str = "/v1/music/blends";
/// The mix IDs of blends. The rest is the ID of the pair.
const PREFIX: &str = "blend-";
const SIZE: usize = 50;
const PER_ARTIST: usize = 3;
/// Neither side is shown with fewer songs of its own than this.
const FEWEST: usize = 5;
/// The strongest songs of each side that are looked at.
const POOL: i64 = 400;
/// Pairs of one account.
const MOST: i64 = 10;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            ROUTE,
            get_with(all, |op| {
                protected(op)
                    .id("musicBlends")
                    .tag("Music")
                    .summary("List the mixes shared with another account and who can be asked")
                    .response::<200, Json<Blends>>()
            })
            .post_with(ask, |op| {
                protected(op)
                    .id("askForBlend")
                    .tag("Music")
                    .summary("Ask another account for a mix of what both play")
                    .description("If that account has asked before, this agrees.")
                    .response::<200, Json<Blends>>()
            }),
        )
        .api_route(
            "/v1/music/blends/{id}/agree",
            post_with(agree, |op| {
                protected(op)
                    .id("agreeToBlend")
                    .tag("Music")
                    .summary("Say yes to a shared mix that another account asked for")
                    .response::<200, Json<Blends>>()
            }),
        )
        .api_route(
            "/v1/music/blends/{id}",
            axum_delete(end, |op| {
                protected(op)
                    .id("endBlend")
                    .tag("Music")
                    .summary("End a shared mix, decline it or take the question back")
                    .description("It is gone for both accounts at once.")
                    .response::<200, Json<Blends>>()
            }),
        )
}

use aide::axum::routing::delete_with as axum_delete;

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicBlends")]
pub(super) struct Blends {
    blends: Vec<Blend>,
    /// Other accounts that can be asked: they have music and take invitations.
    people: Vec<BlendPerson>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MusicBlend")]
struct Blend {
    id: Uuid,
    with: BlendPerson,
    state: BlendState,
    /// The mix in `GET /v1/music/mixes`. It is missing there while one of the
    /// two has too few songs that the other can open.
    mix_id: String,
}

#[derive(Serialize, JsonSchema)]
struct BlendPerson {
    id: Uuid,
    name: String,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum BlendState {
    /// This account has asked and waits for the other.
    Asked,
    /// The other account has asked this one.
    Waiting,
    Agreed,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "AskForBlend")]
struct Ask {
    account_id: Uuid,
}

/// Accounts besides `$1` that can be asked.
macro_rules! open_people {
    () => {
        " FROM accounts a WHERE a.id<>$1 AND NOT a.disabled AND a.room_invitations
          AND EXISTS (SELECT FROM library_access g JOIN libraries l ON l.id=g.library_id
              WHERE g.account_id=a.id AND l.kind='music' AND l.removed_at IS NULL)"
    };
}

async fn state(pool: &PgPool, user: Uuid) -> Result<Json<Blends>, ApiError> {
    let blends: Vec<(Uuid, Uuid, String, bool, bool)> = sqlx::query_as(
        "SELECT b.id,a.id,a.username,b.asked_by=$1,b.agreed_at IS NOT NULL
         FROM music_blends b
         JOIN accounts a ON a.id=CASE WHEN b.asked_by=$1 THEN b.asked ELSE b.asked_by END
         WHERE $1 IN (b.asked_by,b.asked) AND NOT a.disabled
         ORDER BY lower(a.username),b.id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?;
    let people: Vec<(Uuid, String)> = sqlx::query_as(concat!(
        "SELECT a.id,a.username",
        open_people!(),
        " AND NOT EXISTS (SELECT FROM music_blends b WHERE $1 IN (b.asked_by,b.asked)
              AND a.id IN (b.asked_by,b.asked))
          ORDER BY lower(a.username),a.id LIMIT 200"
    ))
    .bind(user)
    .fetch_all(pool)
    .await?;
    Ok(Json(Blends {
        blends: blends
            .into_iter()
            .map(|(id, other, name, mine, agreed)| Blend {
                id,
                with: BlendPerson { id: other, name },
                state: match (agreed, mine) {
                    (true, _) => BlendState::Agreed,
                    (_, true) => BlendState::Asked,
                    _ => BlendState::Waiting,
                },
                mix_id: format!("{PREFIX}{id}"),
            })
            .collect(),
        people: people
            .into_iter()
            .map(|(id, name)| BlendPerson { id, name })
            .collect(),
    }))
}

/// Both hear of it on every device.
async fn tell(conn: &mut PgConnection, accounts: [Uuid; 2]) -> sqlx::Result<()> {
    for account in accounts {
        note_change(conn, Some(account), ROUTE).await?;
    }
    Ok(())
}

async fn all(session: Session, State(pool): State<PgPool>) -> Result<Json<Blends>, ApiError> {
    state(&pool, session.user).await
}

async fn ask(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<Ask>,
) -> Result<Json<Blends>, ApiError> {
    let (user, other) = (session.user, input.account_id);
    let mut tx = pool.begin().await?;
    // The other one has asked before: both want it.
    let agreed = sqlx::query(
        "UPDATE music_blends SET agreed_at=coalesce(agreed_at,now())
         WHERE asked_by=$2 AND asked=$1",
    )
    .bind(user)
    .bind(other)
    .execute(&mut *tx)
    .await?;
    if agreed.rows_affected() == 0 {
        let pairs: i64 =
            sqlx::query_scalar("SELECT count(*) FROM music_blends WHERE $1 IN (asked_by,asked)")
                .bind(user)
                .fetch_one(&mut *tx)
                .await?;
        if pairs >= MOST {
            return Err(ApiError::new(StatusCode::CONFLICT, "too_many_blends"));
        }
        let open: bool = sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT",
            open_people!(),
            " AND a.id=$2)"
        ))
        .bind(user)
        .bind(other)
        .fetch_one(&mut *tx)
        .await?;
        if !open {
            return Err(hidden());
        }
        sqlx::query(
            "INSERT INTO music_blends(asked_by,asked) VALUES($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(user)
        .bind(other)
        .execute(&mut *tx)
        .await?;
    }
    tell(&mut tx, [user, other]).await?;
    tx.commit().await?;
    state(&pool, user).await
}

async fn agree(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Blends>, ApiError> {
    let mut tx = pool.begin().await?;
    let other: Uuid = sqlx::query_scalar(
        "UPDATE music_blends SET agreed_at=coalesce(agreed_at,now())
         WHERE id=$1 AND asked=$2 RETURNING asked_by",
    )
    .bind(id)
    .bind(session.user)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(hidden)?;
    tell(&mut tx, [session.user, other]).await?;
    tx.commit().await?;
    state(&pool, session.user).await
}

async fn end(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
) -> Result<Json<Blends>, ApiError> {
    let mut tx = pool.begin().await?;
    let (one, two): (Uuid, Uuid) = sqlx::query_as(
        "DELETE FROM music_blends WHERE id=$1 AND $2 IN (asked_by,asked)
         RETURNING asked_by,asked",
    )
    .bind(id)
    .bind(session.user)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(hidden)?;
    sqlx::query("DELETE FROM lists WHERE origin='mix' AND mix_key=$1")
        .bind(format!("{PREFIX}{id}"))
        .execute(&mut *tx)
        .await?;
    tell(&mut tx, [one, two]).await?;
    tx.commit().await?;
    state(&pool, session.user).await
}

/// Both have agreed and neither account is closed.
struct Pair {
    id: Uuid,
    other: Uuid,
    name: String,
}

async fn pairs(pool: &PgPool, user: Uuid) -> sqlx::Result<Vec<Pair>> {
    Ok(sqlx::query_as::<_, (Uuid, Uuid, String)>(
        "SELECT b.id,a.id,a.username FROM music_blends b
         JOIN accounts a ON a.id=CASE WHEN b.asked_by=$1 THEN b.asked ELSE b.asked_by END
         WHERE $1 IN (b.asked_by,b.asked) AND b.agreed_at IS NOT NULL AND NOT a.disabled
         ORDER BY b.agreed_at,b.id",
    )
    .bind(user)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(id, other, name)| Pair { id, other, name })
    .collect())
}

/// The account's blends of today, for the list of mixes.
pub(super) async fn current(pool: &PgPool, user: Uuid) -> Result<Vec<Made>, ApiError> {
    let mut made = Vec::new();
    for pair in pairs(pool, user).await? {
        made.extend(
            drawn(pool, user, pair)
                .await?
                .and_then(Made::kept)
                .filter(|mix| !mix.songs.is_empty()),
        );
    }
    Ok(made)
}

/// Whether this ID names a blend. Then its list, which is hidden as soon as one
/// of the two has ended it.
pub(super) async fn open(
    pool: &PgPool,
    user: Uuid,
    mix: &str,
) -> Result<Option<lists::List>, ApiError> {
    let Some(id) = mix.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    let pair = pairs(pool, user)
        .await?
        .into_iter()
        .find(|pair| pair.id.to_string() == id)
        .ok_or_else(hidden)?;
    drawn(pool, user, pair).await?.ok_or_else(hidden).map(Some)
}

/// The list of one pair for this listener, drawn once a day. One without songs
/// is kept too, so that a pair with too few is not looked at on each read.
async fn drawn(pool: &PgPool, user: Uuid, pair: Pair) -> Result<Option<lists::List>, ApiError> {
    let mix = format!("{PREFIX}{}", pair.id);
    let libraries = made::granted(pool, user).await?;
    let now = Utc::now();
    let mut conn = pool.acquire().await?;
    let kept = lists::one(&mut conn, user, &mix).await?;
    drop(conn);
    if let Some(list) = kept.filter(|list| list.renew_at > now && list.libraries == libraries) {
        return Ok(Some(list));
    }
    let mut read = snapshot(pool).await?;
    let mine = strongest(&mut read, user, user).await?;
    let theirs = strongest(&mut read, pair.other, user).await?;
    let ids: Vec<Uuid> = mine
        .keys()
        .chain(theirs.keys())
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let tracks = mixes::tracks(&mut read, user, &ids).await?;
    let flow = Flow::of(&mut read, &tracks).await?;
    read.commit().await?;
    // Both listeners draw with the same chance, so they mostly get the same songs.
    let order = pair.id.as_u64_pair().1 ^ (now.timestamp() / 86_400) as u64;
    let picked = pick(tracks, &mine, &theirs, order);
    let sides: HashMap<Uuid, Side> = picked.iter().copied().collect();
    let songs = flow.order(None, picked.into_iter().map(|(id, _)| id).collect());
    let why: Vec<_> = songs
        .iter()
        .map(|id| {
            Some(match sides[id] {
                Side::Both => Reason::one("song_both_play", pair.name.clone()),
                Side::Mine => Reason::plain("song_you_play"),
                Side::Theirs => Reason::one("song_from_person", pair.name.clone()),
            })
        })
        .collect();
    let ends = made::day_end(now);
    let list = lists::List {
        mix: mix.clone(),
        kind: MixKind::Blend.name(),
        title: format!("You and {}", pair.name),
        description: format!("Songs that you and {} play", pair.name),
        about: Some(vec![pair.name]),
        personal: Some(true),
        made_at: now,
        expires_at: ends,
        renew_at: ends,
        revision: 1,
        turn: 0,
        libraries,
        songs,
    };
    let mut tx = pool.begin().await?;
    // One of the two may have ended it meanwhile.
    let agreed: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT agreed_at FROM music_blends WHERE id=$1 FOR SHARE")
            .bind(pair.id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    if agreed.is_none() {
        return Ok(None);
    }
    lists::save(&mut tx, user, &list, &why, 999).await?;
    let list = lists::one(&mut tx, user, &mix).await?;
    tx.commit().await?;
    Ok(list)
}

/// What an account loves and plays, recent plays before old ones, as far as the
/// listener may open it. Songs that the account keeps out of its taste say
/// nothing about it.
async fn strongest(
    conn: &mut PgConnection,
    account: Uuid,
    listener: Uuid,
) -> Result<HashMap<Uuid, f32>, ApiError> {
    Ok(sqlx::query_as::<_, (Uuid, f32)>(concat!(
        "WITH marked AS (
             SELECT i.entity_id AS id,
                    max(CASE l.type WHEN 'loved' THEN 1.5 WHEN 'liked' THEN 1.0 END) AS mark
             FROM lists l JOIN list_items i ON l.origin='saved' AND i.origin='saved' AND i.list_id=l.id
             WHERE l.account_id=$1 AND l.type IN ('loved','liked') GROUP BY i.entity_id
         ), played AS (
             SELECT p.entity_id AS id, ln(1+p.play_count)
                 / (1+extract(epoch FROM greatest(now()-p.last_played_at,interval '0'))/86400/60) AS plays
             FROM account_items p WHERE p.account_id=$1 AND p.position_unit='ms'
                 AND p.play_count>0 AND p.last_played_at IS NOT NULL
                 AND p.entity_id NOT IN (
                     SELECT entity_id FROM unlearned_songs WHERE account_id=$1)
         )
         SELECT e.id,(coalesce(marked.mark,0)+coalesce(played.plays,0))::real AS score
         FROM marked FULL JOIN played ON played.id=marked.id
         JOIN entities e ON e.id=coalesce(marked.id,played.id)
         JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$2
         WHERE e.kind='track' AND e.available AND NOT EXISTS (
             SELECT FROM lists l JOIN list_items i ON l.origin='saved' AND i.origin='saved' AND i.list_id=l.id
             WHERE l.account_id=$1 AND l.type='disliked' AND i.entity_id=e.id)",
        crate::rights::age_open!("e", "$2"),
        "ORDER BY score DESC,e.id LIMIT $3"
    ))
    .bind(account)
    .bind(listener)
    .bind(POOL)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Both,
    Mine,
    Theirs,
}

/// The songs that both play first, then the two sides in turn. Nothing when one
/// side has too few.
fn pick(
    tracks: Vec<mixes::Track>,
    mine: &HashMap<Uuid, f32>,
    theirs: &HashMap<Uuid, f32>,
    order: u64,
) -> Vec<(Uuid, Side)> {
    let count = |side: &HashMap<Uuid, f32>| {
        tracks
            .iter()
            .filter(|track| side.contains_key(&track.id))
            .count()
    };
    if count(mine) < FEWEST || count(theirs) < FEWEST {
        return Vec::new();
    }
    let mut sides: [Vec<(mixes::Track, f32)>; 3] = Default::default();
    for track in tracks {
        let (at, score) = match (mine.get(&track.id), theirs.get(&track.id)) {
            (Some(a), Some(b)) => (0, a.min(*b)),
            (Some(a), None) => (1, *a),
            (None, Some(b)) => (2, *b),
            (None, None) => continue,
        };
        // Strong songs lead, and the day changes which of them.
        let score = score + draw::part(order, track.id);
        sides[at].push((track, score));
    }
    for side in &mut sides {
        side.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.id.cmp(&b.0.id)));
    }
    let [both, mine, theirs] = sides;
    let mut recordings = mixes::Recordings::default();
    let mut artists = HashMap::<Uuid, usize>::new();
    let mut picked = Vec::new();
    let mut take = |from: &mut dyn Iterator<Item = (mixes::Track, f32)>, side| {
        for (track, _) in from {
            let held = artists.entry(track.artist).or_default();
            if *held < PER_ARTIST && recordings.reserve(&track) {
                *held += 1;
                picked.push((track.id, side));
                return true;
            }
        }
        false
    };
    // Leave room for what only one of them plays, which is the reason to look.
    let (mut both, mut mine, mut theirs) = (both.into_iter(), mine.into_iter(), theirs.into_iter());
    let mut shared = 0;
    while shared < SIZE / 2 && take(&mut both, Side::Both) {
        shared += 1;
    }
    let mut left = SIZE - shared;
    let mut going = true;
    while going && left > 0 {
        going = false;
        for (from, side) in [
            (&mut mine as &mut dyn Iterator<Item = _>, Side::Mine),
            (&mut theirs, Side::Theirs),
        ] {
            if left > 0 && take(from, side) {
                left -= 1;
                going = true;
            }
        }
    }
    while left > 0 && take(&mut both, Side::Both) {
        left -= 1;
    }
    picked
}
