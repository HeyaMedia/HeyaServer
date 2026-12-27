//! Music and reading screens select bounded rows independently of Home.
use super::*;
use crate::http::say::{Heading, Say};
use std::{borrow::Cow, collections::HashMap};

mod picks;

#[derive(Serialize, JsonSchema)]
struct MediaShelf {
    title: Cow<'static, str>,
    /// The title for other languages. Null when it has no value inside.
    title_say: Option<Say>,
    shelf: &'static str,
    total: i64,
    more: MediaDestination,
    /// In an outline: the row's items, and whether it has any, come with its part.
    pending: bool,
}

#[derive(Serialize, JsonSchema)]
struct MediaDestination {
    #[schemars(extend("const" = "library"))]
    view: &'static str,
    group: &'static str,
    sort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    library_id: Option<Uuid>,
}

#[derive(Default, Serialize, JsonSchema)]
pub(super) struct Music {
    artists: i64,
    albums: i64,
    songs: i64,
    shuffle: bool,
    radio_seed: Option<Uuid>,
    top_genre: Option<String>,
    genre_artists: i64,
    sections: Vec<MediaShelf>,
}

const MUSIC_PREVIEW: i64 = 16;

#[derive(Clone, Copy)]
pub(super) enum MusicAlbumShelf {
    LatestReleases,
    RecentlyAdded,
    RecentlyPlayed,
    OnThisDay,
    NotLately,
    MostPlayed,
    MoreBy,
    MoreInGenre,
    MoreFromLabel,
}

/// A shelf from listening history stays off the page below this many albums.
pub(super) const HISTORY_MIN: i64 = 4;

/// One album of the account's history, as the libraries now show it.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub(super) struct Heard {
    album: Uuid,
    artist: Option<Uuid>,
    /// The album's artist is there to show.
    with_artist: bool,
    /// And counts in the artist rows: an artist of the album's own library.
    in_artists: bool,
    plays: i64,
    /// 0 when only songs were played that the account is not to be judged by.
    taste: f64,
    last: Option<chrono::DateTime<chrono::Utc>>,
}

/// Past this many albums, reading every album and artist of the libraries costs
/// less than looking up the ones that were played. Measured with 83,000 albums;
/// the turning point grows with the library.
const LONG_HISTORY: i64 = 4_000;

/// Albums with plays on today's day of the month, before today, the most played
/// first. `$events` and `$progress` can ask for the month too. The conditions are
/// written as in the indexes `play_events_day` and `entity_progress_day`.
macro_rules! on_day {
    ($events:literal, $progress:literal) => {
        concat!(
            "WITH plays AS (
                SELECT entity_id,started_at AS at FROM play_events
                WHERE account_id=$1 AND extract(day FROM started_at AT TIME ZONE 'UTC')
                    =extract(day FROM now() AT TIME ZONE 'UTC')",
            $events,
            " UNION ALL
                SELECT entity_id,last_played_at FROM entity_progress
                WHERE account_id=$1 AND position_unit='ms' AND last_played_at IS NOT NULL
                  AND extract(day FROM last_played_at AT TIME ZONE 'UTC')
                    =extract(day FROM now() AT TIME ZONE 'UTC')",
            $progress,
            "), songs AS MATERIALIZED (
                SELECT entity_id,count(*) AS n,max(at) AS last FROM plays
                WHERE at<date_trunc('day',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
                GROUP BY entity_id
             )
             SELECT album.id FROM songs
             CROSS JOIN LATERAL (SELECT t.parent_id FROM entities t WHERE t.id=songs.entity_id
                 AND t.available AND t.kind='track' AND t.library_id=ANY($2) OFFSET 0) track
             JOIN entities album ON album.id=track.parent_id AND album.available
             JOIN entities artist ON artist.id=album.parent_id AND artist.available
             GROUP BY album.id ORDER BY sum(songs.n) DESC,max(songs.last) DESC,album.id"
        )
    };
}
const THIS_DAY: &str = on_day!(
    " AND extract(month FROM started_at AT TIME ZONE 'UTC')
        =extract(month FROM now() AT TIME ZONE 'UTC')",
    " AND extract(month FROM last_played_at AT TIME ZONE 'UTC')
        =extract(month FROM now() AT TIME ZONE 'UTC')"
);
const THIS_DAY_OF_A_MONTH: &str = on_day!("", "");

/// `Heard` from `albums` and `artists`, which are the tables or a part of them.
macro_rules! heard {
    ($albums:literal, $artists:literal) => {
        concat!(
            "SELECT album.id AS album,album.parent_id AS artist,artist.id IS NOT NULL AS with_artist,
                coalesce(album.kind='album' AND artist.kind='artist'
                    AND artist.library_id=album.library_id,false) AS in_artists,
                h.plays,CASE WHEN h.album_id IN (SELECT unlearned_albums($1)) THEN 0
                    ELSE h.taste END AS taste,h.last_played_at AS last
             FROM account_album_plays h JOIN ",
            $albums,
            " album ON album.id=h.album_id AND album.available AND album.library_id=ANY($2)
             LEFT JOIN ",
            $artists,
            " artist ON artist.id=album.parent_id AND artist.available
             WHERE h.account_id=$1"
        )
    };
}
const HEARD_FEW: &str = heard!("entities", "entities");
/// The parts give `kind` and `available` as constants: asked for as columns, they
/// would take every row from the table instead of the index.
const HEARD_MANY: &str = concat!(
    "WITH here AS MATERIALIZED (SELECT id,parent_id,library_id,'album' AS kind,true AS available FROM entities
         WHERE kind='album' AND available AND library_id=ANY($2)),
     performers AS MATERIALIZED (SELECT id,library_id,'artist' AS kind,true AS available FROM entities
         WHERE kind='artist' AND available AND library_id=ANY($2)) ",
    heard!("here", "performers")
);

