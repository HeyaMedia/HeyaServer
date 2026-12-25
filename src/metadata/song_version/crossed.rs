//! Two songs on one recording of which one names a version that the other side
//! does not, as a studio song on the concert's recording. A tag can carry that
//! ID, and a release without lengths lets it stand. A version named on one side
//! only is another recording, unless both lengths are known and agree.

use super::{letters, parts, takes};
use crate::metadata::{
    checks, evidence, hierarchy, listed, snapshots,
    work::{self, ACTIVE_LIBRARIES},
};
use anyhow::Result;
use heya_metadata_client::{
    Client, Read, Uuid,
    api::{
        Detail, Link, LinkQuery,
        versions::{Agreement, Word, agreement, same_cut, words},
    },
};
use sqlx::PgPool;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

/// The batch of the choices of this rule, so that they can be taken back.
const BATCH: Uuid = Uuid::from_u128(0x01a2_b000_0000_7000_8000_0000_5afe_0003);
const JOB: &str = "crossed_versions1";
const AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// What a file and its record say about the version. A word of the album's
/// title excuses a record that says it, unless a song there says it itself: an
/// album "Live Edition" can hold the studio songs beside the concert's. Only
/// "live" also speaks for a bare file, as on a concert album.
pub(super) fn sides(
    title: &str,
    album: &str,
    songs: &[String],
    record: &BTreeSet<Word>,
) -> (BTreeSet<Word>, BTreeSet<Word>) {
    let mut file = words(title);
    let mut shared = words(album);
    shared.retain(|word| !songs.iter().any(|song| words(song).contains(word)));
    if shared.contains(&Word::Live) {
        file.insert(Word::Live);
    }
    let mut record = record.clone();
    record.retain(|word| file.contains(word) || !shared.contains(word));
    (file, record)
}

/// Whether a record is of another version than the file.
pub(super) fn crossed(
    file: &BTreeSet<Word>,
    record: &BTreeSet<Word>,
    ours_ms: i64,
    record_ms: Option<i64>,
) -> bool {
    agreement(file, record) == Agreement::Other
        && !record_ms.is_some_and(|ms| same_cut(ours_ms, ms))
}

/// One song that the rule takes off its recording.
pub(super) struct Apart {
    pub song: Uuid,
    pub title: String,
    pub duration_ms: i64,
    pub old: Uuid,
    pub old_name: String,
    pub old_ms: Option<i64>,
    /// The recording of the artist that has the file's title, version and
    /// length, when there is one such take.
    pub new: Option<(Uuid, String, i64)>,
}

fn name(title: &str, note: &str, ms: Option<i64>) -> String {
    let seconds = ms.map_or_else(|| "?".to_owned(), |ms| (ms / 1000).to_string());
    format!("{title} [{note}] {seconds} s")
}

/// Whether the matched album's own list holds the recording at the song's own
/// place with the file's length. The list is then better evidence than a title
/// that says nothing.
async fn at_its_place(
    pool: &PgPool,
    client: &Client,
    album: Uuid,
    song: Uuid,
    recording: Uuid,
    ours_ms: i64,
) -> Result<bool> {
    let place: Option<(Option<i32>, i32)> = sqlx::query_as(
        "SELECT disc_number,track_number FROM music_tracks
         WHERE id=$1 AND track_number IS NOT NULL",
    )
    .bind(song)
    .fetch_optional(pool)
    .await?;
    let Some((disc, number)) = place else {
        return Ok(false);
    };
    let editions = editions(pool, client, album).await?;
    Ok(editions.iter().any(|list| {
        listed::recordings(list).any(|(id, link)| {
            id == recording
                && link.medium.unwrap_or(1) == disc.unwrap_or(1)
                && link.position == Some(number)
                && link.duration_ms.is_some_and(|ms| same_cut(ours_ms, ms))
        })
    }))
}

