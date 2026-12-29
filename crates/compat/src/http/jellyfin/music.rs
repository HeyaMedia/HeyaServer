//! Songs, albums and artists for the apps that play music. They come from the
//! queries that the Subsonic API uses too.

use std::collections::HashMap;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    SWITCH, address,
    answer::{Answer, Refusal, id, time},
    item::{self, Item, Named, json, picture_tag, ticks},
    lists::{self, Names, named, page, parts, window},
    media::MediaSource,
    params::Params,
    session::Caller,
    stream::{Opened, send},
};
use crate::http::{
    apps::music::{self, Album, Song},
    client,
    playback::{self, WholeSong},
    sonic,
};

/// Heya's kinds of music.
pub(super) const KINDS: [&str; 3] = ["artist", "album", "track"];

/// What only songs and albums have.
#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Music {
    album: Option<String>,
    album_id: Option<String>,
    album_artist: Option<String>,
    album_artists: Vec<Named>,
    artists: Vec<String>,
    artist_items: Vec<Named>,
    album_primary_image_tag: Option<String>,
    normalization_gain: Option<f32>,
    album_normalization_gain: Option<f32>,
}

fn link((own, name): &(Uuid, String)) -> Named {
    Named {
        name: name.clone(),
        id: id(*own),
    }
}

/// Which of Heya's kinds a title has, when the account can open it.
pub(super) async fn kind_of(
    pool: &PgPool,
    caller: &Caller,
    title: Uuid,
) -> Answer<Option<&'static str>> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM entities WHERE id=$1 AND available AND library_id=ANY($2)",
    )
    .bind(title)
    .bind(&caller.rights.libraries)
    .fetch_optional(pool)
    .await?;
    Ok(found.and_then(|kind| KINDS.into_iter().find(|known| *known == kind)))
}

/// Add what songs, albums and artists have more than other titles.
pub(super) async fn complete(
    pool: &PgPool,
    caller: &Caller,
    codes: &address::Pictures,
    items: &mut [Item],
) -> Answer<()> {
    let of = |kind: &str| -> Vec<Uuid> {
        items
            .iter()
            .filter(|item| item.kind == kind)
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect()
    };
    let (songs, albums, artists) = (of("Audio"), of("MusicAlbum"), of("MusicArtist"));
    if songs.is_empty() && albums.is_empty() && artists.is_empty() {
        return Ok(());
    }
    let (songs, albums, artists) = tokio::try_join!(
        music::songs(pool, &caller.rights, &songs),
        music::albums(pool, &caller.rights, &albums),
        music::artists(pool, &caller.rights, &artists),
    )?;
    let mut shown: Vec<Uuid> = songs.iter().map(|song| song.album_id).collect();
    shown.sort_unstable();
    shown.dedup();
    let covers: HashMap<Uuid, String> = client::artwork_of(pool, caller.rights.account, &shown)
        .await?
        .into_iter()
        .filter_map(|(album, roles)| Some((album, picture_tag(codes, album, &roles, "cover")?)))
        .collect();
    let mut songs: HashMap<String, Song> = songs.into_iter().map(|s| (id(s.id), s)).collect();
    let mut albums: HashMap<String, Album> = albums.into_iter().map(|a| (id(a.id), a)).collect();
    let mut artists: HashMap<String, _> = artists.into_iter().map(|a| (id(a.id), a)).collect();
    for item in &mut *items {
        if let Some(song) = songs.remove(&item.id) {
            let cover = covers.get(&song.album_id).cloned();
            of_song(item, song, cover);
        } else if let Some(album) = albums.remove(&item.id) {
            of_album(item, album);
        } else if let Some(artist) = artists.remove(&item.id) {
            item.child_count = Some(artist.albums);
            item.user_data.is_favorite = artist.starred.is_some();
        }
    }
    // The page of an artist says how much there is. A list has no use for it.
    if let [item] = items
        && item.kind == "MusicArtist"
    {
        let (songs, length): (i64, i64) = sqlx::query_as(
            "SELECT count(*),coalesce(sum(t.duration_ms),0)::bigint
             FROM entities a JOIN entities t ON t.parent_id=a.id AND t.kind='track' AND t.available
             WHERE a.parent_id=$1 AND a.kind='album' AND a.available",
        )
        .bind(Uuid::parse_str(&item.id).map_err(|_| Refusal::Missing)?)
        .fetch_one(pool)
        .await?;
        item.recursive_item_count = Some(songs);
        item.run_time_ticks = Some(ticks(length));
    }
    Ok(())
}

