//! A smart playlist of a second kind: its songs come from several sources in
//! chosen shares, stay until a chosen day, and then rest for one round. The
//! rules beside it say which songs may take part.
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Datelike, Days, NaiveTime, Utc};

use super::{smart::Pick, *};
use crate::http::sonic::{
    self,
    same_song::{Song, Songs, nobody, performers},
};

/// Songs one artist may hold, while there are enough others.
const PER_ARTIST: usize = 3;
/// Days without a play after which a song counts as not heard for long, and
/// days for which a song counts as new in the library.
const LONG_DAYS: i32 = 60;
const NEW_DAYS: i32 = 60;
/// Plays that show that the account knows a song.
const KNOWN_PLAYS: i32 = 2;
/// Unplayed songs near the taste that are looked at.
const NEAR_SONGS: usize = 400;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SmartMix")]
pub(super) struct Refreshing {
    shares: Shares,
    /// The days on which the songs change, from 1 for Monday to 7 for Sunday,
    /// at midnight UTC. All seven change it daily.
    days: Vec<u8>,
}

/// How much comes from each source, as parts of their sum. A source with too
/// few songs leaves its place to the others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
#[schemars(rename = "SmartMixShares")]
struct Shares {
    /// Loved, thumbs up or played often.
    #[schemars(range(max = 100))]
    favorites: u8,
    /// Played before, but not for 60 days.
    #[schemars(range(max = 100))]
    not_heard_lately: u8,
    #[schemars(range(max = 100))]
    never_played: u8,
    /// Never played, and sounds like what the account plays. Needs analyzed
    /// songs.
    #[schemars(range(max = 100))]
    near_taste: u8,
    /// Added in the last 60 days.
    #[schemars(range(max = 100))]
    new_in_library: u8,
}

/// Where the songs of one share come from.
#[derive(Clone, Debug)]
pub(super) enum Source {
    Favorites,
    NotHeardLately,
    NeverPlayed,
    /// These songs, which were chosen by their sound.
    Near(Vec<Uuid>),
    New,
}

impl Source {
    /// The condition on a song `b` with its progress `h`.
    pub(super) fn condition(&self, sql: &mut QueryBuilder<Postgres>, user: Uuid) {
        match self {
            Self::Favorites => {
                sql.push("(");
                smart::favorite(sql, user);
                sql.push(")");
                learned(sql, user);
            }
            Self::NotHeardLately => {
                sql.push("(h.play_count>=")
                    .push_bind(KNOWN_PLAYS)
                    .push(" AND h.last_played_at<now()-make_interval(days => ")
                    .push_bind(LONG_DAYS)
                    .push("))");
                learned(sql, user);
            }
            Self::NeverPlayed => {
                sql.push("(coalesce(h.play_count,0)=0 AND h.last_played_at IS NULL)");
            }
            Self::Near(ids) => {
                sql.push("b.id=ANY(").push_bind(ids.clone()).push(")");
            }
            Self::New => {
                sql.push("b.added_at>now()-make_interval(days => ")
                    .push_bind(NEW_DAYS)
                    .push(")");
            }
        }
    }
}

/// Without the songs that the account keeps out of its taste.
fn learned(sql: &mut QueryBuilder<Postgres>, user: Uuid) {
    sql.push(" AND b.id NOT IN (SELECT entity_id FROM unlearned_songs WHERE account_id=")
        .push_bind(user)
        .push(")");
}

impl Refreshing {
    pub(super) fn valid(&self) -> bool {
        let shares = self.shares.all();
        shares.iter().all(|share| *share <= 100)
            && shares.iter().any(|share| *share > 0)
            && !self.days.is_empty()
            && self.days.len() <= 7
            && self.days.iter().all(|day| (1..=7).contains(day))
            && self.days.iter().collect::<HashSet<_>>().len() == self.days.len()
    }

    /// The next midnight at which the songs change.
    fn until(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let today = now.date_naive();
        let next = (1..=7)
            .map(|ahead| today + Days::new(ahead))
            .find(|day| {
                self.days
                    .contains(&(day.weekday().number_from_monday() as u8))
            })
            .unwrap_or(today + Days::new(7));
        next.and_time(NaiveTime::MIN).and_utc()
    }