/// Plain words of a title or note, with every kind of hyphen as a space.
fn plain_words(text: &str) -> String {
    let spaced: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    format!(
        " {} ",
        spaced.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

/// Whether a release is a DJ's mix, by its title.
fn dj_release(album: &str) -> bool {
    let album = plain_words(album);
    [" dj mix ", " mixed by ", " continuous mix "]
        .iter()
        .any(|mark| album.contains(mark))
}

/// Whether an album is a concert or a broadcast, by its title or its type. A
/// song named like the album, as on the single "Live Forever", says nothing.
fn live_album(album: &str, release_type: &str, songs: &[String]) -> bool {
    let named = album.to_lowercase();
    if songs
        .iter()
        .any(|song| song.to_lowercase().contains(&named))
    {
        return false;
    }
    let plain = plain_words(album);
    let dated = plain.split(' ').collect::<Vec<_>>().windows(3).any(|w| {
        let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
        digits(w[0], 4) && digits(w[1], 2) && digits(w[2], 2)
            || digits(w[0], 2) && digits(w[1], 2) && digits(w[2], 4)
    });
    dated
        || release_type.eq_ignore_ascii_case("live")
        || words(album).contains(&Word::Live)
        || [" broadcast ", " bootleg "]
            .iter()
            .any(|mark| plain.contains(mark))
}

/// Whether a list of the album has this title under two recordings, so that
/// the album holds two takes of it, as a studio and a concert one.
fn two_takes(editions: &[Vec<Link>], title: &str) -> bool {
    let stem = letters(parts(title).0);
    editions.iter().any(|list| {
        listed::recordings(list)
            .filter(|(_, link)| letters(parts(&link.title).0) == stem)
            .map(|(id, _)| id)
            .collect::<BTreeSet<_>>()
            .len()
            > 1
    })
}

/// Whether the album's own lists say what the file's title leaves out: they
/// call this recording live and know no second take of the title.
fn listed_as_live(editions: &[Vec<Link>], title: &str, recording: Uuid) -> bool {
    !two_takes(editions, title)
        && editions.iter().any(|list| {
            listed::recordings(list)
                .any(|(id, link)| id == recording && words(&link.title).contains(&Word::Live))
        })
}

/// The track lists of a matched album.
async fn editions(pool: &PgPool, client: &Client, album: Uuid) -> Result<Vec<Vec<Link>>> {
    let list: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT am.document_key,
                (SELECT d.value FROM entities_details d WHERE d.entity_id=am.entity_id
                     AND d.key='musicbrainz_release' ORDER BY d.ordinal LIMIT 1)
         FROM entity_metadata am
         WHERE am.entity_id=$1 AND am.match_state='ready' AND am.document_key IS NOT NULL",
    )
    .bind(album)
    .fetch_optional(pool)
    .await?;
    let Some((document, release)) = list else {
        return Ok(Vec::new());
    };
    hierarchy::track_list(pool, client, album, &document, release.as_deref()).await
}

/// The track lists of every release of the album's record. The release the
/// album is matched to can be the concert's alone, where another lists both.
async fn every_list(pool: &PgPool, client: &Client, album: Uuid) -> Result<Vec<Vec<Link>>> {
    let record: Option<Uuid> = sqlx::query_scalar(
        "SELECT provider_entity_key FROM entity_metadata
         WHERE entity_id=$1 AND match_state='ready' AND provider_entity_key IS NOT NULL",
    )
    .bind(album)
    .fetch_optional(pool)
    .await?;
    let Some(record) = record else {
        return Ok(Vec::new());
    };
    let of = |relation: &str| LinkQuery {
        relation: Some(relation.into()),
        limit: Some(100),
        ..Default::default()
    };
    let releases = client.links(record, &of("release")).await?.links;
    let mut lists = Vec::new();
    for release in releases.iter().filter_map(|link| link.entity_id).take(16) {
        lists.push(client.links(release, &of("track")).await?.links);
    }
    Ok(lists)
}

/// The songs on a shared recording that are of another version. It reads only.
pub(super) async fn found(pool: &PgPool, client: &Client, recording: Uuid) -> Result<Vec<Apart>> {
    let songs: Vec<(Uuid, String, i64, Uuid, String, bool)> = sqlx::query_as(
        "SELECT t.id,t.title,t.duration_ms::bigint,t.parent_id,al.title,
                m.review_choice_key IS NOT NULL OR m.dismissed_fingerprint IS NOT NULL
                    OR EXISTS (SELECT FROM entity_files x
                        JOIN library_files_details d ON d.file_id=x.file_id AND d.key='assigned'
                        WHERE x.entity_id=t.id)
         FROM entity_metadata m JOIN entities t ON t.id=m.entity_id
         JOIN entities al ON al.id=t.parent_id
         WHERE m.provider_entity_key=$1 AND m.match_state='ready'
           AND t.kind='track' AND t.available AND t.duration_ms>0",
    )
    .bind(recording)
    .fetch_all(pool)
    .await?;
    if songs.len() < 2 {
        return Ok(Vec::new());
    }
    let Read::Found { value, .. } = client.record(recording, None, None).await? else {
        return Ok(Vec::new());
    };
    let Detail::Recording(record) = &value.record.detail else {
        return Ok(Vec::new());
    };
    let note = record.disambiguation.clone().unwrap_or_default();
    let held_title = format!("{} ({note})", value.record.title);
    let held = words(&held_title);
    let held_ms = record.duration_ms.filter(|ms| *ms > 0);
    let mut apart = Vec::new();
    for (song, title, duration_ms, album, album_title, by_hand) in songs {
        let beside: Vec<String> =
            sqlx::query_scalar("SELECT title FROM entities WHERE parent_id=$1 AND available")
                .bind(album)
                .fetch_all(pool)
                .await?;
        let release_type: String = sqlx::query_scalar(
            "SELECT coalesce((SELECT release_type FROM music_albums WHERE id=$1),'')",
        )
        .bind(album)
        .fetch_one(pool)
        .await?;
        let (ours, theirs) = sides(&title, &album_title, &beside, &held);
        if by_hand
            || !crossed(&ours, &theirs, duration_ms, held_ms)
            || at_its_place(pool, client, album, song, recording, duration_ms).await?
        {
            continue;
        }
        let stem = parts(&title).0;
        if words(&held_title).contains(&Word::Live)
            && !ours.contains(&Word::Live)
            && listed_as_live(&editions(pool, client, album).await?, &title, recording)
        {
            continue;
        }
        let versions = client.versions(recording, &title, stem).await?;
        let fitting = versions
            .recordings
            .iter()
            .filter(|one| one.id != recording)
            .filter(|one| one.length_ms.is_some_and(|ms| same_cut(duration_ms, ms)))
            .filter(|one| letters(parts(&one.title).0) == letters(stem))
            // A take out of a DJ's mix is for a file from such a mix.
            .filter(|one| {
                let note = one.disambiguation.as_deref().unwrap_or_default();
                dj_release(&album_title) || !plain_words(note).contains(" dj mix ")
            })
            .filter(|one| {
                let note = one.disambiguation.as_deref().unwrap_or_default();
                agreement(&ours, &words(&format!("{} ({note})", one.title))) == Agreement::Same
            })
            .collect();
        let new = match takes::joined(fitting).as_slice() {
            [take] => take
                .iter()
                .find(|one| takes::on_album(one, &album_title))
                .or_else(|| take.first())
                .map(|one| {
                    let note = one.disambiguation.as_deref().unwrap_or_default();
                    let ms = one.length_ms.unwrap_or_default();
                    (one.id, name(&one.title, note, Some(ms)), ms)
                }),
            _ => None,
        };
        // On a concert's album, length alone gives no studio recording.
        let new = match new {
            Some((id, name, ms))
                if live_album(&album_title, &release_type, &beside)
                    && !words(&name).contains(&Word::Live)
                    && !two_takes(&every_list(pool, client, album).await?, &title)
                    && !at_its_place(pool, client, album, song, id, duration_ms).await? =>
            {
                None
            }
            new => new,
        };
        apart.push(Apart {
            song,
            title,
            duration_ms,
            old: recording,
            old_name: name(&value.record.title, &note, held_ms),
            old_ms: held_ms,
            new,
        });
    }
    Ok(apart)
}

/// The recordings that several songs have, of which the titles or the albums
/// do not all say the same about the version. Only those can hold a pair.
async fn shared(pool: &PgPool) -> sqlx::Result<Vec<Shared>> {
    let sql = format!(
        "SELECT recording,title,album,version,id FROM (
             SELECT m.provider_entity_key AS recording,t.id,t.title,al.title AS album,
                    m.xmin::text AS version,
                    count(*) OVER (PARTITION BY m.provider_entity_key) AS songs
             FROM {ACTIVE_LIBRARIES}
             JOIN entities t ON t.library_id=l.id AND t.kind='track' AND t.available
             JOIN entity_metadata m ON m.entity_id=t.id AND m.match_state='ready'
               AND m.provider_entity_key IS NOT NULL
             JOIN entities al ON al.id=t.parent_id
             WHERE l.kind='music') s
         WHERE songs>1 ORDER BY recording,id"
    );
    let rows: Vec<(Uuid, String, String, String, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    // Reading the words of so many titles takes seconds, in which a thread of
    // the server would answer no one.
    let shared = tokio::task::spawn_blocking(move || {
        rows.chunk_by(|a, b| a.0 == b.0)
            .filter(|songs| {
                let said =
                    |song: &(Uuid, String, String, String, Uuid)| (words(&song.1), words(&song.2));
                let first = said(&songs[0]);
                songs[1..].iter().any(|song| {
                    (&song.1, &song.2) != (&songs[0].1, &songs[0].2) && said(song) != first
                })
            })
            .map(|songs| {
                let versions: Vec<&str> = songs.iter().map(|song| song.3.as_str()).collect();
                Shared {
                    recording: songs[0].0,
                    first: songs[0].4,
                    songs: versions.join(","),
                }
            })
            .collect()
    });
    shared
        .await
        .map_err(|error| sqlx::Error::Io(std::io::Error::other(error)))
}

/// A recording that several songs have. The check of it is kept under its
/// first song: a check's key must be an item of this server.
struct Shared {
    recording: Uuid,
    first: Uuid,
    /// The state of its songs.
    songs: String,
}

/// Shared recordings to look through, each with its first song and the state of
/// its songs.
pub(crate) type Open = checks::Due<(Uuid, Uuid, String)>;

/// Move the songs to their own version, each shared recording once until it
/// changes. False when some are left for the next run.
pub(crate) async fn pass(
    pool: &PgPool,
    client: &Client,
    cache: &mut hierarchy::EditionCache,
    open: &mut Open,
    until: Instant,
) -> Result<bool> {
    if open.stale() {
        let checked = checks::load(pool, JOB).await?;
        open.fill(shared(pool).await?.into_iter().filter_map(|one| {
            let seen = checks::stamp((one.recording, &one.songs)).to_string();
            (checked.get(&one.first).is_none_or(|(old, _)| *old != seen)).then_some((
                one.recording,
                one.first,
                seen,
            ))
        }));
    }
    while Instant::now() <= until {
        crate::http::give_way().await;
        let Some((recording, first, seen)) = open.left.pop_front() else {
            break;
        };
        let apart = match found(pool, client, recording).await {
            Ok(apart) => apart,
            Err(error) if work::away(&error) => return Err(error),
            Err(error) => {
                tracing::debug!(%error, %recording, "could not compare versions");
                continue;
            }
        };
        for one in apart {
            let Some((new, ..)) = one.new else {
                sqlx::query(
                    "INSERT INTO entities_details(entity_id,key,ordinal,value)
                     VALUES($1,'match_note',0,'version_differs') ON CONFLICT DO NOTHING",
                )
                .bind(one.song)
                .execute(pool)
                .await?;
                continue;
            };
            let job = work::Job::find(pool, one.song).await?;
            let Some(mut wanted) =
                evidence::load(&mut *pool.acquire().await?, job.id, job.language.as_deref())
                    .await?
            else {
                continue;
            };
            let mut tx = pool.begin().await?;
            crate::http::remember_undo(&mut tx, BATCH, None, one.song, new)
                .await
                .map_err(|_| anyhow::anyhow!("could not keep the old match"))?;
            tx.commit().await?;
            // The tag named the other version, so it is no claim.
            wanted.ids.clear();
            snapshots::initial(pool, client, &job, new, &wanted, cache).await?;
            sqlx::query(
                "UPDATE entity_metadata SET review_choice_key=$2
                 WHERE entity_id=$1 AND provider_entity_key=$3",
            )
            .bind(one.song)
            .bind(format!("select:{new}"))
            .bind(new)
            .execute(pool)
            .await?;
            tracing::info!(song=%one.song, recording=%new, "moved a song to the version of its file");
        }
        checks::save(pool, JOB, &[(first, seen)], AGE).await?;
    }
    Ok(open.left.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{crossed, dj_release, live_album, sides};
    use heya_metadata_client::api::versions::words;

    fn taken(title: &str, album: &str, songs: &[&str], record: &str, ms: Option<i64>) -> bool {
        let songs: Vec<String> = songs.iter().map(|song| (*song).to_owned()).collect();
        let (file, record) = sides(title, album, &songs, &words(record));
        crossed(&file, &record, 224_000, ms)
    }

    #[test]
    fn a_concert_or_a_mix_says_so_in_its_title() {
        let song = ["Prosthetic Head".to_owned()];
        assert!(live_album("Green Day - Wroq Fm Broadcast 1998", "", &song));
        assert!(live_album("The Fillmore 1970-02-13", "", &song));
        assert!(!live_album(
            "Live Forever",
            "Single",
            &["Live Forever".to_owned()]
        ));
        assert!(!live_album("Nimrod", "Album", &song));
        assert!(dj_release("Anjunabeats 7 (Mixed by Above & Beyond)"));
        assert!(!dj_release("Every Little Beat"));
    }

    #[test]
    fn a_studio_song_does_not_keep_the_concerts_recording() {
        let album = "15 - Live Edition";
        let both = ["晩餐歌", "Bansanka - Live"];
        let concert = "晩餐歌 (live, 2026-02-11)";
        assert!(taken("晩餐歌", album, &both, concert, None));
        assert!(!taken("Bansanka - Live", album, &both, concert, None));
        // On a concert album whose songs do not say so, the album speaks.
        assert!(!taken("晩餐歌", album, &["晩餐歌"], concert, None));
        // A compilation's name accuses no song, and excuses its records.
        assert!(!taken("Song", "Club Sounds", &["Song"], "Song", None));
        assert!(!taken(
            "Song",
            "The Remixes",
            &["Song"],
            "Song (X remix)",
            None
        ));
        // One tag without the word, the same length to the second.
        assert!(!taken("Suits", "A", &[], "Suits (live)", Some(224_400)));
        assert!(taken("Habit (live)", "A", &[], "Habit", Some(196_000)));
    }
}