fn of_song(item: &mut Item, song: Song, cover: Option<String>) {
    item.run_time_ticks = song.duration_ms.or(song.file_ms).map(ticks);
    item.index_number = song.track_number;
    item.parent_index_number = song.disc_number;
    item.production_year = song.year;
    item.container = item.container.take().or(song.container);
    if let Some(key) = song.details.musicbrainz {
        item.provider_ids.insert("MusicBrainzTrack", key);
    }
    let plays = song.play_count.unwrap_or_default();
    let marks = &mut item.user_data;
    marks.is_favorite = song.loved.is_some();
    marks.play_count = plays;
    marks.played = plays > 0;
    marks.playback_position_ticks = 0;
    marks.played_percentage = None;
    item.music = Some(Music {
        album: Some(song.album),
        album_id: Some(id(song.album_id)),
        artists: song.artists.iter().map(|(_, name)| name.clone()).collect(),
        artist_items: song.artists.iter().map(link).collect(),
        album_artists: vec![link(&(song.artist_id, song.artist.clone()))],
        album_artist: Some(song.artist),
        album_primary_image_tag: cover,
        normalization_gain: song.track_gain_db,
        album_normalization_gain: song.album_gain_db,
    });
}

fn of_album(item: &mut Item, album: Album) {
    item.run_time_ticks = Some(ticks(album.duration_ms));
    item.child_count = Some(album.songs);
    item.recursive_item_count = Some(album.songs);
    item.production_year = album.year;
    if let Some(key) = album.details.musicbrainz {
        item.provider_ids.insert("MusicBrainzAlbum", key);
    }
    let marks = &mut item.user_data;
    marks.is_favorite = album.loved.is_some();
    marks.play_count = i32::try_from(album.plays).unwrap_or(i32::MAX);
    marks.played = album.plays > 0;
    marks.last_played_date = album.last_played_at.map(time);
    let artist = (album.artist_id, album.artist);
    item.music = Some(Music {
        artists: vec![artist.1.clone()],
        artist_items: vec![link(&artist)],
        album_artists: vec![link(&artist)],
        album_artist: Some(artist.1),
        ..Default::default()
    });
}

/// Artists with albums of their own.
pub(super) async fn album_artists(
    caller: Caller,
    pool: State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let fixed = Params::read("includeItemTypes=MusicArtist&recursive=true&hasAlbums=true");
    lists::items(caller, pool, fixed.or(params)).await
}

/// These, and those who only play on songs of others.
pub(super) async fn artists(
    caller: Caller,
    pool: State<PgPool>,
    params: Params,
) -> Answer<Json<Value>> {
    let fixed = Params::read("includeItemTypes=MusicArtist&recursive=true");
    lists::items(caller, pool, fixed.or(params)).await
}

/// Titles of the same kind that sound like this one, the nearest first. None
/// for one that Heya has not listened to yet.
pub(super) async fn similar(
    pool: &PgPool,
    caller: &Caller,
    own: Uuid,
    params: &Params,
) -> Answer<Json<Value>> {
    let (start, limit) = window(params)?;
    let found = match sonic::similar_to(pool, caller.rights.account, own).await {
        Err(error) if error.status() == StatusCode::NOT_FOUND => Vec::new(),
        found => found?,
    };
    let found: Vec<Uuid> = found
        .into_iter()
        .skip(start as usize)
        .take(limit.min(100) as usize)
        .collect();
    json(&page(
        item::read(pool, caller, &found, parts(params)).await?,
        start,
    ))
}

