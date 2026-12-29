//! A song whose title is in another script than the listed one, as "骨バキ" and
//! "Bone Baki". Titles cannot compare them. When most of an album's other songs
//! sit at their own place on the matched release, and the song at this disc and
//! place has this length to 1.5 s, it is that recording. Where the album may be
//! one of several editions, those that offer one must offer the same. It comes
//! before a store's record. Length alone never says so.

use super::{Song, base, mark, recordings, tagged, taken, version};
use crate::metadata::{
    PROVIDER_ORDINAL, checks, evidence, hierarchy, snapshots,
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use heya_metadata_client::{
    Client, Uuid,
    api::{
        Link,
        versions::{Agreement, Rule, SAME_ENTRY_MS, agreement, same_cut, words},
    },
};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// The batch of the choices of this rule, so that they can be taken back.
pub const BATCH: Uuid = Uuid::from_u128(0x01a2_b000_0000_7000_8000_0000_5afe_0002);
const JOB: &str = "translated_titles1";
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A song of an album with the record it has.
pub(super) struct Placed {
    pub song: Song,
    pub record: Option<Uuid>,
}

/// Whether a title holds letters that are not Latin.
fn foreign(title: &str) -> bool {
    title.chars().any(
        |c| matches!(c, '\u{370}'..='\u{1dff}' | '\u{3040}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}'),
    )
}

fn titles(link: &Link) -> impl Iterator<Item = &String> {
    std::iter::once(&link.title).chain(link.titles.values())
}

fn placed<'a>(song: &Song, list: &'a [Link]) -> Option<(Uuid, &'a Link)> {
    let number = song.number?;
    recordings(list).find(|(_, link)| {
        link.medium.unwrap_or(1) == song.disc.unwrap_or(1) && link.position == Some(number)
    })
}

/// Whether a song sits at its own place on the release.
fn sits(one: &Placed, list: &[Link]) -> bool {
    placed(&one.song, list).is_some_and(|(id, link)| {
        let named = one.record == Some(id)
            || titles(link).any(|title| base(title) == base(&one.song.title));
        let length = one.song.duration_ms.zip(link.duration_ms);
        named && length.is_none_or(|(a, b)| same_cut(a, b))
    })
}

/// The songs that are another recording of the release than the one they have,
/// by place, length and an album that agrees.
pub(super) fn translated<'a>(album: &'a [Placed], list: &[Link]) -> Vec<(&'a Placed, Uuid)> {
    // A store's entry says nothing about a MusicBrainz recording, and a release
    // can list both.
    let list: Vec<Link> = list
        .iter()
        .filter(|link| link.relation != "store_track")
        .cloned()
        .collect();
    let list = list.as_slice();
    let seated: Vec<bool> = album.iter().map(|one| sits(one, list)).collect();
    album
        .iter()
        .filter_map(|one| {
            let (id, link) = placed(&one.song, list)?;
            // Places count, not files: one in two scripts is one place, and
            // the other file of this place speaks for it too.
            let mut others = BTreeSet::new();
            let mut beside = BTreeSet::new();
            for (other, seated) in album.iter().zip(&seated) {
                if other.song.id != one.song.id {
                    let place = (other.song.disc.unwrap_or(1), other.song.number);
                    others.insert(place);
                    if *seated {
                        beside.insert(place);
                    }
                }
            }
            let ours = one.song.duration_ms.filter(|ms| *ms > 0)?;
            let theirs = link.duration_ms.filter(|ms| *ms > 0)?;
            let agrees = one.record != Some(id)
                && beside.len() * 2 > others.len()
                && ours.abs_diff(theirs) <= SAME_ENTRY_MS
                && foreign(&one.song.title) != foreign(&link.title)
                && titles(link).all(|title| base(title) != base(&one.song.title))
                && agreement(
                    &one.song.versions(&one.song.title),
                    &one.song.versions(&link.title),
                ) == Agreement::Same;
            agrees.then_some((one, id))
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    state: Option<String>,
    record: Option<Uuid>,
    version: String,
    by_hand: bool,
}

/// The songs of an album, and whether each may be moved.
async fn read(pool: &PgPool, album: Uuid) -> sqlx::Result<Vec<(Placed, bool, String)>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT t.id,m.match_state AS state,m.provider_entity_key AS record,
                coalesce(m.xmin::text,'') AS version,
                m.review_choice_key IS NOT NULL OR m.dismissed_fingerprint IS NOT NULL AS by_hand
         FROM entities t LEFT JOIN entity_metadata m ON m.entity_id=t.id
         WHERE t.parent_id=$1 AND t.kind='track' AND t.available ORDER BY t.id",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    let mut held: BTreeMap<Uuid, Song> = Song::of_album(pool, album)
        .await?
        .into_iter()
        .map(|song| (song.id, song))
        .collect();
    let mut songs = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(song) = held.remove(&row.id) else {
            continue;
        };
        let open = !row.by_hand
            && matches!(
                row.state.as_deref(),
                Some("ready" | "needs_review" | "no_match")
            );
        let record = row.record.filter(|_| row.state.as_deref() == Some("ready"));
        songs.push((Placed { song, record }, open, row.version));
    }
    Ok(songs)
}

