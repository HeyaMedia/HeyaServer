//! What apps browse, search and copy. Lists have a stable order and no hidden
//! end, because many apps copy the whole library page by page.

use std::collections::BTreeMap;

use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use super::{
    answer::{Answer, Node, Refusal},
    params::Params,
    session::Caller,
    songs::{self, Artist},
};

/// The protocol's limit for a list.
const PAGE: i64 = 500;
/// A search has none in the protocol, and an app would miss songs after a
/// shorter page than it asked for.
const SEARCH: i64 = 10_000;

/// A music library that the account can open.
#[derive(sqlx::FromRow)]
pub(super) struct Library {
    id: Uuid,
    name: String,
}

impl Library {
    /// Folders have whole numbers in this protocol, and some apps keep them in
    /// 32 bits. The end of the ID is random.
    pub(super) fn number(&self) -> i64 {
        i64::from(self.id.as_u128() as u32 & 0x7fff_ffff)
    }
}

/// The music libraries of the account, or the one that the app chose.
pub(super) async fn libraries(
    pool: &PgPool,
    caller: &Caller,
    params: Option<&Params>,
) -> Answer<Vec<Library>> {
    let mut all: Vec<Library> = sqlx::query_as(
        "SELECT id,name FROM libraries WHERE id=ANY($1) AND kind::text='music' ORDER BY name,id",
    )
    .bind(&caller.rights.libraries)
    .fetch_all(pool)
    .await?;
    if let Some(chosen) = params.and_then(|params| params.get("musicFolderId")) {
        all.retain(|library| library.number().to_string() == chosen);
        if all.is_empty() {
            return Err(Refusal::Missing);
        }
    }
    Ok(all)
}

pub(super) async fn chosen(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Vec<Uuid>> {
    let all = libraries(pool, caller, Some(params)).await?;
    Ok(all.into_iter().map(|library| library.id).collect())
}

pub(super) async fn folders(pool: &PgPool, caller: &Caller) -> Answer<Node> {
    let folders = libraries(pool, caller, None).await?;
    let entry = |library: Library| {
        Node::new()
            .set("id", library.number())
            .set("name", library.name)
    };
    let folders = folders.into_iter().map(entry).collect();
    Ok(Node::new().one("musicFolders", Node::new().many("musicFolder", folders)))
}

/// The artists that have albums, by letter.
async fn index(
    pool: &PgPool,
    caller: &Caller,
    libraries: &[Uuid],
    tagged: bool,
) -> sqlx::Result<Vec<Node>> {
    let artists: Vec<Artist> = sqlx::query_as(
        "SELECT a.id,a.display_title AS name,a.sort_title,x.albums,
            coalesce(uuid_extract_timestamp(s.id),s.updated_at) AS starred
         FROM (SELECT parent_id,count(*) AS albums FROM entities
               WHERE library_id=ANY($1) AND kind='album' AND available GROUP BY parent_id) x
         JOIN entities a ON a.id=x.parent_id AND a.available
         LEFT JOIN (SELECT i.entity_id,i.id,l.updated_at FROM lists l
                    JOIN list_items i ON i.list_id=l.id
                    WHERE l.account_id=$2 AND l.type='loved') s ON s.entity_id=a.id
         ORDER BY a.sort_title,a.id",
    )
    .bind(libraries)
    .bind(caller.rights.account)
    .fetch_all(pool)
    .await?;
    let mut letters: BTreeMap<String, Vec<Node>> = BTreeMap::new();
    for artist in artists {
        letters
            .entry(artist.letter())
            .or_default()
            .push(artist.node(tagged));
    }
    Ok(letters
        .into_iter()
        .map(|(letter, artists)| Node::new().set("name", letter).many("artist", artists))
        .collect())
}

pub(super) async fn artists(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let index = index(pool, caller, &libraries, true).await?;
    // Heya sorts "The Band" under T, so no article is left out.
    let content = Node::new().set("ignoredArticles", "").many("index", index);
    Ok(Node::new().one("artists", content))
}

/// The same artists as folders, unless the app has the latest already.
pub(super) async fn indexes(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let changed: Option<crate::Timestamp> = sqlx::query_scalar(
        "SELECT max(x.changed_at) FROM unnest($1::uuid[]) l(id) CROSS JOIN LATERAL
             (SELECT e.changed_at FROM entities e WHERE e.library_id=l.id
              ORDER BY e.changed_at DESC LIMIT 1) x",
    )
    .bind(&libraries)
    .fetch_one(pool)
    .await?;
    let changed = changed.map_or(0, |at| at.timestamp_millis());
    let known = params.number("ifModifiedSince", 0, i64::MAX)?;
    let index = if known > 0 && known >= changed {
        Vec::new()
    } else {
        index(pool, caller, &libraries, false).await?
    };
    let content = Node::new()
        .set("lastModified", changed)
        .set("ignoredArticles", "")
        .many("index", index);
    Ok(Node::new().one("indexes", content))
}

/// The albums of an artist. One who only appears on albums of others has those.
async fn albums_of(pool: &PgPool, caller: &Caller, artist: Uuid) -> sqlx::Result<Vec<Uuid>> {
    let own: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE parent_id=$1 AND kind='album' AND available
         ORDER BY coalesce(EXTRACT(year FROM release_date)::integer,year) NULLS LAST,sort_title,id",
    )
    .bind(artist)
    .fetch_all(pool)
    .await?;
    if !own.is_empty() {
        return Ok(own);
    }
    sqlx::query_scalar(
        "SELECT b.id FROM entities b WHERE b.id IN (
             SELECT coalesce(t.parent_id,t.id) FROM music_credits c JOIN entities t ON t.id=c.entity_id
             WHERE c.artist_id=$1 AND t.available AND t.library_id=ANY($2) AND t.kind='track')
           AND b.available AND b.kind='album' ORDER BY b.sort_title,b.id",
    )
    .bind(artist)
    .bind(&caller.rights.libraries)
    .fetch_all(pool)
    .await
}

