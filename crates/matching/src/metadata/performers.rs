//! Name the performers of songs on compilations whose files say only "Various
//! Artists". The record that the song is matched to credits them. Such a credit
//! keeps the ID of its record: it goes when the song gets another match, and it
//! is no evidence for the match that it came from.
use super::{
    checks::{self, stamp},
    evidence,
};
use crate::library::{Artists, Performed, Performer, perform};
use anyhow::Result;
use futures_util::future::join_all;
use heya_metadata_client::{Client, Error, Uuid, api::LinkQuery};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

const REST: Duration = Duration::from_secs(600);
/// The rest after a round that got on, but not for every song.
const RETRY: Duration = Duration::from_secs(60);
/// Songs written at once. The client gathers their reads into one request.
const BATCH: usize = 32;
const PATIENCE: Duration = Duration::from_secs(20);
/// Batches in a row without any answer that end a round.
const SILENT: usize = 3;
/// When a song that got no performer is looked at again, as the service may not
/// have had its record yet. A new match or tag brings it back at once.
const AGAIN: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const JOB: &str = "performers:1";

#[derive(sqlx::FromRow)]
struct Song {
    id: Uuid,
    library_id: Uuid,
    /// The record that the song is matched to.
    record: Option<Uuid>,
    names: Vec<String>,
    mbids: Vec<Option<Uuid>>,
}

impl Song {
    fn tagged(&self) -> Vec<Performer> {
        let named = self.names.iter().zip(&self.mbids);
        named
            .filter(|(name, _)| somebody(name))
            .map(|(name, mbid)| Performer {
                name: name.trim().to_owned(),
                mbid: *mbid,
                record: None,
            })
            .collect()
    }

    fn state(&self) -> String {
        stamp((self.record, &self.names, &self.mbids)).to_string()
    }
}

/// Not "Various Artists", nor a stand-in of MusicBrainz such as "[unknown]".
fn somebody(name: &str) -> bool {
    !name.trim().is_empty() && !name.trim().starts_with('[') && !evidence::everyone(name)
}

pub(super) async fn run(pool: &PgPool, client: &Client) {
    loop {
        let rest = match round(pool, client).await {
            Ok((named, unanswered)) => {
                if named + unanswered > 0 {
                    tracing::info!(target: "heya::metadata::performers", named, unanswered, "named the performers of songs");
                }
                if named > 0 && unanswered > 0 {
                    RETRY
                } else {
                    REST
                }
            }
            Err(error) => {
                tracing::warn!(target: "heya::metadata::performers", %error, "could not name the performers of songs");
                REST
            }
        };
        tokio::time::sleep(rest).await;
    }
}

/// Gives how many songs were named, and for how many the service did not answer.
async fn round(pool: &PgPool, client: &Client) -> Result<(usize, usize)> {
    // Only one server process does this at a time.
    let lock = PgAdvisoryLock::new("heya:metadata:performers");
    let Some(_guard) = lock.try_acquire(pool.acquire().await?).await?.left() else {
        return Ok((0, 0));
    };
    let names: Vec<String> = evidence::EVERYONE
        .iter()
        .map(|n| n.to_lowercase())
        .collect();
    let songs: Vec<Song> = sqlx::query_as(
        "SELECT t.id,t.library_id,m.record,tag.names,tag.mbids
         FROM entities a
         JOIN libraries l ON l.id=a.library_id AND l.kind='music' AND l.removed_at IS NULL
         JOIN entities b ON b.parent_id=a.id AND b.kind='album' AND b.available
         JOIN entities t ON t.parent_id=b.id AND t.kind='track' AND t.available
         LEFT JOIN LATERAL (
             SELECT provider_entity_key AS record FROM entity_metadata
             WHERE entity_id=t.id AND match_state='ready'
         ) m ON true
         CROSS JOIN LATERAL (
             SELECT coalesce(array_agg(c.name ORDER BY c.ordinal),'{}') AS names,
                    coalesce(array_agg(c.musicbrainz_key ORDER BY c.ordinal),'{}') AS mbids
             FROM music_contributors c WHERE c.entity_id=t.id AND c.source='local'
               AND c.label IN ('artist','artists')
         ) tag
         WHERE a.kind='artist' AND a.available AND lower(btrim(a.title))=ANY($1)
           AND NOT EXISTS (SELECT FROM item_credits c WHERE c.credit_type='artist' AND c.entity_id=t.id
               AND c.role='performer' AND (c.record IS NULL OR c.record=m.record))
         ORDER BY t.library_id,b.id,t.id",
    )
    .bind(names)
    .fetch_all(pool)
    .await?;
    let checked = checks::load(pool, JOB).await?;
    let mut due: BTreeMap<Uuid, Vec<Song>> = BTreeMap::new();
    for song in songs {
        if checked
            .get(&song.id)
            .is_none_or(|(state, _)| *state != song.state())
        {
            due.entry(song.library_id).or_default().push(song);
        }
    }
    let (mut named, mut unanswered, mut silent) = (0, 0, 0);
    for (library, songs) in due {
        let mut artists = Artists::load(pool, library).await?;
        for batch in songs.chunks(BATCH) {
            // A slow or failed answer leaves out its own song only.
            let asked = batch
                .iter()
                .map(|song| tokio::time::timeout(PATIENCE, performed(client, song)));
            let answers = join_all(asked).await;
            let found: Vec<Performed> = answers.into_iter().flatten().flatten().collect();
            unanswered += batch.len() - found.len();
            silent = if found.is_empty() { silent + 1 } else { 0 };
            if silent == SILENT {
                return Ok((named, unanswered));
            }
            let states: HashMap<Uuid, String> =
                batch.iter().map(|song| (song.id, song.state())).collect();
            let mut tx = pool.begin().await?;
            let written = perform(&mut tx, &mut artists, &found).await;
            let left = match written {
                Ok(left) => left,
                Err(error) => {
                    // Artists made in the transaction are gone with it.
                    tx.rollback().await?;
                    return Err(error);
                }
            };
            tx.commit().await?;
            let without: Vec<_> = found
                .iter()
                .filter(|song| song.performers.is_empty() || left.contains(&song.song))
                .filter_map(|song| Some((song.song, states.get(&song.song)?.clone())))
                .collect();
            checks::save(pool, JOB, &without, AGAIN).await?;
            named += found.len() - without.len();
        }
    }
    Ok((named, unanswered))
}

/// Whom the tags name, else whom the record credits.
async fn performed(client: &Client, song: &Song) -> Result<Performed, Error> {
    let tagged = song.tagged();
    let (source, performers) = match song.record {
        Some(record) if tagged.is_empty() => (Some(record), credited(client, record).await?),
        _ => (None, tagged),
    };
    Ok(Performed {
        song: song.id,
        source,
        performers,
    })
}

async fn credited(client: &Client, record: Uuid) -> Result<Vec<Performer>, Error> {
    let query = LinkQuery {
        relation: Some("artist_credit".into()),
        ..Default::default()
    };
    let links = match client.links(record, &query).await {
        Ok(page) => page.links,
        Err(Error::Service {
            status: 404 | 410, ..
        }) => Vec::new(),
        Err(error) => return Err(error),
    };
    let credited = links.into_iter().map(|link| Performer {
        name: link.title.trim().to_owned(),
        mbid: link
            .target
            .filter(|target| target.scheme == "musicbrainz")
            .and_then(|target| evidence::tag_mbid(&target.value)),
        record: link.entity_id.filter(|id| !id.is_nil()),
    });
    Ok(credited.filter(|one| somebody(&one.name)).collect())
}