/// Whether a record is a store's, so that the release's recording comes first.
async fn store_record(client: &Client, id: Uuid, language: Option<&str>) -> Option<bool> {
    let Ok(heya_metadata_client::Read::Found { value, .. }) =
        client.record(id, language, None).await
    else {
        return None;
    };
    Some(!value.record.ids.contains_key("musicbrainz"))
}

/// The songs of one album that this rule moves, as song and recording. It
/// reads only.
pub(super) async fn found(
    pool: &PgPool,
    client: &Client,
    album: Uuid,
    document: &str,
    release: Option<&str>,
) -> Result<Vec<(Uuid, Uuid)>> {
    let editions = hierarchy::track_list(pool, client, album, document, release).await?;
    let songs = read(pool, album).await?;
    let open: BTreeSet<Uuid> = songs
        .iter()
        .filter(|(_, open, _)| *open)
        .map(|(one, ..)| one.song.id)
        .collect();
    let songs: Vec<Placed> = songs.into_iter().map(|(one, ..)| one).collect();
    // Where the album may be one of several editions, a song moves only when
    // all that offer it a recording offer the same one.
    let mut offered: BTreeMap<Uuid, (&Placed, BTreeSet<Uuid>)> = BTreeMap::new();
    for list in &editions {
        for (one, id) in translated(&songs, list) {
            offered
                .entry(one.song.id)
                .or_insert_with(|| (one, BTreeSet::new()))
                .1
                .insert(id);
        }
    }
    let links: Vec<Link> = editions.concat();
    let mut moves = Vec::new();
    for (one, ids) in offered.into_values() {
        let [id] = ids.into_iter().collect::<Vec<_>>()[..] else {
            continue;
        };
        let song = &one.song;
        if !open.contains(&song.id) {
            continue;
        }
        let language = heya_metadata_client::api::locale(None);
        if let Some(record) = one.record
            && store_record(client, record, language).await != Some(true)
        {
            continue;
        }
        // The record's note can name a version that the list leaves out.
        let Some(read) = version(client, id, language).await else {
            continue;
        };
        let ours = song.versions(&song.title);
        // Never across versions, whatever the album's title says.
        if agreement(&words(&song.title), &words(&read.note)) == Agreement::Other
            || song
                .versions(&read.note)
                .difference(&ours)
                .any(|word| word.rule() != Rule::Prefer)
            || taken(pool, song, id).await?
            || tagged::rejected(pool, &[song.id], &links)
                .await?
                .get(&song.id)
                .is_some_and(|refused| refused.contains(&id))
        {
            continue;
        }
        moves.push((song.id, id));
    }
    Ok(moves)
}