    /// Draw the songs of one round.
    async fn draw(
        &self,
        rules: &SmartRules,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        round: &Round,
    ) -> Result<Vec<(Uuid, Option<i64>)>, ApiError> {
        let most = rules.most();
        let shares = self.shares.all();
        let near = if self.shares.near_taste > 0 {
            sonic::near_taste(pool, user, NEAR_SONGS).await?
        } else {
            Vec::new()
        };
        let sources = [
            Source::Favorites,
            Source::NotHeardLately,
            Source::NeverPlayed,
            Source::Near(near),
            Source::New,
        ];
        let wanted = places(shares, most);
        let mut drawn = Drawn {
            every_mix: rules.asks_for_mixes(),
            ..Drawn::default()
        };
        // The songs of the last round take part only when there are too few
        // others.
        for (turn, without) in [round.last.as_slice(), &[]].into_iter().enumerate() {
            if drawn.songs.len() == most || (turn > 0 && round.last.is_empty()) {
                break;
            }
            let mut found = Vec::new();
            for (source, wanted) in sources.iter().zip(wanted) {
                if wanted == 0 {
                    continue;
                }
                let pick = Pick {
                    source,
                    seed: &round.seed,
                    without,
                    // Room for songs that another source has, and for the artists.
                    most: wanted * 3 + 40,
                };
                found.push((wanted, rules.pick(pool, user, libs, f, pick).await?));
            }
            let ids: Vec<Uuid> = found
                .iter()
                .flat_map(|(_, songs)| songs.iter().map(|(id, _)| *id))
                .collect();
            let artists = performed(pool, &ids).await?;
            if drawn.songs.is_empty() {
                for (wanted, songs) in &found {
                    drawn.take(songs, &artists, *wanted, PER_ARTIST);
                }
            }
            // Places that a source left empty go to the others.
            for held in [PER_ARTIST, usize::MAX] {
                for (_, songs) in &found {
                    let left = most - drawn.songs.len();
                    drawn.take(songs, &artists, left, held);
                }
            }
        }
        let mut songs = drawn.songs;
        songs.sort_by_key(|(id, _)| sonic::drawn_place(&round.seed, *id));
        Ok(songs)
    }
}

impl Shares {
    fn all(self) -> [u8; 5] {
        [
            self.favorites,
            self.not_heard_lately,
            self.never_played,
            self.near_taste,
            self.new_in_library,
        ]
    }
}

/// Divide the places among the shares: whole parts first, then the largest
/// remainders.
fn places(shares: [u8; 5], most: usize) -> [usize; 5] {
    let sum: usize = shares.iter().map(|share| usize::from(*share)).sum();
    let sum = sum.max(1);
    let mut places = shares.map(|share| usize::from(share) * most / sum);
    let mut order: Vec<usize> = (0..5).filter(|at| shares[*at] > 0).collect();
    order.sort_by_key(|at| std::cmp::Reverse(usize::from(shares[*at]) * most % sum));
    let left = most - places.iter().sum::<usize>();
    for at in order.into_iter().take(left) {
        places[at] += 1;
    }
    places
}

#[derive(Default)]
struct Drawn {
    songs: Vec<(Uuid, Option<i64>)>,
    has: HashSet<Uuid>,
    /// The same songs, to know them again in another mix.
    same: Songs,
    /// The rules ask for remixes or versions, so only copies are left out.
    every_mix: bool,
    artists: HashMap<String, usize>,
}

impl Drawn {
    fn take(
        &mut self,
        songs: &[(Uuid, Option<i64>)],
        known: &HashMap<Uuid, Song>,
        mut wanted: usize,
        held: usize,
    ) {
        for (id, length) in songs {
            if wanted == 0 {
                return;
            }
            if self.has.contains(id) {
                continue;
            }
            let song = known.get(id);
            if song.is_some_and(|song| match self.every_mix {
                true => self.same.has_copy(song),
                false => self.same.has(song),
            }) {
                continue;
            }
            // A song whose performer is not known is by nobody else.
            let artist = song
                .and_then(|song| song.artist())
                .map_or_else(|| id.to_string(), str::to_owned);
            let count = self.artists.entry(artist).or_default();
            if *count < held {
                *count += 1;
                self.has.insert(*id);
                if let Some(song) = song {
                    self.same.insert(song);
                }
                wanted -= 1;
                self.songs.push((*id, *length));
            }
        }
    }
}