pub(super) async fn artist(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let id = params.id("id")?;
    let found = songs::artists(pool, caller, &[id]).await?.pop();
    let mut artist = found.ok_or(Refusal::Missing)?;
    let albums = albums_of(pool, caller, id).await?;
    let albums = songs::albums(pool, caller, &albums, true).await?;
    artist.albums = i64::try_from(albums.len()).unwrap_or(i64::MAX);
    Ok(Node::new().one("artist", artist.node(true).many("album", albums)))
}

/// The songs of an album that the account can open.
async fn songs_of(pool: &PgPool, caller: &Caller, album: Uuid) -> sqlx::Result<Vec<Node>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT e.id FROM entities e LEFT JOIN music_tracks t ON t.id=e.id
         WHERE e.parent_id=$1 AND e.kind='track' AND e.available
         ORDER BY t.disc_number,t.track_number NULLS LAST,e.sort_title,e.id",
    )
    .bind(album)
    .fetch_all(pool)
    .await?;
    songs::songs(pool, caller, &ids).await
}

pub(super) async fn album(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let id = params.id("id")?;
    let found = songs::albums(pool, caller, &[id], true).await?.pop();
    let album = found.ok_or(Refusal::Missing)?;
    let songs = songs_of(pool, caller, id).await?;
    Ok(Node::new().one("album", album.many("song", songs)))
}

pub(super) async fn song(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let found = songs::songs(pool, caller, &[params.id("id")?]).await?.pop();
    Ok(Node::new().one("song", found.ok_or(Refusal::Missing)?))
}

/// The lyrics of a song, with times when Heya has them.
pub(super) async fn lyrics(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let id = params.id("id")?;
    songs::songs(pool, caller, &[id])
        .await?
        .pop()
        .ok_or(Refusal::Missing)?;
    let lines = caller.heya().lyrics(pool, id).await?;
    let mut found = Vec::new();
    if !lines.is_empty() {
        let synced = lines.iter().all(|(at, _)| at.is_some());
        let lines = lines.into_iter().map(|(at, text)| {
            let at = at.filter(|_| synced);
            Node::new().maybe("start", at).text("value", text)
        });
        // Heya does not know the language.
        let lyrics = Node::new().set("lang", "und").set("synced", synced);
        found.push(lyrics.many("line", lines.collect()));
    }
    let list = Node::new().many("structuredLyrics", found);
    Ok(Node::new().one("lyricsList", list))
}

