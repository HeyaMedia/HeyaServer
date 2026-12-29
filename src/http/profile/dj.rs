//! The guest DJ of an account's queue. After each queue change it adds the next
//! picks behind the current song.

use std::collections::HashSet;

use aide::axum::{ApiRouter, routing::put_with};
use axum::{Json, extract::State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    ApiError, Section, bump_revision, current_revision,
    entry::{MAX_ITEMS, Queue},
    lock_revision,
    media::{Media, Reference, Role},
    protected, queue, read_committed, snapshot,
};
use crate::http::{
    client::Session,
    players::queue_changed,
    sonic::{self, GuestDj},
};

#[derive(Deserialize, Serialize, JsonSchema)]
#[schemars(rename = "GuestDjChoice")]
#[serde(deny_unknown_fields)]
struct Choice {
    /// The DJ to turn on, or null to turn it off.
    dj: Option<GuestDj>,
}

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route("/v1/queue/dj", put_with(choose, |op| {
        protected(op).id("guestDj").tag("Music")
            .summary("Choose the guest DJ that adds songs to the account's queue")
            .description("A change removes the upcoming songs of the last DJ. The DJ stays on for later queues until it is turned off. The queue section names the DJ and the songs it added.")
            .response::<200, Json<Choice>>()
    }))
}

async fn choose(
    session: Session,
    State(pool): State<PgPool>,
    Json(input): Json<Choice>,
) -> Result<Json<Choice>, ApiError> {
    let user = session.user;
    let mut tx = read_committed(&pool).await?;
    lock_revision(&mut tx, user, Section::Queue).await?;
    let mut queue = queue::load(&mut tx, user)
        .await?
        .map(|(_, queue)| queue)
        .unwrap_or_default();
    if queue.dj != input.dj {
        queue.dj = input.dj;
        dismiss(&mut queue);
        if queue::save(&mut tx, user, queue).await? {
            bump_revision(&mut tx, user, Section::Queue).await?;
        }
        tx.commit().await?;
        queue_changed(user);
        // The DJ is on even when this turn finds nothing. The next change tries again.
        if let Err(error) = turn(&pool, user).await {
            tracing::warn!(target: "heya::http::profile::dj",
                code = error.into_problem().1.code,
                "guest DJ could not extend the queue"
            );
        }
    }
    Ok(Json(input))
}

/// Remove the DJ songs that have not played.
fn dismiss(queue: &mut Queue) {
    let after = (queue.index + 1).min(queue.items.len());
    let upcoming = queue.items.split_off(after);
    let gone: HashSet<_> = upcoming
        .iter()
        .filter_map(Reference::single)
        .filter(|id| queue.dj_songs.contains(id))
        .collect();
    queue.items.extend(
        upcoming
            .into_iter()
            .filter(|item| item.single().is_none_or(|id| !gone.contains(&id))),
    );
    queue.dj_songs.retain(|id| !gone.contains(id));
    if let Some(order) = &mut queue.shuffle {
        order.original.retain(|id| !gone.contains(id));
        order.added.retain(|id| !gone.contains(id));
    }
}

/// Let the DJ follow a queue change without holding up its answer.
pub fn follow(pool: &PgPool, user: Uuid) {
    let pool = pool.clone();
    tokio::spawn(async move {
        if let Err(error) = turn(&pool, user).await {
            tracing::warn!(target: "heya::http::profile::dj",
                code = error.into_problem().1.code,
                "guest DJ could not extend the queue"
            );
        }
    });
}

#[derive(Debug, PartialEq)]
struct Plan {
    /// How many of the DJ's songs already follow the current one.
    runway: usize,
    need: usize,
    seed: Uuid,
    toward: Option<Uuid>,
}

/// Echo, Spotlight and Timewarp take over: they keep two songs ahead. Flow adds
/// two songs and Encore one after each of the listener's, then they step back
/// until the listener's queue ends. Voyage walks to the listener's next song.
fn plan(mode: GuestDj, items: &[Uuid], index: usize, ours: &HashSet<Uuid>) -> Option<Plan> {
    let &current = items.get(index)?;
    let upcoming = &items[index + 1..];
    let runway = upcoming.iter().take_while(|id| ours.contains(id)).count();
    let next = upcoming.get(runway).copied();
    let playing_ours = ours.contains(&current);
    let target = match mode {
        GuestDj::Voyage if runway > 0 || (playing_ours && next.is_some()) => return None,
        GuestDj::Voyage => 3,
        GuestDj::Flow | GuestDj::Encore if playing_ours && next.is_some() => return None,
        GuestDj::Encore if next.is_some() => 1,
        _ => 2,
    };
    let need = usize::checked_sub(target, runway).filter(|&need| need > 0)?;
    let seed = match mode {
        // These continue from their own last pick.
        GuestDj::Echo | GuestDj::Flow if runway > 0 => upcoming[runway - 1],
        _ => current,
    };
    Some(Plan {
        runway,
        need,
        seed,
        toward: next.filter(|_| mode == GuestDj::Voyage),
    })
}

