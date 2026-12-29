//! Says in plain words why an item waits for a person, from what the matching
//! stored about it. An item without such facts keeps its general reason.

use std::collections::HashMap;

use super::*;
use crate::http::say::Say;

/// A sentence in English and as a code.
type Sentence = (String, Say);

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
fn suggestions(group: Option<&str>, kind: &str) -> Option<Sentence> {
    let (code, text) = match group? {
        "clear" => ("suggestion_clear", "One suggestion agrees. Confirm it."),
        "one" => (
            "suggestion_one",
            "There is one suggestion, and not everything about it agrees.",
        ),
        "same_name" if kind == "artist" => (
            "suggestions_same_artist",
            "Several artists have this name. Choose the one whose albums you know.",
        ),
        "same_name" => (
            "suggestions_same_title",
            "Several suggestions have this title.",
        ),
        "several" => (
            "suggestions_other_titles",
            "None of the suggestions has exactly this title.",
        ),
        "none" => (
            "suggestions_none",
            "The search found nothing to choose from.",
        ),
        _ => return None,
    };
    Some((text.to_owned(), Say::plain(code)))
}

fn song(facts: &Facts) -> Option<Sentence> {
    let album = facts.album.as_deref().unwrap_or("its album");
    // Without a name the value is missing, and the client says "its album".
    let about = |code| match &facts.album {
        Some(name) => Say::one(code, "album", name.as_str()),
        None => Say::plain(code),
    };
    if let Some(reason) = &facts.listed {
        return Some(match reason.as_str() {
            "not on the list at this length" => (
                format!("“{album}” is matched, but it lists no song with this title and length."),
                about("song_not_listed"),
            ),
            "several fit" => (
                format!("“{album}” lists several recordings with this title and length."),
                about("song_listed_twice"),
            ),
            "another version" => (
                format!("“{album}” lists it as another version, such as live or instrumental."),
                about("song_other_version"),
            ),
            "refused or taken" => (
                format!(
                    "The recording on “{album}” belongs to another song here, or this song refused it before."
                ),
                about("song_refused_or_taken"),
            ),
            "album not borne out" => (
                format!("Too few songs agree with “{album}” to trust its track list."),
                about("song_album_doubtful"),
            ),
            "suggestions expired" => (
                "The suggestions are too old. Look it up again.".to_owned(),
                Say::plain("suggestions_expired"),
            ),
            "tagged" => (
                "The MusicBrainz ID in the file names a recording that does not agree with it."
                    .to_owned(),
                Say::plain("song_tag_disagrees"),
            ),
            _ => return None,
        });
    }
    Some(match facts.album_state.as_deref()? {
        "queued" | "pending" => (
            format!("Waits until “{album}” had its lookup."),
            about("song_album_queued"),
        ),
        "needs_review" => (
            format!("“{album}” waits for a match too. Settle it first."),
            about("song_album_waits"),
        ),
        "no_match" => (
            format!("No provider knows “{album}”, so its songs stand alone."),
            about("song_album_unknown"),
        ),
        _ => return None,
    })
}

fn album(facts: &Facts) -> Option<Sentence> {
    let (code, text) = match facts.error.as_deref()? {
        "album_tracks_differ" => (
            "album_songs_differ",
            "The album found under this name does not hold these songs.",
        ),
        "store_artist_differs" => (
            "album_store_artist_differs",
            "The store's album is by another artist.",
        ),
        "store_title_differs" => (
            "album_store_title_differs",
            "The store's album has another title.",
        ),
        "binding_conflict" => (
            "album_already_matched",
            "Another album here is already matched to this record.",
        ),
        _ => return None,
    };
    Some((text.to_owned(), Say::plain(code)))
}

fn artist(facts: &Facts, title: &str) -> Option<Sentence> {
    if facts.queued > 0 {
        return Some((
            format!(
                "{} of {} still to be looked up. Their credits can settle this artist.",
                facts.queued,
                count(facts.linked, "song or album is", "songs and albums are"),
            ),
            Say::one("artist_works_queued", "queued", facts.queued).with("count", facts.linked),
        ));
    }
    crate::library::is_joint(title).then(|| {
        (
            "The name holds several artists, and no tag or credit confirms each of them."
                .to_owned(),
            Say::plain("artist_several_names"),
        )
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
    #[expect(clippy::type_complexity, reason = "This query is the only reader of these five columns together.")]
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
            row.reason_say = vec![
                Say::one("album_of_singles", "ours", i64::from(*songs))
                    .with("theirs", i64::from(record)),
            ];
            continue;
        }
        row.reason_text = "No edition of this album has songs of these lengths.".to_owned();
        row.reason_say = vec![Say::plain("no_edition_fits")];
        if let Some(title) = title {
            row.reason_text +=
                &format!(" The closest is “{title}”, {fitting} of {songs} songs fit.");
            row.reason_say.push(
                Say::one("closest_edition", "title", title.as_str())
                    .with("fitting", i64::from(*fitting))
                    .with("count", i64::from(*songs)),
            );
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
         LEFT JOIN entity_fields d ON d.field_type='detail' AND d.entity_id=e.id AND d.key='album_list_reason'
         LEFT JOIN LATERAL (
             SELECT count(*) AS linked,
                    count(*) FILTER (WHERE om.entity_id IS NULL
                        OR om.match_state IN ('queued','pending')) AS queued
             FROM (SELECT id FROM entity_specs WHERE kind='album' AND primary_artist_id=e.id
                   UNION SELECT entity_id FROM item_credits WHERE credit_type='artist' AND artist_id=e.id) own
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
        let (text, say): (Vec<_>, Vec<_>) = why.into_iter().chain(choice).unzip();
        if !text.is_empty() {
            row.reason_text = text.join(" ");
            row.reason_say = say;
        } else if let Some(best) = row.candidates.first() {
            let (against, facts): (Vec<&str>, Vec<Say>) = best
                .why
                .iter()
                .map(String::as_str)
                .zip(best.why_say.iter().map(|fact| fact.say.clone()))
                .filter(|(fact, _)| !fact.ends_with(" is the same."))
                .unzip();
            if !against.is_empty() {
                let artist = best.artist.as_ref();
                row.reason_text = format!(
                    "The best suggestion is “{}”{}. {}",
                    best.title,
                    artist.map_or_else(String::new, |name| format!(" by {name}")),
                    against.join(" ")
                );
                let mut say = Say::one("best_suggestion", "title", best.title.as_str());
                if let Some(name) = artist {
                    say = say.with("artist", name.as_str());
                }
                row.reason_say = std::iter::once(say).chain(facts).collect();
            }
        }
    }
    Ok(())
}