/// An artist or an album as a folder.
pub(super) async fn directory(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let id = params.id("id")?;
    let (node, children) = match songs::artists(pool, caller, &[id]).await?.pop() {
        Some(artist) => {
            let albums = albums_of(pool, caller, id).await?;
            let children = songs::albums(pool, caller, &albums, false).await?;
            (artist.node(false), children)
        }
        None => {
            let found: Option<(String, Uuid)> = sqlx::query_as(
                "SELECT e.display_title,e.parent_id FROM entities e
                 JOIN libraries l ON l.id=e.library_id AND l.kind::text='music'
                 WHERE e.id=$1 AND e.kind='album' AND e.available AND e.library_id=ANY($2)",
            )
            .bind(id)
            .bind(&caller.rights.libraries)
            .fetch_optional(pool)
            .await?;
            let (name, parent) = found.ok_or(Refusal::Missing)?;
            let node = Node::new()
                .set("id", id)
                .set("parent", parent)
                .set("name", name);
            (node, songs_of(pool, caller, id).await?)
        }
    };
    Ok(Node::new().one("directory", node.many("child", children)))
}

pub(super) async fn genres(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT d.value,count(*) FILTER (WHERE e.kind='track'),count(*) FILTER (WHERE e.kind='album')
         FROM entities_details d JOIN entities e ON e.id=d.entity_id
         WHERE d.key='genre' AND octet_length(d.value)<=2500 AND e.library_id=ANY($1)
           AND e.kind IN ('album','track') AND e.available
         GROUP BY d.value ORDER BY d.value COLLATE \"C\"",
    )
    .bind(&libraries)
    .fetch_all(pool)
    .await?;
    let entry = |(name, songs, albums): (String, i64, i64)| {
        Node::new()
            .set("songCount", songs)
            .set("albumCount", albums)
            .text("value", name)
    };
    let genres = rows.into_iter().map(entry).collect();
    Ok(Node::new().one("genres", Node::new().many("genre", genres)))
}

/// Albums of `$1`, `$3` of them after the first `$2`.
macro_rules! albums {
    ($join:literal, $where:literal, $order:literal) => {
        concat!(
            "SELECT e.id FROM entities e ",
            $join,
            " WHERE e.library_id=ANY($1) AND e.kind='album' AND e.available ",
            $where,
            " ORDER BY ",
            $order,
            ",e.id OFFSET $2 LIMIT $3"
        )
    };
}

/// Albums by the songs in them that the account `$4` played.
macro_rules! played {
    ($order:literal) => {
        concat!(
            "SELECT t.parent_id FROM entity_progress p JOIN entities t ON t.id=p.entity_id
             WHERE p.account_id=$4 AND p.play_count>0 AND t.kind='track' AND t.available
               AND t.library_id=ANY($1) GROUP BY t.parent_id ORDER BY ",
            $order,
            " DESC,t.parent_id OFFSET $2 LIMIT $3"
        )
    };
}

pub(super) async fn album_list(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    tagged: bool,
) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let offset = params.number("offset", 0, i64::MAX)?;
    let limit = params.number("size", 10, PAGE)?;
    let account = caller.rights.account;
    let page = |sql: &'static str| {
        sqlx::query_scalar::<_, Uuid>(sql)
            .bind(&libraries)
            .bind(offset)
            .bind(limit)
    };
    let ids = match params.need("type")? {
        "newest" => page(albums!("", "", "e.added_at DESC")),
        "alphabeticalByName" => page(albums!("", "", "e.sort_title")),
        "alphabeticalByArtist" => page(albums!(
            "JOIN entities a ON a.id=e.parent_id",
            "",
            "a.sort_title,a.id,e.sort_title"
        )),
        // Heya's own ratings are thumbs, so this is what others say.
        "highest" => page(albums!("", "AND e.rating IS NOT NULL", "e.rating DESC")),
        "random" => page(albums!("", "", "random()")),
        "starred" => page(albums!(
            "JOIN list_items i ON i.entity_id=e.id
             JOIN lists s ON s.id=i.list_id AND s.account_id=$4 AND s.type='loved'",
            "",
            "i.id DESC"
        ))
        .bind(account),
        "frequent" => page(played!("sum(p.play_count)")).bind(account),
        "recent" => page(played!("max(p.last_played_at)")).bind(account),
        "byGenre" => page(albums!(
            "",
            "AND EXISTS(SELECT FROM entities_details d WHERE d.entity_id=e.id AND d.key='genre'
                AND octet_length(d.value)<=2500 AND d.value=heya_genre($4))",
            "e.sort_title"
        ))
        .bind(params.need("genre")?),
        "byYear" => {
            let year = |name| -> Answer<i32> {
                params.need(name)?;
                let year = params.number(name, 0, 9999)?;
                Ok(i32::try_from(year).unwrap_or_default())
            };
            let (from, to) = (year("fromYear")?, year("toYear")?);
            // The later year first asks for the newest first.
            let sql = if from <= to {
                albums!(
                    "",
                    "AND coalesce(EXTRACT(year FROM e.release_date)::integer,e.year)
                         BETWEEN least($4,$5) AND greatest($4,$5)",
                    "coalesce(EXTRACT(year FROM e.release_date)::integer,e.year)"
                )
            } else {
                albums!(
                    "",
                    "AND coalesce(EXTRACT(year FROM e.release_date)::integer,e.year)
                         BETWEEN least($4,$5) AND greatest($4,$5)",
                    "coalesce(EXTRACT(year FROM e.release_date)::integer,e.year) DESC"
                )
            };
            page(sql).bind(from).bind(to)
        }
        _ => return Err(Refusal::Invalid("Heya does not know this type of list.")),
    }
    .fetch_all(pool)
    .await?;
    let albums = songs::albums(pool, caller, &ids, tagged).await?;
    let name = if tagged { "albumList2" } else { "albumList" };
    Ok(Node::new().one(name, Node::new().many("album", albums)))
}