/// What the account played in these libraries, read once for a request: a long
/// history has thousands of albums, and every shelf of it needs the same ones.
async fn listened<'a>(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &'a copies::Copies,
) -> sqlx::Result<Cow<'a, [Heard]>> {
    let read = async || {
        fold_plays(pool, user).await?;
        let long: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM account_album_plays WHERE account_id=$1 OFFSET $2)",
        )
        .bind(user)
        .bind(LONG_HISTORY)
        .fetch_one(pool)
        .await?;
        sqlx::query_as::<_, Heard>(if long { HEARD_MANY } else { HEARD_FEW })
            .bind(user)
            .bind(libs)
            .fetch_all(pool)
            .await
    };
    let (of, rows) = copies
        .listened
        .get_or_try_init(async || Ok::<_, sqlx::Error>((libs.to_vec(), read().await?)))
        .await?;
    Ok(if of == libs {
        Cow::Borrowed(rows)
    } else {
        Cow::Owned(read().await?)
    })
}

/// The artists beside the page: the last played ones, then the newest.
async fn sidebar_artists(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
    recent: &[Uuid],
) -> sqlx::Result<Vec<Uuid>> {
    let mut played = HashMap::new();
    for heard in listened(pool, user, libs, copies).await?.iter() {
        if let (Some(artist), Some(last), true) = (heard.artist, heard.last, heard.with_artist) {
            let latest = played.entry(artist).or_insert(last);
            *latest = last.max(*latest);
        }
    }
    let mut artists: Vec<_> = played.iter().map(|(id, last)| (*id, *last)).collect();
    artists.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let newest = recent.iter().filter(|id| !played.contains_key(id));
    let artists = artists.iter().map(|(id, _)| *id).chain(newest.copied());
    Ok(artists.take(4).collect())
}

/// Sums the albums whose plays changed since the last read of an account. Every
/// query of `account_album_plays` calls it first.
pub(in crate::http::client) async fn fold_plays(pool: &PgPool, user: Uuid) -> sqlx::Result<()> {
    sqlx::query("SELECT album_plays_fold($1)")
        .bind(user)
        .execute(pool)
        .await?;
    Ok(())
}

/// The genre with the most artists, and how many.
async fn top_genre(
    pool: &PgPool,
    libs: &[Uuid],
    hidden: &[Uuid],
) -> sqlx::Result<Option<(String, i64)>> {
    sqlx::query_as(TOP_GENRE)
        .bind(libs)
        .bind(hidden)
        .fetch_optional(pool)
        .await
}

/// The kept counts of artist genres, without the artists that another stands for.
const TOP_GENRE: &str = "WITH hidden AS (
         SELECT d.value,count(*) AS n FROM unnest($2::uuid[]) AS h(id)
         JOIN entities b ON b.id=h.id AND b.available AND b.kind='artist'
             AND b.library_id=ANY($1)
         JOIN entities_details d ON d.entity_id=b.id AND d.key='genre'
             AND octet_length(d.value)<=2500
         GROUP BY d.value
     ), kept AS (
         SELECT genre,sum(items) AS n FROM genre_counts
         WHERE library_id=ANY($1) AND kind='artist' GROUP BY genre
     )
     SELECT kept.genre,(kept.n-coalesce(hidden.n,0))::bigint AS n FROM kept
     LEFT JOIN hidden ON hidden.value=kept.genre
     WHERE kept.n>coalesce(hidden.n,0) ORDER BY n DESC,kept.genre LIMIT 1";

const MUSIC_SHELVES: [MusicAlbumShelf; 9] = [
    MusicAlbumShelf::LatestReleases,
    MusicAlbumShelf::RecentlyAdded,
    MusicAlbumShelf::RecentlyPlayed,
    MusicAlbumShelf::OnThisDay,
    MusicAlbumShelf::NotLately,
    MusicAlbumShelf::MostPlayed,
    MusicAlbumShelf::MoreBy,
    MusicAlbumShelf::MoreInGenre,
    MusicAlbumShelf::MoreFromLabel,
];

impl MusicAlbumShelf {
    /// The shelf whose order an album library `sort` names. Recently added uses the plain `added` sort.
    pub(super) fn from_key(key: &str) -> Option<Self> {
        match key {
            "latest_releases" => Some(Self::LatestReleases),
            "recently_played" => Some(Self::RecentlyPlayed),
            "on_this_day" => Some(Self::OnThisDay),
            "not_lately" => Some(Self::NotLately),
            "most_played" => Some(Self::MostPlayed),
            "more_by" => Some(Self::MoreBy),
            "more_in_genre" => Some(Self::MoreInGenre),
            "more_from_label" => Some(Self::MoreFromLabel),
            _ => None,
        }
    }

