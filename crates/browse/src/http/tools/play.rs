//! Playing songs on a running client of the same account.

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Answer, Caller, Change, Entry, Outcome, Refusal, make, rows, schema};
use crate::http::{
    players::{self, Command, Instruction},
    profile,
};

pub(super) const PLAYERS: Entry = Entry {
    name: "list_players",
    title: "Players",
    description: "List the person's running Heya apps that can play now.",
    input: schema::<Players>,
    needs: Change::Save,
    history: false,
    history_fields: &[],
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Players {}

/// The running players as (ID, name, whether something sounds).
fn running(caller: &Caller) -> Vec<(Uuid, String, bool)> {
    let view = json!(players::view(caller.session.user, caller.session.id));
    let all = view["players"].as_array();
    all.into_iter()
        .flatten()
        // A device is not an app that somebody has open.
        .filter(|player| player["kind"] == "app" || !player["item"].is_null())
        .filter_map(|player| {
            let name = player["name"].as_str().unwrap_or("Heya").to_owned();
            let sounds = !player["item"].is_null() && player["paused"] != true;
            Some((rows::id(&player["id"])?, name, sounds))
        })
        .collect()
}

fn named(players: &[(Uuid, String, bool)]) -> Vec<Value> {
    players
        .iter()
        .map(|(id, name, sounds)| json!({"id": id, "name": name, "playing": sounds}))
        .collect()
}

pub(super) fn players(caller: &Caller, _: Players) -> Outcome {
    let players = running(caller);
    Ok(Answer {
        value: json!({"total": players.len(), "players": named(&players)}),
        ..Answer::default()
    })
}

pub(super) const SONGS: Entry = Entry {
    name: "play_songs",
    title: "Play songs",
    description: "Play songs in one of the person's running Heya apps, or add them at the end of \
        the queue. `now` replaces the queue, so use it only if the person asks for music now.",
    input: schema::<PlaySongs>,
    needs: Change::Save,
    history: false,
    history_fields: &[],
};

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum When {
    Now,
    EndOfQueue,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PlaySongs {
    /// 1 to 500 song IDs in the order to play them.
    songs: Vec<Uuid>,
    when: When,
    /// An ID from list_players, for `now`. Null takes the only running app.
    player_id: Option<Uuid>,
}

/// The player to use: the named one, or else the only one.
fn chosen(running: &[(Uuid, String, bool)], wish: Option<Uuid>) -> Result<usize, Refusal> {
    let found = match wish {
        Some(id) => running.iter().position(|player| player.0 == id),
        None if running.len() == 1 => Some(0),
        None => None,
    };
    found.ok_or_else(|| {
        if running.is_empty() {
            Refusal::missing("No Heya app of the person is running. Ask them to open one.")
        } else {
            Refusal::arguments(format!(
                "Give the player_id of one of these apps: {}.",
                Value::from(named(running))
            ))
        }
    })
}

pub(super) async fn songs(pool: &PgPool, caller: &Caller, asked: PlaySongs) -> Outcome {
    let user = caller.session.user;
    let running = running(caller);
    // Look for the player first: without one the queue stays as it is.
    let player = match asked.when {
        When::Now => Some(&running[chosen(&running, asked.player_id)?]),
        When::EndOfQueue => None,
    };
    let (seconds, found) = make::checked(pool, caller, &asked.songs).await?;
    profile::queue_songs(pool, user, &asked.songs, player.is_some()).await?;
    let mut value = json!({"songs": asked.songs.len(), "seconds": seconds});
    if let Some((id, name, _)) = player {
        let start = Command::Start {
            position_ms: Some(0),
            repeat: None,
            dj_mixing: None,
        };
        if !players::send_to(user, *id, Instruction::Control(start)) {
            return Err(Refusal::missing(
                "The app closed meanwhile. The songs are in the queue.",
            ));
        }
        value["playing_on"] = json!(name);
    } else {
        value["queued"] = true.into();
    }
    Ok(Answer {
        value,
        found,
        proposal: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_is_only_guessed_when_there_is_one() {
        let one = vec![(Uuid::from_u128(1), "Mac".to_owned(), false)];
        let mut two = one.clone();
        two.push((Uuid::from_u128(2), "TV".to_owned(), true));
        assert_eq!(chosen(&one, None).unwrap(), 0);
        assert_eq!(chosen(&two, Some(Uuid::from_u128(2))).unwrap(), 1);
        assert_eq!(chosen(&[], None).unwrap_err().code, "not_found");
        let refusal = chosen(&two, None).unwrap_err();
        assert!(refusal.message.contains("TV"), "{}", refusal.message);
        assert!(chosen(&one, Some(Uuid::from_u128(2))).is_err());
    }
}