/// Songs that go with a song, an album or an artist. Without the sound of it,
/// songs of the same genres.
pub(super) async fn mix(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
) -> Answer<Json<Value>> {
    let own = named(&names, "item")?;
    let kind = kind_of(&pool, &caller, own)
        .await?
        .ok_or(Refusal::Missing)?;
    let limit = window(&params)?.1.clamp(1, 100);
    let account = caller.rights.account;
    let mut found = match sonic::radio(&pool, account, own, limit as usize).await {
        Err(error) if error.status() == StatusCode::NOT_FOUND => Vec::new(),
        found => found?,
    };
    if found.is_empty() {
        found = sqlx::query_scalar(
            "SELECT e.id FROM entities e WHERE e.kind='track' AND e.available
               AND e.library_id=ANY($2) AND e.id<>$1 AND EXISTS (
                 SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=e.id AND d.key='genre'
                   AND octet_length(d.value)<=2500 AND d.value=ANY(ARRAY(
                     SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=$1 AND key='genre')))
             ORDER BY random() LIMIT $3",
        )
        .bind(own)
        .bind(&caller.rights.libraries)
        .bind(limit)
        .fetch_all(&pool)
        .await?;
    }
    if kind == "track" {
        found.retain(|song| *song != own);
        found.insert(0, own);
        found.truncate(limit as usize);
    }
    json(&page(
        item::read(&pool, &caller, &found, parts(&params)).await?,
        0,
    ))
}

/// The lines of a song. The time of each is there when Heya knows it.
pub(super) async fn lyrics(
    caller: Caller,
    State(pool): State<PgPool>,
    names: Names,
) -> Answer<Json<Value>> {
    let song = named(&names, "item")?;
    if kind_of(&pool, &caller, song).await? != Some("track") {
        return Err(Refusal::Missing);
    }
    let lines = caller.heya().lyrics(&pool, song).await?;
    if lines.is_empty() {
        return Err(Refusal::Missing);
    }
    let synced = lines.iter().all(|line| line.at_ms.is_some());
    let lines: Vec<Value> = lines
        .into_iter()
        .map(|line| {
            let mut said = json!({"Text": line.text});
            if let Some(at) = line.at_ms.filter(|_| synced) {
                said["Start"] = ticks(at).into();
            }
            if synced && !line.cues.is_empty() {
                let cues = line.cues.iter().map(|cue| {
                    json!({"Position": cue.from, "EndPosition": cue.to,
                        "Start": ticks(cue.start_ms), "End": cue.end_ms.map(ticks)})
                });
                said["Cues"] = cues.collect();
            }
            said
        })
        .collect();
    json(&json!({"Metadata": {"IsSynced": synced}, "Lyrics": lines}))
}

/// Whether an app that describes itself plays this container. One that says
/// nothing of sound takes all.
fn known(profile: &Value, container: &str) -> bool {
    let field = |of: &Value, name: &str| -> Option<String> {
        let mut fields = of.as_object()?.iter();
        let (_, value) = fields.find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        value.as_str().map(str::to_owned)
    };
    let ways = profile.as_object().and_then(|fields| {
        let mut fields = fields.iter();
        let (_, ways) = fields.find(|(key, _)| key.eq_ignore_ascii_case("directplayprofiles"))?;
        ways.as_array()
    });
    let mut sound = ways
        .into_iter()
        .flatten()
        .filter(|way| field(way, "type").is_some_and(|kind| kind.eq_ignore_ascii_case("audio")))
        .peekable();
    sound.peek().is_none()
        || sound.any(|way| {
            let named = field(way, "container").unwrap_or_default();
            plays(named.split(',').map(str::trim), container)
        })
}