    pub(super) fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::LatestReleases => ("latest_releases", "Latest releases"),
            Self::RecentlyAdded => ("releases", "Recently added"),
            Self::RecentlyPlayed => ("recently_played", "Recently played"),
            Self::OnThisDay => ("on_this_day", "On this day"),
            Self::NotLately => ("not_lately", "You haven't played in a while"),
            // The page shows the title of the day's subject instead of these.
            Self::MostPlayed => ("most_played", "Most played last month"),
            Self::MoreBy => ("more_by", "More by an artist you play"),
            Self::MoreInGenre => ("more_in_genre", "More in a genre you play"),
            Self::MoreFromLabel => ("more_from_label", "More from a label you play"),
        }
    }

    /// The subject shelves, whole. `None` for the other shelves and for a
    /// subject without enough albums.
    async fn pick(
        self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
    ) -> sqlx::Result<Option<picks::Pick>> {
        match self {
            Self::MostPlayed => picks::most_played(pool, user, libs).await,
            Self::MoreBy => picks::more_by(pool, user, libs, copies).await,
            Self::MoreInGenre => picks::more_in_genre(pool, user, libs).await,
            Self::MoreFromLabel => picks::more_from_label(pool, user, libs, copies).await,
            _ => Ok(None),
        }
    }

    /// The start of a shelf for a page: its title, albums and size. `None`
    /// keeps the shelf off the page.
    pub(super) async fn preview(
        self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        limit: i64,
    ) -> sqlx::Result<Option<(Heading, Vec<Uuid>, i64)>> {
        let (title, ids, total) = match self {
            Self::MostPlayed | Self::MoreBy | Self::MoreInGenre | Self::MoreFromLabel => {
                let Some(mut pick) = self.pick(pool, user, libs, copies).await? else {
                    return Ok(None);
                };
                let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
                pick.ids.retain(|id| !shunned.contains(id));
                let (ids, total) = copies.page(pick.ids, 0, limit);
                (pick.title, ids, total)
            }
            _ => {
                let (ids, total) = self.read(pool, user, libs, copies, 0, limit).await?;
                (self.label().1.into(), ids, total)
            }
        };
        let needed = match self {
            Self::LatestReleases | Self::RecentlyAdded | Self::RecentlyPlayed => 1,
            _ => HISTORY_MIN,
        };
        Ok((total >= needed && !ids.is_empty()).then_some((title, ids, total)))
    }

    pub(super) async fn read(
        self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        offset: i64,
        limit: i64,
    ) -> sqlx::Result<(Vec<Uuid>, i64)> {
        // The two shelves of every album follow an index, so read one page of them.
        let newest = match self {
            Self::LatestReleases => Some(
                "SELECT album.id FROM entities album
                JOIN entities artist ON artist.id=album.parent_id AND artist.available
                WHERE album.library_id=ANY($1) AND album.kind='album' AND album.available
                  AND album.id NOT IN (SELECT unnest($2::uuid[]))
                ORDER BY album.release_date DESC NULLS LAST,album.year DESC NULLS LAST,album.id
                LIMIT $3 OFFSET $4",
            ),
            Self::RecentlyAdded => Some(
                "SELECT album.id FROM entities album
                JOIN entities artist ON artist.id=album.parent_id AND artist.available
                WHERE album.library_id=ANY($1) AND album.kind='album' AND album.available
                  AND album.id NOT IN (SELECT unnest($2::uuid[]))
                ORDER BY album.added_at DESC,album.id DESC
                LIMIT $3 OFFSET $4",
            ),
            _ => None,
        };
        if let Some(sql) = newest {
            let ids = sqlx::query_scalar(sql)
                .bind(libs)
                .bind(copies.hidden())
                .bind(limit.max(0))
                .bind(offset.max(0))
                .fetch_all(pool)
                .await?;
            let totals = catalog_totals(pool, libs, copies).await?;
            let albums = totals.iter().find(|row| row.0 == "album");
            return Ok((ids, albums.map_or(0, |row| row.1)));
        }
        // Each other shelf reads its whole list; `Copies` counts and pages it.
        let mut ids: Vec<Uuid> = match self {
            Self::LatestReleases | Self::RecentlyAdded => Vec::new(),
            Self::MostPlayed | Self::MoreBy | Self::MoreInGenre | Self::MoreFromLabel => self
                .pick(pool, user, libs, copies)
                .await?
                .map(|pick| pick.ids)
                .unwrap_or_default(),
            Self::RecentlyPlayed => {
                let heard = listened(pool, user, libs, copies).await?;
                let mut albums: Vec<_> = heard
                    .iter()
                    .filter(|heard| heard.with_artist)
                    .filter_map(|heard| Some((heard.last?, heard.album)))
                    .collect();
                albums.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
                albums.into_iter().map(|(_, album)| album).collect()
            }
            // Albums played on today's date in an earlier year. While there are
            // too few, the same day of earlier months joins them. Dates are UTC.
            // Play events keep every date; progress keeps each track's last one.
            Self::OnThisDay => {
                let mut albums: Vec<Uuid> = sqlx::query_scalar(THIS_DAY)
                    .bind(user)
                    .bind(libs)
                    .fetch_all(pool)
                    .await?;
                if (albums.len() as i64) < HISTORY_MIN {
                    let monthly: Vec<Uuid> = sqlx::query_scalar(THIS_DAY_OF_A_MONTH)
                        .bind(user)
                        .bind(libs)
                        .fetch_all(pool)
                        .await?;
                    let more = monthly.into_iter().filter(|id| !albums.contains(id));
                    albums = albums.iter().copied().chain(more).collect();
                }
                albums
            }
            // Three or more track plays, none of them in the last 30 days.
            Self::NotLately => {
                let (hidden, shown) = copies.pairs();
                let shown: HashMap<Uuid, Uuid> = hidden.into_iter().zip(shown).collect();
                let mut albums = HashMap::new();
                for heard in listened(pool, user, libs, copies).await?.iter() {
                    if heard.with_artist {
                        let id = shown.get(&heard.album).copied().unwrap_or(heard.album);
                        let sum = albums.entry(id).or_insert((0, None));
                        sum.0 += heard.plays;
                        sum.1 = sum.1.max(heard.last);
                    }
                }
                let before = chrono::Utc::now() - chrono::Duration::days(30);
                let mut albums: Vec<_> = albums
                    .into_iter()
                    .filter_map(|(id, (plays, last))| Some((plays, last?, id)))
                    .filter(|(plays, last, _)| *plays >= 3 && *last < before)
                    .collect();
                albums.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
                albums.into_iter().map(|(_, _, id)| id).collect()
            }
        };
        // Suggestions leave out what the account turned down. The plain lists
        // of new and played albums keep it.
        if !matches!(
            self,
            Self::LatestReleases | Self::RecentlyAdded | Self::RecentlyPlayed
        ) {
            let shunned = crate::http::sonic::taste::shunned(pool, user).await?;
            let shunned: HashSet<Uuid> = shunned.into_iter().collect();
            ids.retain(|id| !shunned.contains(id));
        }
        Ok(copies.page(ids, offset, limit))
    }
}