pub(super) async fn random_songs(pool: &PgPool, caller: &Caller, params: &Params) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let limit = params.number("size", 10, PAGE)?;
    let mut sql = QueryBuilder::<Postgres>::new("SELECT e.id FROM entities e");
    let (from, to) = (params.get("fromYear"), params.get("toYear"));
    if from.or(to).is_some() {
        sql.push(" JOIN entities b ON b.id=e.parent_id AND coalesce(b.year,e.year) BETWEEN ")
            .push_bind(params.number("fromYear", 0, 9999)? as i32)
            .push(" AND ")
            .push_bind(params.number("toYear", 9999, 9999)? as i32);
    }
    sql.push(" WHERE e.kind='track' AND e.available AND e.library_id=ANY(")
        .push_bind(&libraries)
        .push(")");
    if let Some(genre) = params.get("genre") {
        of_genre(&mut sql, genre);
    }
    let ids: Vec<Uuid> = sql
        .push(" ORDER BY random() LIMIT ")
        .push_bind(limit)
        .build_query_scalar()
        .fetch_all(pool)
        .await?;
    let songs = songs::songs(pool, caller, &ids).await?;
    Ok(Node::new().one("randomSongs", Node::new().many("song", songs)))
}

fn of_genre(sql: &mut QueryBuilder<Postgres>, genre: &str) {
    sql.push(
        " AND EXISTS(SELECT FROM entities_details d WHERE d.entity_id=e.id AND d.key='genre'
           AND octet_length(d.value)<=2500 AND d.value=heya_genre(",
    )
    .push_bind(genre)
    .push("))");
}

pub(super) async fn songs_by_genre(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let mut sql = QueryBuilder::<Postgres>::new(
        "SELECT e.id FROM entities e WHERE e.kind='track' AND e.available AND e.library_id=ANY(",
    );
    sql.push_bind(&libraries).push(")");
    of_genre(&mut sql, params.need("genre")?);
    let ids: Vec<Uuid> = sql
        .push(" ORDER BY e.sort_title,e.id OFFSET ")
        .push_bind(params.number("offset", 0, i64::MAX)?)
        .push(" LIMIT ")
        .push_bind(params.number("count", 10, PAGE)?)
        .build_query_scalar()
        .fetch_all(pool)
        .await?;
    let songs = songs::songs(pool, caller, &ids).await?;
    Ok(Node::new().one("songsByGenre", Node::new().many("song", songs)))
}

/// One page of everything of a kind, library after library. Each library is read
/// from its own index, which has this order.
async fn walk(
    pool: &PgPool,
    libraries: &[Uuid],
    kind: &str,
    mut offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    let mut found: Vec<Uuid> = Vec::new();
    for (place, library) in libraries.iter().enumerate() {
        let left = limit - i64::try_from(found.len()).unwrap_or(limit);
        if left <= 0 {
            break;
        }
        let page: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM entities WHERE library_id=$1 AND kind=$2 AND available
             ORDER BY id OFFSET $3 LIMIT $4",
        )
        .bind(library)
        .bind(kind)
        .bind(offset)
        .bind(left)
        .fetch_all(pool)
        .await?;
        if !page.is_empty() {
            offset = 0;
            found.extend(page);
        } else if offset > 0 && place + 1 < libraries.len() {
            // The page starts in a later library.
            let here: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM entities WHERE library_id=$1 AND kind=$2 AND available",
            )
            .bind(library)
            .bind(kind)
            .fetch_one(pool)
            .await?;
            offset = (offset - here).max(0);
        }
    }
    Ok(found)
}