/// How an app can have a song: the file, or a smaller copy in M4A.
pub(super) fn offer(song: Uuid, source: &mut MediaSource, said: &Params, profile: &Value) {
    let most: Option<i64> = said
        .get("maxstreamingbitrate")
        .and_then(|most| most.parse().ok())
        .filter(|most| *most > 0);
    let small = most.is_none_or(|most| source.bitrate.is_none_or(|own| own <= most));
    let container = source.container.as_deref().unwrap_or_default();
    let direct = !source.above_limits && small && known(profile, container);
    source.supports_direct_play = direct;
    source.supports_direct_stream = direct;
    if direct || !source.supports_transcoding {
        source.supports_transcoding = false;
        return;
    }
    let kbps = most.map_or(320, |most| (most / 1000).clamp(1, 320));
    source.transcoding_container = Some("m4a");
    source.transcoding_url = Some(format!(
        "/Audio/{}/stream.m4a?MediaSourceId={}&AudioBitRate={}",
        id(song),
        source.id,
        kbps * 1000
    ));
}

/// The bitrate that an app wants at most, in kbps. None for the song as it is.
fn wish(params: &Params, fits: bool) -> Option<u32> {
    if params.is("static") {
        return None;
    }
    let asked = ["audiobitrate", "maxstreamingbitrate"]
        .into_iter()
        .filter_map(|name| params.get(name)?.parse::<u32>().ok())
        .filter(|bits| *bits > 0)
        .min()
        .map(|bits| bits / 1000);
    match asked {
        Some(kbps) => Some(kbps.max(1)),
        None if fits => None,
        None => Some(320),
    }
}

/// Whether the app plays the file as it is. It names containers, each with its
/// codecs after a bar, or none when it takes all.
fn plays<'a>(named: impl Iterator<Item = &'a str>, ending: &str) -> bool {
    let ending = ending.to_ascii_lowercase();
    let mut named = named
        .filter_map(|one| one.split('|').next())
        .filter(|one| !one.is_empty())
        .peekable();
    named.peek().is_none()
        || named.any(|one| {
            let one = one.to_ascii_lowercase();
            one == ending
                || matches!(
                    (one.as_str(), ending.as_str()),
                    ("mp4" | "m4a", "m4a" | "m4b" | "mp4")
                        | ("ogg" | "opus" | "oga", "ogg" | "opus" | "oga")
                        | ("aiff" | "aif", "aiff" | "aif")
                )
        })
}

/// The song as it is, or a smaller copy in M4A when the app or the music limit
/// of the account asks for one.
async fn give(
    pool: PgPool,
    opened: Opened,
    params: &Params,
    wished: bool,
    headers: &HeaderMap,
) -> Answer<Response> {
    let caller = &opened.caller;
    let mut files = music::files_of(&pool, &caller.rights, opened.title).await?;
    if files.is_empty() {
        return Err(Refusal::Missing);
    }
    if params.get("mediasourceid").is_some() {
        files.retain(|file| *file == opened.file);
    }
    let first = files.first().ok_or(Refusal::Missing)?;
    let wish = if wished {
        let path: String = sqlx::query_scalar("SELECT path FROM library_files WHERE id=$1")
            .bind(first)
            .fetch_one(&pool)
            .await?;
        let ending = path.rsplit_once('.').map_or("", |(_, ending)| ending);
        wish(params, plays(params.list("container"), ending))
    } else {
        None
    };
    // Heya makes whole copies, so it cannot begin one in the middle.
    if wish.is_some() && params.get("starttimeticks").is_some_and(|at| at != "0") {
        return Err(Refusal::Unsupported);
    }
    match playback::whole_song(&pool, &caller.heya(), &files, wish, headers).await? {
        WholeSong::Original(file) => send(pool, caller, file, headers).await,
        WholeSong::Copy(answer) => {
            // As in `send`.
            if !SWITCH.enabled(&pool).await? {
                return Err(Refusal::Missing);
            }
            Ok(answer)
        }
    }
}

