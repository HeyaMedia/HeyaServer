//! Says in plain words why an item waits for a person, from what the matching
//! stored about it. An item without such facts keeps its general reason.

use std::collections::HashMap;

use super::*;

#[derive(sqlx::FromRow)]
struct Facts {
    id: Uuid,
    kind: String,
    /// Why the album's track list did not settle a song.
    listed: Option<String>,
    album: Option<String>,
    album_state: Option<String>,
    error: Option<String>,
    /// Songs and albums of an artist, and how many still wait for a lookup.
    linked: i64,
    queued: i64,
}

fn count(n: i64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// What the candidates say, by the group that the review list sorts them in.
fn suggestions(group: Option<&str>, kind: &str) -> Option<&'static str> {
    Some(match group? {
        "clear" => "One suggestion agrees. Confirm it.",
        "one" => "There is one suggestion, and not everything about it agrees.",
        "same_name" if kind == "artist" => {
            "Several artists have this name. Choose the one whose albums you know."
        }
        "same_name" => "Several suggestions have this title.",
        "several" => "None of the suggestions has exactly this title.",
        "none" => "The search found nothing to choose from.",
        _ => return None,
    })
}

fn song(facts: &Facts) -> Option<String> {
    let album = facts.album.as_deref().unwrap_or("its album");
    if let Some(reason) = &facts.listed {
        return Some(match reason.as_str() {
            "not on the list at this length" => {
                format!("“{album}” is matched, but it lists no song with this title and length.")
            }
            "several fit" => {
                format!("“{album}” lists several recordings with this title and length.")
            }
            "another version" => {
                format!("“{album}” lists it as another version, such as live or instrumental.")
            }
            "refused or taken" => format!(
                "The recording on “{album}” belongs to another song here, or this song refused it before."
            ),
            "album not borne out" => {
                format!("Too few songs agree with “{album}” to trust its track list.")
            }
            "suggestions expired" => "The suggestions are too old. Look it up again.".to_owned(),
            "tagged" => {
                "The MusicBrainz ID in the file names a recording that does not agree with it."
                    .to_owned()
            }
            _ => return None,
        });
    }
    match facts.album_state.as_deref() {
        Some("queued" | "pending") => Some(format!("Waits until “{album}” had its lookup.")),
        Some("needs_review") => Some(format!("“{album}” waits for a match too. Settle it first.")),
        Some("no_match") => Some(format!(
            "No provider knows “{album}”, so its songs stand alone."
        )),
        _ => None,
    }
}

fn album(facts: &Facts) -> Option<String> {
    Some(
        match facts.error.as_deref()? {
            "album_tracks_differ" => "The album found under this name does not hold these songs.",
            "store_artist_differs" => "The store's album is by another artist.",
            "store_title_differs" => "The store's album has another title.",
            "binding_conflict" => "Another album here is already matched to this record.",
            _ => return None,
        }
        .to_owned(),
    )
}

fn artist(facts: &Facts, title: &str) -> Option<String> {
    if facts.queued > 0 {
        return Some(format!(
            "{} of {} still to be looked up. Their credits can settle this artist.",
            facts.queued,
            count(facts.linked, "song or album is", "songs and albums are"),
        ));
    }
    crate::library::is_joint(title).then(|| {
        "The name holds several artists, and no tag or credit confirms each of them.".to_owned()
    })
}

/// Say which edition comes closest to a matched album that fits none.
async fn editions(pool: &PgPool, rows: &mut [ReviewRow]) -> Result<()> {
    let ids: Vec<Uuid> = rows
        .iter()
        .filter(|row| row.reason == "no_edition_fits")
        .map(|row| row.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let found: Vec<(Uuid, Option<String>, i32, i32, Option<i32>)> = sqlx::query_as(
        "SELECT album_id,record_title,fitting,songs,record_songs FROM album_editions WHERE album_id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let Some((_, title, fitting, songs, record)) = found.iter().find(|(id, ..)| *id == row.id)
        else {
            continue;
        };
        if let Some(record) = record.filter(|record| record < songs) {
            row.reason_text = format!(
                "{songs} songs here, {record} on the record: probably several singles in one album."
            );
            continue;
        }
        row.reason_text = "No edition of this album has songs of these lengths.".to_owned();
        if let Some(title) = title {
            row.reason_text +=
                &format!(" The closest is “{title}”, {fitting} of {songs} songs fit.");
        }
    }
    Ok(())
}

/// Replace the general reason of these rows where the stored facts say more.
pub(super) async fn explain(pool: &PgPool, rows: &mut [ReviewRow]) -> Result<()> {
    editions(pool, rows).await?;
    let ids: Vec<Uuid> = rows
        .iter()
        .filter(|row| matches!(row.state.as_deref(), Some("needs_selection" | "no_match")))
        .map(|row| row.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let facts: Vec<Facts> = sqlx::query_as(
        "SELECT e.id,e.kind,m.last_error AS error,p.display_title AS album,
                pm.match_state AS album_state,d.value AS listed,
                coalesce(o.linked,0) AS linked,coalesce(o.queued,0) AS queued
         FROM entities e JOIN entity_metadata m ON m.entity_id=e.id
         LEFT JOIN entities p ON p.id=e.parent_id AND e.kind='track'
         LEFT JOIN entity_metadata pm ON pm.entity_id=p.id
         LEFT JOIN entities_details d ON d.entity_id=e.id AND d.key='album_list_reason'
         LEFT JOIN LATERAL (
             SELECT count(*) AS linked,
                    count(*) FILTER (WHERE om.entity_id IS NULL
                        OR om.match_state IN ('queued','pending')) AS queued
             FROM (SELECT id FROM music_albums WHERE primary_artist_id=e.id
                   UNION SELECT entity_id FROM music_credits WHERE artist_id=e.id) own
             LEFT JOIN entity_metadata om ON om.entity_id=own.id
         ) o ON e.kind='artist'
         WHERE e.id=ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let facts: HashMap<Uuid, Facts> = facts.into_iter().map(|row| (row.id, row)).collect();
    for row in rows {
        let Some(facts) = facts.get(&row.id) else {
            continue;
        };
        let why = match facts.kind.as_str() {
            "track" => song(facts),
            "album" => album(facts),
            "artist" => artist(facts, &row.title),
            _ => None,
        };
        let choice = suggestions(row.group.as_deref(), &facts.kind);
        let text: Vec<String> = why.into_iter().chain(choice.map(str::to_owned)).collect();
        if !text.is_empty() {
            row.reason_text = text.join(" ");
        } else if let Some(best) = row.candidates.first() {
            let against: Vec<&str> = best
                .why
                .iter()
                .map(String::as_str)
                .filter(|fact| !fact.ends_with(" is the same."))
                .collect();
            if !against.is_empty() {
                let artist = best.artist.as_ref();
                row.reason_text = format!(
                    "The best suggestion is “{}”{}. {}",
                    best.title,
                    artist.map_or_else(String::new, |name| format!(" by {name}")),
                    against.join(" ")
                );
            }
        }
    }
    Ok(())
}