/// The account's most played artists and their count.
async fn played_artists(
    pool: &PgPool,
    user: Uuid,
    libs: &[Uuid],
    copies: &copies::Copies,
    offset: i64,
    limit: i64,
) -> sqlx::Result<(Vec<Uuid>, i64)> {
    let mut plays = HashMap::new();
    for heard in listened(pool, user, libs, copies).await?.iter() {
        if let (Some(artist), true) = (heard.artist, heard.in_artists) {
            *plays.entry(artist).or_insert(0) += heard.plays;
        }
    }
    let mut artists: Vec<_> = plays.into_iter().filter(|(_, n)| *n > 0).collect();
    artists.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
    let ids = artists.into_iter().map(|(id, _)| id).collect();
    Ok(copies.page(ids, offset, limit))
}

impl Page {
    async fn music_album_preview(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        shelf: MusicAlbumShelf,
    ) -> Result<Option<MediaShelf>, ApiError> {
        let library_id = f.library_id;
        let pending = f.part.as_deref() == Some("outline");
        let (title, ids, total) = if pending {
            (shelf.label().1.into(), Vec::new(), 0)
        } else {
            let Some(preview) = shelf
                .preview(pool, user, libs, &f.copies, MUSIC_PREVIEW)
                .await?
            else {
                return Ok(None);
            };
            preview
        };
        let (key, _) = shelf.label();
        self.put(key, ids);
        Ok(Some(MediaShelf {
            title: title.title,
            title_say: title.say,
            shelf: key,
            total,
            more: MediaDestination {
                view: "library",
                group: "albums",
                sort: match shelf {
                    MusicAlbumShelf::RecentlyAdded => "added",
                    _ => key,
                },
                library_id,
            },
            pending,
        }))
    }

    pub(super) async fn music_album_section(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        shelf: MusicAlbumShelf,
    ) -> Result<(), ApiError> {
        if f.after.is_some() {
            return Err(invalid());
        }
        self.revision = Some(fingerprint(pool, user).await?);
        let (limit, offset, take) = section_window(f);
        let (ids, total) = shelf
            .read(pool, user, libs, &f.copies, offset, take)
            .await?;
        self.section_page(f, limit, total, ids);
        Ok(())
    }

    /// One page of the artist shelf, in the order the Music page shows it.
    async fn music_artist_section(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        if f.after.is_some() {
            return Err(invalid());
        }
        self.revision = Some(fingerprint(pool, user).await?);
        let (limit, offset, take) = section_window(f);
        let (mut ids, mut total) =
            played_artists(pool, user, libs, &f.copies, offset, take).await?;
        if total == 0 {
            (total, ids) =
                super::home::recent_artists(pool, libs, f.copies.hidden(), offset, take).await?;
        }
        self.section_page(f, limit, total, ids);
        Ok(())
    }

    /// The artist row: the most played ones, or the newest before any play.
    async fn music_artists(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        artists: i64,
        recent: Vec<Uuid>,
    ) -> Result<MediaShelf, ApiError> {
        let pending = f.part.as_deref() == Some("outline");
        let (ranked, played) = if pending {
            Default::default()
        } else {
            played_artists(pool, user, libs, &f.copies, 0, MUSIC_PREVIEW).await?
        };
        let (title, total, sort, ids) = if pending {
            ("Artists", artists, "added", Vec::new())
        } else if played > 0 {
            ("Most played", played, "plays", ranked)
        } else {
            ("Artists", artists, "added", recent)
        };
        self.put("artists", ids);
        Ok(MediaShelf {
            title: title.into(),
            title_say: None,
            shelf: "artists",
            total,
            more: MediaDestination {
                view: "library",
                group: "music",
                sort,
                library_id: f.library_id,
            },
            pending,
        })
    }