/// `universal`, `stream`, or `stream.flac` and such.
pub(super) async fn stream(
    opened: Opened,
    State(pool): State<PgPool>,
    names: Names,
    params: Params,
    headers: HeaderMap,
) -> Answer<Response> {
    let name = names.get("name").map(String::as_str).unwrap_or_default();
    let known = name == "universal"
        || name.strip_prefix("stream").is_some_and(|ending| {
            ending.is_empty() || ending.starts_with('.') && ending != ".m3u8" && ending != ".mpd"
        });
    if !known {
        return Err(Refusal::Unsupported);
    }
    give(pool, opened, &params, true, &headers).await
}

/// The file of a song, which an app names to play it. Films have other routes.
pub(super) async fn file(
    opened: Opened,
    State(pool): State<PgPool>,
    params: Params,
    headers: HeaderMap,
) -> Answer<Response> {
    if kind_of(&pool, &opened.caller, opened.title).await? != Some("track") {
        return Err(Refusal::Unsupported);
    }
    give(pool, opened, &params, false, &headers).await
}

/// A player stopped in a song. Heya decides whether that counts as a play.
///
/// Some apps say so twice for one play: when it counts, and at the end. A play
/// that reaches into this one is the same.
pub(super) async fn played(
    pool: &PgPool,
    caller: &Caller,
    song: Uuid,
    file: Option<Uuid>,
    position_ms: i64,
) -> Answer<()> {
    let file = match file {
        Some(file) => file,
        None => *music::files_of(pool, &caller.rights, song)
            .await?
            .first()
            .ok_or(Refusal::Missing)?,
    };
    // A day is longer than any song.
    let position = position_ms.clamp(0, 86_400_000);
    let began = chrono::Utc::now() - chrono::TimeDelta::milliseconds(position);
    let known: Option<(Uuid, crate::Timestamp)> = sqlx::query_as(
        "SELECT id,started_at FROM play_events
         WHERE account_id=$1 AND entity_id=$2 AND last_at>$3 ORDER BY last_at DESC LIMIT 1",
    )
    .bind(caller.rights.account)
    .bind(song)
    .bind(began)
    .fetch_optional(pool)
    .await?;
    let (event, began) = known.unwrap_or_else(|| (Uuid::now_v7(), began));
    let report = caller
        .heya()
        .played(pool, event, (song, file), began, position)
        .await?;
    match report {
        Ok(()) => Ok(()),
        Err("not_found") => Err(Refusal::Missing),
        Err(_) => Err(Refusal::Invalid("PositionTicks")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_stays_as_it_is_unless_the_app_wants_less() {
        let read = |query: &str, fits| wish(&Params::read(query), fits);
        assert_eq!(read("", true), None);
        assert_eq!(read("", false), Some(320));
        assert_eq!(read("static=true&audioBitRate=128000", false), None);
        assert_eq!(read("maxStreamingBitrate=192000", true), Some(192));
        assert_eq!(read("audioBitRate=1", true), Some(1));
    }

    #[test]
    fn an_app_names_the_containers_that_it_plays() {
        let read = |query: &str, ending| plays(Params::read(query).list("container"), ending);
        assert!(read("", "ape"));
        assert!(read("container=opus,flac", "FLAC"));
        assert!(read("container=mp3%7Cmp3,mp4%7Caac", "m4a"));
        assert!(!read("container=mp3,aac", "flac"));
        let profile = json!({"DirectPlayProfiles": [
            {"Type": "Video", "Container": "mkv"}, {"Type": "Audio", "Container": "mp3,flac"}]});
        assert!(known(&profile, "flac") && !known(&profile, "ape"));
        assert!(known(&Value::Null, "ape"));
    }
}