/// Each song by its title and who performs it.
async fn performed(pool: &PgPool, ids: &[Uuid]) -> sqlx::Result<HashMap<Uuid, Song>> {
    Ok(
        sqlx::query_as::<_, (Uuid, String, Vec<String>, Option<String>)>(concat!(
            "SELECT t.id,t.title,coalesce(",
            performers!("t.id"),
            ",'{}'),CASE WHEN NOT ",
            nobody!("r", "NULL::text"),
            " THEN r.title END
         FROM entities t JOIN entities a ON a.id=t.parent_id JOIN entities r ON r.id=a.parent_id
         WHERE t.id=ANY($1)"
        ))
        .bind(ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id, title, people, owner)| (id, Song::new(&title, &people, owner.as_deref())))
        .collect(),
    )
}

/// What a draw needs besides the rules.
#[derive(Default)]
struct Round {
    seed: String,
    last: Vec<Uuid>,
}

/// The songs of a refreshing mix. A saved playlist keeps them until its day. An
/// unsaved one, as the editor shows it, is drawn for this day.
pub(super) async fn songs(
    mix: &Refreshing,
    rules: &SmartRules,
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    f: &Browse,
) -> Result<Vec<(Uuid, Option<i64>)>, ApiError> {
    let now = Utc::now();
    let saved = f
        .list
        .as_deref()
        .and_then(|name| crate::http::profile::named_id(name, "playlist"));
    let Some(list) = saved else {
        let round = Round {
            seed: now.date_naive().to_string(),
            ..Round::default()
        };
        return mix.draw(rules, pool, user, libs, f, &round).await;
    };
    let text = serde_json::to_string(rules).map_err(ApiError::unavailable)?;
    if let Some(songs) = kept(pool, list, &text, now).await? {
        return rules.playable(pool, user, libs, f, &songs).await;
    }
    // One draw per playlist, so that two devices get the same songs.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,2))")
        .bind(format!("round:{list}"))
        .execute(&mut *tx)
        .await?;
    if let Some(songs) = kept(pool, list, &text, now).await? {
        tx.commit().await?;
        return rules.playable(pool, user, libs, f, &songs).await;
    }
    let old: Option<(DateTime<Utc>, i32)> = sqlx::query_as(
        "SELECT until,round FROM lists WHERE origin='saved' AND round IS NOT NULL AND id=$1",
    )
    .bind(list)
    .fetch_optional(&mut *tx)
    .await?;
    // Other rules before the day comes draw the same round anew.
    let next = old.is_none_or(|(until, _)| until <= now);
    let round = old.map_or(1, |(_, round)| round + i32::from(next));
    let last: Vec<Uuid> = sqlx::query_scalar(
        "SELECT entity_id FROM list_items WHERE origin='round' AND round_list_id=$1 AND round=$2 ORDER BY round_position",
    )
    .bind(list)
    .bind(round - 1)
    .fetch_all(&mut *tx)
    .await?;
    let round_of = Round {
        seed: format!("{list}:{round}"),
        last,
    };
    let songs = mix.draw(rules, pool, user, libs, f, &round_of).await?;
    sqlx::query("UPDATE lists SET round=$2,round_rules=$3,until=$4 WHERE origin='saved' AND id=$1")
        .bind(list)
        .bind(round)
        .bind(&text)
        .bind(mix.until(now))
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM list_items WHERE origin='round' AND round_list_id=$1 AND round<>$2")
        .bind(list)
        .bind(round - 1)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO list_items(origin,round_list_id,round,round_position,entity_id)
         SELECT 'round',$1,$2,u.position,e.id FROM unnest($3::uuid[]) WITH ORDINALITY u(id,position)
         JOIN entities e ON e.id=u.id",
    )
    .bind(list)
    .bind(round)
    .bind(songs.iter().map(|(id, _)| *id).collect::<Vec<_>>())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // The search inside the list, if there is one.
    let ids: Vec<Uuid> = songs.into_iter().map(|(id, _)| id).collect();
    rules.playable(pool, user, libs, f, &ids).await
}