    /// One row of the Music page by itself. An empty row has no section.
    async fn music_part(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
        part: &str,
    ) -> Result<(), ApiError> {
        self.libraries.clear();
        let mut genre = None;
        let section = if part == "artists" {
            let totals = catalog_totals(pool, libs, &f.copies).await?;
            let artists = totals
                .iter()
                .find(|row| row.0 == "artist")
                .map_or(0, |row| row.1);
            let (recent, top) = tokio::try_join!(
                super::home::newest_artists(pool, libs, f.copies.hidden(), MUSIC_PREVIEW),
                top_genre(pool, libs, f.copies.hidden()),
            )?;
            genre = top;
            let sidebar = sidebar_artists(pool, user, libs, &f.copies, &recent).await?;
            self.put("sidebar_artists", sidebar);
            let row = self
                .music_artists(pool, user, libs, f, artists, recent)
                .await?;
            (artists > 0).then_some(row)
        } else {
            let shelf = MUSIC_SHELVES
                .into_iter()
                .find(|shelf| shelf.label().0 == part)
                .ok_or_else(invalid)?;
            self.music_album_preview(pool, user, libs, f, shelf).await?
        };
        let (top_genre, genre_artists) = genre.unzip();
        self.music = Some(Music {
            top_genre,
            genre_artists: genre_artists.unwrap_or(0),
            sections: section.into_iter().collect(),
            ..Default::default()
        });
        Ok(())
    }

    pub(super) async fn music(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        f: &Browse,
    ) -> Result<(), ApiError> {
        if let Some(key) = &f.section {
            let shelf = match key.as_str() {
                "artists" => return self.music_artist_section(pool, user, libs, f).await,
                "releases" => MusicAlbumShelf::RecentlyAdded,
                key => MusicAlbumShelf::from_key(key).ok_or_else(invalid)?,
            };
            return self.music_album_section(pool, user, libs, f, shelf).await;
        }
        self.revision = Some(fingerprint(pool, user).await?);
        if let Some(part) = f.part.as_deref().filter(|part| *part != "outline") {
            return self.music_part(pool, user, libs, f, part).await;
        }
        let totals = catalog_totals(pool, libs, &f.copies).await?;
        let count = |kind: &str| {
            totals
                .iter()
                .find(|row| row.0 == kind)
                .map_or(0, |row| row.1)
        };
        let (artists, albums, songs) = (count("artist"), count("album"), count("track"));
        // An outline says which rows there are. What takes reading the artists
        // comes with their row.
        let outline = f.part.is_some();
        let (top_genre, genre_artists) = if outline {
            None
        } else {
            top_genre(pool, libs, f.copies.hidden()).await?
        }
        .unzip();
        let shuffle: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM entities t JOIN entity_files s ON s.entity_id=t.id
             JOIN library_files file ON file.id=s.file_id
             WHERE t.available AND t.library_id=ANY($1) AND t.kind='track' AND file.status='ok')",
        )
        .bind(libs)
        .fetch_one(pool)
        .await?;
        let radio_seed = sqlx::query_scalar(
            "SELECT t.id FROM entity_progress p JOIN entities t ON t.id=p.entity_id
             WHERE p.account_id=$1 AND t.available AND t.kind='track' AND t.library_id=ANY($2)
               AND p.play_count>0 AND p.position_unit='ms' AND p.last_played_at IS NOT NULL
               AND EXISTS(SELECT FROM entity_files s JOIN library_files file ON file.id=s.file_id
                   WHERE s.entity_id=t.id AND file.status='ok')
             ORDER BY p.last_played_at DESC,t.id LIMIT 1",
        )
        .bind(user)
        .bind(libs)
        .fetch_optional(pool)
        .await?;
        let mut sections = Vec::new();
        if albums > 0 {
            for shelf in MUSIC_SHELVES {
                sections.extend(self.music_album_preview(pool, user, libs, f, shelf).await?);
            }
        }
        if artists > 0 {
            let recent = if outline {
                Vec::new()
            } else {
                let recent =
                    super::home::newest_artists(pool, libs, f.copies.hidden(), MUSIC_PREVIEW)
                        .await?;
                let sidebar = sidebar_artists(pool, user, libs, &f.copies, &recent).await?;
                self.put("sidebar_artists", sidebar);
                recent
            };
            sections.push(
                self.music_artists(pool, user, libs, f, artists, recent)
                    .await?,
            );
        }
        self.music = Some(Music {
            artists,
            albums,
            songs,
            shuffle,
            radio_seed,
            top_genre,
            genre_artists: genre_artists.unwrap_or(0),
            sections,
        });
        Ok(())
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ReadingDetail {
    item_id: Uuid,
    library_total: i64,
    primary: Option<&'static str>,
    restart: bool,
    sections: Vec<MediaShelf>,
}