/// Move one song, and keep what it had.
async fn bind(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    song: Uuid,
    id: Uuid,
) -> Result<()> {
    let job = work::Job::find(pool, song).await?;
    let Some(mut wanted) =
        evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref()).await?
    else {
        return Ok(());
    };
    let mut tx = pool.begin().await?;
    crate::http::admin::undo::remember_rule(&mut tx, BATCH, song, id)
        .await
        .map_err(|_| anyhow::anyhow!("could not keep the old match"))?;
    tx.commit().await?;
    wanted.ids.clear();
    snapshots::initial(pool, client, &job, id, &wanted, cache).await?;
    // The undo knows its own choice by this key.
    sqlx::query(
        "UPDATE entity_metadata SET review_choice_key=$2
         WHERE entity_id=$1 AND provider_entity_key=$3",
    )
    .bind(song)
    .bind(format!("rule:{id}"))
    .bind(id)
    .execute(pool)
    .await?;
    mark(pool, song, id, "translated_title").await?;
    tracing::info!(target: "heya::metadata::listed::translated", %song, recording=%id, "matched a song under its title in another script");
    Ok(())
}

/// An album with a song that the rule could move: one that is not matched, or
/// matched to a store's record. A store's record has an ID of the service's
/// own, which is version 7, and a MusicBrainz ID is not.
const MOVABLE: &str = "EXISTS (SELECT FROM entities s
     JOIN entity_metadata m ON m.entity_id=s.id
     WHERE s.parent_id=t.id AND s.kind='track' AND s.available
       AND (m.match_state IN ('needs_review','no_match')
           OR m.match_state='ready' AND substr(m.provider_entity_key::text,15,1)='7'))";

/// An album to look through: its ID, document, tagged release, the state of
/// its songs, which is what the check remembers.
pub(super) type Open = checks::Due<(Uuid, String, Option<String>, String)>;

/// The letters that `foreign` counts, for the database.
const FOREIGN: &str = r"'[\u0370-\u1dff\u3040-\u9fff\uac00-\ud7af]'";