/// The songs of the round that lasts, if it was drawn by these rules.
async fn kept(
    pool: &PgPool,
    list: Uuid,
    rules: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Vec<Uuid>>> {
    sqlx::query_scalar(
        "SELECT ARRAY(SELECT s.entity_id FROM list_items s
                WHERE s.origin='round' AND s.round_list_id=r.id AND s.round=r.round ORDER BY s.round_position)
         FROM lists r WHERE r.origin='saved' AND r.round IS NOT NULL AND r.id=$1
           AND r.round_rules=$2 AND r.until>$3",
    )
    .bind(list)
    .bind(rules)
    .bind(now)
    .fetch_optional(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(days: &[u8]) -> Refreshing {
        Refreshing {
            shares: Shares {
                favorites: 50,
                ..Shares::default()
            },
            days: days.to_vec(),
        }
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn a_missing_round_is_different_from_an_empty_draw() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("rounds").await;
        let list = Uuid::now_v7();
        let now = Utc::now();
        sqlx::query(
            "WITH listener AS (
                INSERT INTO accounts(username,password_hash) VALUES ('listener','x') RETURNING id
             )
             INSERT INTO lists(origin,id,account_id,type,name,shuffle,repeat_mode,queue_music_approximate,
                               updated_at,tags,unlearned,round_rules,until)
             SELECT 'saved',$1,id,'playlist','Daily',false,'off',false,now(),'{}',false,'rules',$2
             FROM listener",
        )
        .bind(list)
        .bind(now + chrono::Duration::days(1))
        .execute(&pool)
        .await?;
        assert_eq!(kept(&pool, list, "rules", now).await?, None);
        sqlx::query("UPDATE lists SET round=1 WHERE origin='saved' AND id=$1")
            .bind(list)
            .execute(&pool)
            .await?;
        assert_eq!(kept(&pool, list, "rules", now).await?, Some(vec![]));
        Ok(())
    }

    #[test]
    fn it_changes_on_its_days() {
        // A Sunday.
        let now: DateTime<Utc> = "2026-12-27T10:00:00Z".parse().unwrap();
        let until = |days: &[u8]| mix(days).until(now).date_naive().to_string();
        assert_eq!(until(&[1]), "2026-12-28");
        assert_eq!(until(&[7]), "2027-01-03");
        assert_eq!(until(&[3, 5]), "2026-12-30");
        assert!(mix(&[1, 7]).valid());
        assert!(!mix(&[]).valid() && !mix(&[0]).valid() && !mix(&[2, 2]).valid());
    }

    #[test]
    fn every_place_goes_to_a_share() {
        assert_eq!(places([50, 0, 50, 0, 0], 5), [3, 0, 2, 0, 0]);
        assert_eq!(places([1, 1, 1, 0, 0], 100), [34, 33, 33, 0, 0]);
        assert_eq!(places([0, 0, 0, 0, 100], 7), [0, 0, 0, 0, 7]);
    }

    #[test]
    fn a_full_artist_waits_for_the_others() {
        let songs: Vec<(Uuid, Option<i64>)> = (1..=5).map(|n| (Uuid::from_u128(n), None)).collect();
        let by = |id: &Uuid| Song::new(&id.to_string(), &["one".to_owned()], None);
        let artists: HashMap<Uuid, Song> = songs.iter().map(|(id, _)| (*id, by(id))).collect();
        let mut drawn = Drawn::default();
        drawn.take(&songs, &artists, 5, PER_ARTIST);
        assert_eq!(drawn.songs.len(), 3);
        drawn.take(&songs, &artists, 1, usize::MAX);
        assert_eq!(drawn.songs.len(), 4);
    }

    #[test]
    fn another_mix_comes_only_when_asked_for() {
        let songs: Vec<(Uuid, Option<i64>)> = (1..=3).map(|n| (Uuid::from_u128(n), None)).collect();
        let titles = ["Alone", "Alone (Extended Mix)", "Alone (extended mix)"];
        let known: HashMap<Uuid, Song> = songs
            .iter()
            .zip(titles)
            .map(|((id, _), title)| (*id, Song::new(title, &["one".to_owned()], None)))
            .collect();
        for (every_mix, wanted) in [(false, 1), (true, 2)] {
            let mut drawn = Drawn {
                every_mix,
                ..Drawn::default()
            };
            drawn.take(&songs, &known, 9, usize::MAX);
            assert_eq!(drawn.songs.len(), wanted);
        }
    }
}