impl ReadingDetail {
    pub(super) fn actions(&mut self, item: &Item) {
        let active = item.watch_state.as_deref() == Some("in_progress");
        let finished = item.finished == Some(true);
        self.restart =
            item.kind == "audiobook" && item.playable == Some(true) && (active || finished);
        self.primary = match &item.next {
            Some(progress::NextItem::Chapter(chapter)) => Some(if chapter.position > 0 {
                "resume"
            } else if finished {
                "replay"
            } else {
                "play"
            }),
            _ if item.display.has_reader() => Some(if active { "continue" } else { "read" }),
            _ => None,
        };
    }
}

impl Page {
    pub(super) async fn reading_shelf(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        f: &Browse,
        id: Uuid,
        kind: &str,
    ) -> Result<(), ApiError> {
        let (title, group) = if kind == "book" {
            ("More books", "books")
        } else {
            ("More audiobooks", "audiobooks")
        };
        let (total, ids): (i64, Vec<Uuid>) = sqlx::query_as(
            "WITH others AS NOT MATERIALIZED (
                SELECT id,added_at FROM entities WHERE available AND library_id=ANY($1) AND kind=$2 AND id<>$3
             ) SELECT count(*),ARRAY(SELECT id FROM others ORDER BY added_at DESC,id DESC LIMIT 12) FROM others",
        ).bind(libs).bind(kind).bind(id).fetch_one(pool).await?;
        let mut sections = Vec::new();
        if total > 0 {
            self.put("more_reading", ids);
            sections.push(MediaShelf {
                shelf: "more_reading",
                title: title.into(),
                title_say: None,
                total,
                more: MediaDestination {
                    view: "library",
                    group,
                    sort: "added",
                    library_id: f.library_id,
                },
                pending: false,
            });
        }
        self.reading = Some(ReadingDetail {
            item_id: id,
            library_total: total + 1,
            primary: None,
            restart: false,
            sections,
        });
        Ok(())
    }
}

#[cfg(test)]
mod top_genre_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn the_top_genre_leaves_hidden_artists_out() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("top_genre_test").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,'artist'
               FROM unnest(ARRAY['one','two','three','copy']) k;
             INSERT INTO entities_details(entity_id,key,ordinal,value)
               SELECT md5(k)::uuid,'genre',0,genre FROM (VALUES
                 ('one','Jazz'),('two','Rock'),('three','Rock'),('copy','Rock')) AS s(k,genre);",
        )
        .execute(&pool)
        .await?;
        let library: Uuid = sqlx::query_scalar("SELECT md5('l')::uuid")
            .fetch_one(&pool)
            .await?;
        let copy: Uuid = sqlx::query_scalar("SELECT md5('copy')::uuid")
            .fetch_one(&pool)
            .await?;
        let libs = [library];
        let all = top_genre(&pool, &libs, &[]).await?;
        assert_eq!(all, Some(("Rock".to_owned(), 3)));
        let without = top_genre(&pool, &libs, &[copy]).await?;
        assert_eq!(without, Some(("Rock".to_owned(), 2)));
        Ok(())
    }
}

#[cfg(test)]
mod album_labels_tests {
    use super::*;

    async fn labels(pool: &PgPool) -> anyhow::Result<Vec<String>> {
        sqlx::query("SELECT album_labels_fold()")
            .execute(pool)
            .await?;
        Ok(sqlx::query_scalar(
            "SELECT e.title||':'||l.label||CASE WHEN l.main THEN '*' ELSE '' END
             FROM album_labels l JOIN entities e ON e.id=l.album_id ORDER BY 1",
        )
        .fetch_all(pool)
        .await?)
    }