/// What an app sends to get everything: nothing, a pair of quotation marks or a
/// star.
fn wanted(query: &str) -> Option<&str> {
    let text = query.trim().trim_matches('"').trim();
    (!text.is_empty() && text != "*").then_some(text)
}

fn like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Titles that have every word, the ones that are or start with the text first.
async fn matching(
    pool: &PgPool,
    libraries: &[Uuid],
    kind: &str,
    words: &[String],
    text: &str,
    offset: i64,
    limit: i64,
) -> sqlx::Result<Vec<Uuid>> {
    if limit == 0 || words.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = QueryBuilder::<Postgres>::new("SELECT e.id FROM entities e WHERE e.kind=");
    sql.push_bind(kind)
        .push(" AND e.available AND e.library_id=ANY(")
        .push_bind(libraries)
        .push(")");
    for word in words {
        sql.push(" AND e.search_terms LIKE ")
            .push_bind(format!("%{}%", like(word)));
    }
    sql.push(" ORDER BY e.search_title=heya_search_title(")
        .push_bind(text)
        .push(") DESC,starts_with(e.search_title,heya_search_title(")
        .push_bind(text)
        .push(")) DESC,e.sort_title,e.id OFFSET ")
        .push_bind(offset)
        .push(" LIMIT ")
        .push_bind(limit)
        .build_query_scalar()
        .fetch_all(pool)
        .await
}

pub(super) async fn search(
    pool: &PgPool,
    caller: &Caller,
    params: &Params,
    tagged: bool,
) -> Answer<Node> {
    let libraries = chosen(pool, caller, params).await?;
    let text = wanted(params.get("query").unwrap_or_default());
    if text.is_some_and(|text| text.contains('\0') || text.len() > 1000) {
        return Err(Refusal::Invalid("The query is not valid."));
    }
    let words: Vec<String> = match text {
        Some(text) => sqlx::query_scalar::<_, String>("SELECT heya_search_fold($1)")
            .bind(text)
            .fetch_one(pool)
            .await?
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
        None => Vec::new(),
    };
    let page = |count: &'static str, start: &'static str| -> Answer<(i64, i64)> {
        Ok((
            params.number(start, 0, i64::MAX)?,
            params.number(count, 20, SEARCH)?,
        ))
    };
    let (artists, albums, songs) = (
        page("artistCount", "artistOffset")?,
        page("albumCount", "albumOffset")?,
        page("songCount", "songOffset")?,
    );
    let (libraries, words) = (libraries.as_slice(), words.as_slice());
    let find = |kind: &'static str, (offset, limit): (i64, i64)| async move {
        match text {
            Some(text) => matching(pool, libraries, kind, words, text, offset, limit).await,
            None => walk(pool, libraries, kind, offset, limit).await,
        }
    };
    let (artists, albums, songs) = tokio::try_join!(
        async { songs::artists(pool, caller, &find("artist", artists).await?).await },
        async { songs::albums(pool, caller, &find("album", albums).await?, tagged).await },
        async { songs::songs(pool, caller, &find("track", songs).await?).await },
    )?;
    let artists = artists.into_iter().map(|a| a.node(tagged)).collect();
    let content = Node::new()
        .many("artist", artists)
        .many("album", albums)
        .many("song", songs);
    let name = if tagged {
        "searchResult3"
    } else {
        "searchResult2"
    };
    Ok(Node::new().one(name, content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_search_means_everything() {
        for query in ["", "\"\"", " ", "*", "\" \""] {
            assert_eq!(wanted(query), None);
        }
        assert_eq!(wanted(" \"abba\" "), Some("abba"));
        assert_eq!(like("50%_\\"), "50\\%\\_\\\\");
    }

    #[test]
    fn a_folder_has_a_number_that_fits_32_bits() {
        let library = Library {
            id: Uuid::from_u128(u128::MAX),
            name: String::new(),
        };
        assert_eq!(library.number(), i64::from(i32::MAX));
    }
}