/// Look through the matched albums, each once until it changes. False when
/// some are left for the next run.
pub(super) async fn pass(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    open: &mut Open,
    until: Instant,
) -> Result<bool> {
    if open.stale() {
        let checked = checks::load(pool, JOB).await?;
        // Albums that show another script here come first. The others can
        // hold one in their list alone, so none is left out.
        let sql = format!(
            "SELECT t.id,am.document_key,
                    (SELECT d.value FROM entity_fields d
                         WHERE d.field_type='detail' AND d.entity_id=t.id AND d.key='musicbrainz_release' AND d.ordinal<$1
                         ORDER BY d.ordinal LIMIT 1),
                    (SELECT coalesce(string_agg(m.xmin::text,',' ORDER BY s.id),'')
                         FROM entities s JOIN entity_metadata m ON m.entity_id=s.id
                         WHERE s.parent_id=t.id)
             FROM {ACTIVE_LIBRARIES}
             JOIN entities t ON t.library_id=l.id AND t.kind='album' AND t.available
             JOIN entity_metadata am ON am.entity_id=t.id AND am.match_state='ready'
               AND am.document_key IS NOT NULL
             WHERE l.kind='music' AND {MOVABLE}
             ORDER BY (t.title ~ {FOREIGN}
                 OR EXISTS (SELECT FROM entities s WHERE s.parent_id=t.id AND s.title ~ {FOREIGN})
                 OR EXISTS (SELECT FROM entity_specs ma JOIN entities a ON ma.kind='album' AND a.id=ma.primary_artist_id
                     WHERE ma.id=t.id AND a.title ~ {FOREIGN})) DESC,t.id"
        );
        let albums: Vec<(Uuid, String, Option<String>, Option<String>)> =
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(PROVIDER_ORDINAL)
                .fetch_all(pool)
                .await?;
        open.fill(
            albums
                .into_iter()
                .filter_map(|(album, document, release, songs)| {
                    let seen = checks::stamp((&document, &release, &songs)).to_string();
                    (checked.get(&album).is_none_or(|(old, _)| *old != seen))
                        .then_some((album, document, release, seen))
                }),
        );
    }
    while Instant::now() <= until {
        heya_server_media::http::traffic::give_way().await;
        let Some((album, document, release, seen)) = open.left.pop_front() else {
            break;
        };
        match found(pool, client, album, &document, release.as_deref()).await {
            Ok(moves) => {
                for (song, id) in moves {
                    bind(pool, client, cache, song, id).await?;
                }
                checks::save(pool, JOB, &[(album, seen)], AGE).await?;
            }
            Err(error) if work::away(&error) => return Err(error),
            Err(error) => {
                tracing::debug!(target: "heya::metadata::listed::translated", %error, %album, "could not compare titles")
            }
        }
    }
    Ok(open.left.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{Placed, Song, translated};
    use heya_metadata_client::{Uuid, api::Link};

    fn link(position: i32, title: &str, seconds: i64) -> Link {
        serde_json::from_value(serde_json::json!({
            "relation": "track", "title": title, "medium": 1, "position": position,
            "duration_ms": seconds * 1000, "entity_id": Uuid::from_u128(position as u128),
            "target": {"kind": "recording", "scheme": "musicbrainz", "value": "x"},
            "credits": [], "external_ids": {}, "placements": [],
        }))
        .unwrap()
    }

    fn song(number: i32, title: &str, ms: i64) -> Placed {
        Placed {
            song: Song {
                id: Uuid::from_u128(100 + number as u128),
                album: Uuid::nil(),
                title: title.to_owned(),
                album_title: "BONE BORN BOMB".to_owned(),
                duration_ms: Some(ms),
                disc: Some(1),
                number: Some(number),
            },
            record: None,
        }
    }

    #[test]
    fn an_album_that_holds_both_scripts_joins_each_pair() {
        let list = [
            link(2, "月面着陸計画", 243),
            link(3, "純恋愛のインゴット", 244),
            link(5, "マルボロ", 233),
            link(7, "シーソー", 206),
            link(8, "サクラキミワタシ", 204),
            link(9, "ひゅるりらぱっぱ", 200),
        ];
        let mut album = vec![
            song(2, "月面着陸計画", 242_920),
            song(3, "Pure Love Ingot", 244_187),
            song(3, "純恋愛のインゴット", 244_187),
            song(5, "Marlboro", 233_107),
            song(5, "マルボロ", 233_107),
            song(7, "Seesaw", 205_747),
            song(7, "シーソー", 205_747),
            song(8, "SAKURA KIMI WATASHI", 204_653),
            song(9, "HYURURIRAPAPPA", 200_080),
        ];
        for (at, one) in album.iter_mut().enumerate() {
            one.song.id = Uuid::from_u128(200 + at as u128);
        }
        let moved: Vec<&str> = translated(&album, &list)
            .into_iter()
            .map(|(one, _)| one.song.title.as_str())
            .collect();
        assert_eq!(
            moved,
            [
                "Pure Love Ingot",
                "Marlboro",
                "Seesaw",
                "SAKURA KIMI WATASHI",
                "HYURURIRAPAPPA"
            ]
        );
    }

    #[test]
    fn a_title_in_another_script_is_known_by_its_place_on_the_album() {
        let list = [
            link(1, "Hungry", 200),
            link(2, "Perfect Lady", 210),
            link(3, "骨バキ☆ゆうぐれダイアリー", 163),
            link(4, "この世界に二人だけ (instrumental)", 224),
        ];
        let album = [
            song(1, "Hungry", 200_000),
            song(2, "Perfect Lady", 210_000),
            song(3, "Bone Baki☆Twilight Diary", 163_412),
            song(4, "Just The Two Of Us In This World", 223_963),
        ];
        let moved: Vec<i32> = translated(&album, &list)
            .into_iter()
            .filter_map(|(one, _)| one.song.number)
            .collect();
        assert_eq!(moved, [3]);
        // Without the other songs in their places, length and place say too little.
        assert!(translated(&album[1..], &list[2..]).is_empty());
    }
}