    async fn run(pool: &PgPool, sql: &'static str) -> anyhow::Result<()> {
        sqlx::raw_sql(sql).execute(pool).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn kept_album_labels_follow_files_and_songs() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("album_labels_test").await;
        crate::db::migrate(&pool).await?;
        run(&pool, "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('artist','artist',NULL),('a','album','artist'),('b','album','artist'),
                 ('1','track','a'),('2','track','a')) AS s(k,kind,parent);
             INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/m');
             INSERT INTO library_files(id,library_id,library_path_id,path,size_bytes,modified_at,class,
                 content_stamp,status)
               SELECT md5('f'||n)::uuid,md5('l')::uuid,md5('p')::uuid,n,1,now(),'primary','s','ok'
               FROM unnest(ARRAY['1','2']) n;
             INSERT INTO library_files_details(file_id,key,ordinal,value) VALUES
               (md5('f1')::uuid,'probe_music_tag_label',0,' Blue '),
               (md5('f2')::uuid,'probe_music_tag_publisher',0,'Red');
             INSERT INTO entity_files(entity_id,file_id)
               SELECT md5(n)::uuid,md5('f'||n)::uuid FROM unnest(ARRAY['1','2']) n;").await?;
        assert_eq!(labels(&pool).await?, ["a:blue*", "a:red"]);
        run(
            &pool,
            "UPDATE entities SET parent_id=md5('b')::uuid WHERE id=md5('1')::uuid",
        )
        .await?;
        assert_eq!(labels(&pool).await?, ["a:red*", "b:blue*"]);
        run(
            &pool,
            "UPDATE library_files_details SET value='Green' WHERE file_id=md5('f1')::uuid",
        )
        .await?;
        assert_eq!(labels(&pool).await?, ["a:red*", "b:green*"]);
        run(
            &pool,
            "UPDATE entities SET available=false WHERE id=md5('2')::uuid",
        )
        .await?;
        assert_eq!(labels(&pool).await?, ["b:green*"]);
        run(
            &pool,
            "UPDATE entities SET available=true WHERE id=md5('2')::uuid",
        )
        .await?;
        run(&pool, "DELETE FROM library_files WHERE id=md5('f1')::uuid").await?;
        assert_eq!(labels(&pool).await?, ["a:red*"]);
        run(&pool, "DELETE FROM entities WHERE id=md5('2')::uuid").await?;
        assert!(labels(&pool).await?.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod album_plays_tests {
    use super::*;

    /// The albums whose kept sums differ from the sums of the progress.
    const DIFFER: &str = "WITH plain AS (
            SELECT p.account_id,t.parent_id AS album_id,sum(p.play_count)::bigint AS plays,
                sum(play_taste(p.play_count,coalesce(p.last_played_at,p.updated_at))) AS taste,
                max(p.last_played_at) AS last_played_at
            FROM entity_progress p JOIN entities t ON t.id=p.entity_id
            WHERE t.kind='track' AND t.available AND t.parent_id IS NOT NULL
            GROUP BY 1,2
            HAVING sum(p.play_count)>0 OR max(p.last_played_at) IS NOT NULL
        )
        SELECT count(*) FROM plain FULL JOIN account_album_plays k USING(account_id,album_id)
        WHERE plain.plays IS DISTINCT FROM k.plays
           OR plain.last_played_at IS DISTINCT FROM k.last_played_at
           OR abs(plain.taste-k.taste) > 1e-9*plain.taste";

    async fn check(pool: &PgPool, step: &str) -> anyhow::Result<()> {
        let accounts: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM accounts")
            .fetch_all(pool)
            .await?;
        for account in accounts {
            fold_plays(pool, account).await?;
        }
        let differ: i64 = sqlx::query_scalar(DIFFER).fetch_one(pool).await?;
        assert_eq!(differ, 0, "{step}");
        Ok(())
    }

    async fn run(pool: &PgPool, sql: &'static str) -> anyhow::Result<()> {
        sqlx::raw_sql(sql).execute(pool).await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn kept_album_plays_match_the_progress() -> anyhow::Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("album_plays_test").await;
        crate::db::migrate(&pool).await?;
        run(&pool, "INSERT INTO accounts(id,username,password_hash)
               SELECT md5(n)::uuid,n,'x' FROM unnest(ARRAY['me','you']) n;
             INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','music');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,kind,md5(parent)::uuid FROM (VALUES
                 ('artist','artist',NULL),('a','album','artist'),('b','album','artist'),
                 ('1','track','a'),('2','track','a'),('3','track','b'),('4','track','b'))
                 AS s(k,kind,parent);
             INSERT INTO entity_progress(account_id,entity_id,position_unit,play_count,last_played_at)
               SELECT md5(a)::uuid,md5(t)::uuid,'ms',n,now()-n*interval '100 days'
               FROM (VALUES ('me','1',1),('me','3',3),('you','1',2),('you','4',5)) AS s(a,t,n);").await?;
        check(&pool, "new plays").await?;
        // A long history is read another way, with the same rows.
        let me: Uuid = sqlx::query_scalar("SELECT md5('me')::uuid")
            .fetch_one(&pool)
            .await?;
        let libs: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM libraries")
            .fetch_all(&pool)
            .await?;
        let mut both = Vec::new();
        for sql in [HEARD_FEW, HEARD_MANY] {
            let mut rows = sqlx::query_as::<_, Heard>(sql)
                .bind(me)
                .bind(&libs)
                .fetch_all(&pool)
                .await?;
            rows.sort_by_key(|heard| heard.album);
            both.push(rows);
        }
        assert_eq!(both[0].len(), 2);
        assert_eq!(both[0], both[1]);

        // The lists by plays start with what was heard, and end with it.
        let ids = async |keys: &[&str]| -> sqlx::Result<Vec<Uuid>> {
            sqlx::query_scalar(
                "SELECT md5(k)::uuid FROM unnest($1::text[]) WITH ORDINALITY u(k,n) ORDER BY n",
            )
            .bind(keys)
            .fetch_all(&pool)
            .await
        };
        let copies = copies::Copies::default();
        let page = async |kind, limit| {
            by_plays::page(&pool, me, &libs, kind, &copies, 0, limit)
                .await
                .ok()
                .expect("a page")
        };
        assert_eq!(page("track", 1).await, Some(ids(&["3", "1"]).await?));
        // Then come the songs without plays, the newest first.
        assert_eq!(page("track", 2).await, Some(ids(&["3", "1", "2"]).await?));
        assert_eq!(
            page("track", 9).await,
            Some(ids(&["3", "1", "2", "4"]).await?)
        );
        let after = by_plays::page(&pool, me, &libs, "track", &copies, 2, 2).await;
        assert_eq!(after.ok(), Some(None));
        let arrived = async |limit| home::arrived_artists(&pool, &libs, &copies, 0, limit).await;
        assert_eq!(arrived(0).await?, Some(ids(&["artist"]).await?));
        assert_eq!(arrived(1).await?, None);
        assert_eq!(page("album", 1).await, Some(ids(&["b", "a"]).await?));
        assert_eq!(page("artist", 0).await, Some(ids(&["artist"]).await?));
        let elsewhere = by_plays::page(&pool, me, &[me], "track", &copies, 0, 0).await;
        assert_eq!(elsewhere.ok(), Some(Some(Vec::new())));

        // Today's date in an earlier year comes before the day in another month.
        run(
            &pool,
            "INSERT INTO play_events(account_id,entity_id,started_at)
               SELECT md5('me')::uuid,md5(k)::uuid,
                   make_date(extract(year FROM t)::int-y,coalesce(m,extract(month FROM t)::int),
                       extract(day FROM t)::int) AT TIME ZONE 'UTC'
               FROM (SELECT now() AT TIME ZONE 'UTC' AS t) d, (VALUES ('1',4,NULL),
                   -- Both months have 31 days, and one is not the present one.
                   ('3',2,1),('3',2,3),('3',3,3)) s(k,y,m)",
        )
        .await?;
        let day = async |sql: &'static str| {
            sqlx::query_scalar::<_, Uuid>(sql)
                .bind(me)
                .bind(&libs)
                .fetch_all(&pool)
                .await
        };
        assert!(day(THIS_DAY).await?.contains(&ids(&["a"]).await?[0]));
        assert_eq!(day(THIS_DAY_OF_A_MONTH).await?, ids(&["b", "a"]).await?);
        let shelf = MusicAlbumShelf::OnThisDay
            .read(&pool, me, &libs, &copies, 0, 10)
            .await?;
        assert_eq!(shelf.1, 2);

        // A genre of the artist brings all albums, one of an album only that one.
        run(
            &pool,
            "INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
               SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,'album',md5('artist')::uuid
               FROM unnest(ARRAY['c','d']) k;
             INSERT INTO entities_details(entity_id,key,ordinal,value) VALUES
               (md5('b')::uuid,'genre',0,'house'),(md5('artist')::uuid,'genre',0,'trance')",
        )
        .await?;
        let pick = picks::more_in_genre(&pool, me, &libs)
            .await?
            .expect("a genre");
        assert_eq!(pick.title.title, "More in trance");
        let (mut found, mut all) = (pick.ids, ids(&["a", "b", "c", "d"]).await?);
        found.sort();
        all.sort();
        assert_eq!(found, all);

        // Two writers on the same albums, while a third reads.
        let write = async |song: &'static str, account: &'static str| -> anyhow::Result<()> {
            for _ in 0..50 {
                sqlx::query(
                    "INSERT INTO entity_progress AS p(account_id,entity_id,position_unit,play_count,
                         last_played_at) VALUES (md5($1)::uuid,md5($2)::uuid,'ms',1,now())
                     ON CONFLICT(account_id,entity_id) DO UPDATE SET
                         play_count=p.play_count+1,last_played_at=now()",
                )
                .bind(account)
                .bind(song)
                .execute(&pool)
                .await?;
            }
            Ok(())
        };
        let read = async || -> anyhow::Result<()> {
            let me: Uuid = sqlx::query_scalar("SELECT md5('me')::uuid")
                .fetch_one(&pool)
                .await?;
            for _ in 0..50 {
                fold_plays(&pool, me).await?;
            }
            Ok(())
        };
        tokio::try_join!(
            write("2", "me"),
            write("2", "me"),
            write("3", "me"),
            read(),
            read()
        )?;
        check(&pool, "writers at once").await?;
        let plays: i64 = sqlx::query_scalar(
            "SELECT play_count::bigint FROM entity_progress
             WHERE account_id=md5('me')::uuid AND entity_id=md5('2')::uuid",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(plays, 100);

        run(
            &pool,
            "UPDATE entities SET parent_id=md5('b')::uuid WHERE id=md5('1')::uuid",
        )
        .await?;
        check(&pool, "a song moved").await?;
        run(
            &pool,
            "UPDATE entities SET available=false WHERE id=md5('3')::uuid",
        )
        .await?;
        check(&pool, "a song gone missing").await?;
        run(
            &pool,
            "UPDATE entities SET available=true WHERE id=md5('3')::uuid",
        )
        .await?;
        check(&pool, "a song back").await?;
        // A join takes the progress of one song to another.
        run(
            &pool,
            "DELETE FROM entity_progress
               WHERE account_id=md5('me')::uuid AND entity_id=md5('2')::uuid;
             UPDATE entity_progress SET entity_id=md5('2')::uuid
               WHERE account_id=md5('me')::uuid AND entity_id=md5('3')::uuid",
        )
        .await?;
        check(&pool, "songs joined").await?;
        run(&pool, "DELETE FROM entities WHERE id=md5('4')::uuid").await?;
        check(&pool, "a song deleted").await?;
        run(
            &pool,
            "DELETE FROM entities WHERE parent_id=md5('a')::uuid;
             DELETE FROM entities WHERE id=md5('a')::uuid",
        )
        .await?;
        check(&pool, "an album deleted").await?;
        run(&pool, "DELETE FROM accounts WHERE id=md5('you')::uuid").await?;
        check(&pool, "an account deleted").await?;
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_album_plays WHERE account_id=md5('you')::uuid",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(left, 0);
        Ok(())
    }
}