async fn turn(pool: &PgPool, user: Uuid) -> Result<(), ApiError> {
    let mut tx = snapshot(pool).await?;
    let revision = current_revision(&mut tx, user, Section::Queue).await?;
    let Some((_, queue)) = queue::load(&mut tx, user).await? else {
        return Ok(());
    };
    let Some(mode) = queue.dj else { return Ok(()) };
    let ours: HashSet<_> = queue.dj_songs.iter().copied().collect();
    let media = Media::load(&mut tx, user, queue.items.iter(), false, false).await?;
    tx.commit().await?;
    let (visible, index) = queue.visible_members(&media);
    let song = |id: Uuid| {
        media
            .canonical(&Reference::canonical(id), Role::Song)
            .is_some()
    };
    let Some(plan) = plan(mode, &visible, index, &ours) else {
        return Ok(());
    };
    // Audiobook chapters keep their order.
    if !song(plan.seed)
        || queue.items.get(queue.index).and_then(Reference::single) != Some(visible[index])
    {
        return Ok(());
    }
    let room = MAX_ITEMS.saturating_sub(queue.items.len());
    let need = plan.need.min(room);
    if need == 0 {
        return Ok(());
    }
    let mut excluded: Vec<_> = queue.items.iter().filter_map(Reference::single).collect();
    excluded.extend(&queue.removed);
    let picks = sonic::dj_picks(
        pool,
        user,
        mode,
        plan.seed,
        plan.toward.filter(|&id| song(id)),
        excluded,
        need,
    )
    .await?;
    if picks.is_empty() {
        return Ok(());
    }
    let mut tx = read_committed(pool).await?;
    // A newer queue starts its own turn.
    if lock_revision(&mut tx, user, Section::Queue).await? != revision {
        return Ok(());
    }
    let Some((_, mut queue)) = queue::load(&mut tx, user).await? else {
        return Ok(());
    };
    insert(&mut queue, &ours, &picks);
    queue.dj_songs.extend(picks);
    if queue::save(&mut tx, user, queue).await? {
        bump_revision(&mut tx, user, Section::Queue).await?;
    }
    tx.commit().await?;
    queue_changed(user);
    Ok(())
}

fn insert(queue: &mut Queue, ours: &HashSet<Uuid>, picks: &[Uuid]) {
    let after = queue.index + 1;
    let runway = queue.items[after..]
        .iter()
        .take_while(|item| item.single().is_some_and(|id| ours.contains(&id)))
        .count();
    let at = after + runway;
    queue
        .items
        .splice(at..at, picks.iter().copied().map(Reference::canonical));
    if let Some(order) = &mut queue.shuffle {
        order.added.extend(picks);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_dj_knows_when_to_add_and_when_to_step_back() {
        let ids: Vec<Uuid> = (0..6).map(Uuid::from_u128).collect();
        let ours = |list: &[usize]| list.iter().map(|&n| ids[n]).collect::<HashSet<_>>();
        let turn = |mode, count, index, mine: &[usize]| {
            plan(mode, &ids[..count], index, &ours(mine))
                .map(|plan| (plan.runway, plan.need, plan.seed, plan.toward))
        };
        use GuestDj::*;
        // The listener's song plays with another of theirs next.
        assert_eq!(turn(Echo, 2, 0, &[]), Some((0, 2, ids[0], None)));
        assert_eq!(turn(Encore, 2, 0, &[]), Some((0, 1, ids[0], None)));
        assert_eq!(turn(Voyage, 2, 0, &[]), Some((0, 3, ids[0], Some(ids[1]))));
        // One pick is left ahead: Echo chains from it and Spotlight stays with the current song.
        assert_eq!(turn(Echo, 3, 0, &[1]), Some((1, 1, ids[1], None)));
        assert_eq!(turn(Spotlight, 3, 0, &[1]), Some((1, 1, ids[0], None)));
        assert_eq!(turn(Voyage, 3, 0, &[1]), None);
        // A pick plays with the listener's song next.
        assert_eq!(turn(Echo, 3, 1, &[1]), Some((0, 2, ids[1], None)));
        for mode in [Flow, Encore, Voyage] {
            assert_eq!(turn(mode, 3, 1, &[1]), None);
        }
        // The listener's queue has ended.
        assert_eq!(turn(Encore, 2, 1, &[1]), Some((0, 2, ids[1], None)));
        assert_eq!(turn(Voyage, 2, 1, &[1]), Some((0, 3, ids[1], None)));
        assert_eq!(turn(Echo, 0, 0, &[]), None);
    }
}
