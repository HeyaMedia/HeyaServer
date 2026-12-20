//! Music and reading screens select bounded rows independently of Home.
use super::*;

#[derive(Serialize, JsonSchema)]
struct MediaShelf {
    title: &'static str,
    shelf: &'static str,
    total: i64,
    more: MediaDestination,
}

#[derive(Serialize, JsonSchema)]
struct MediaDestination {
    view: &'static str,
    group: &'static str,
    sort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    library_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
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

impl Page {
    pub(super) async fn music(
        &mut self, pool: &PgPool, user: Uuid, libs: &[Uuid], f: &Browse,
    ) -> Result<(), ApiError> {
        let (artists, albums, songs): (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE kind='artist'),count(*) FILTER (WHERE kind='album'),
                    count(*) FILTER (WHERE kind='track')
             FROM browse_item WHERE library_id=ANY($1) AND kind IN ('artist','album','track')",
        ).bind(libs).fetch_one(pool).await?;
        let (top_genre, genre_artists) = sqlx::query_as::<_, (String, i64)>(
            "SELECT genre,count(DISTINCT b.id) n FROM browse_item b CROSS JOIN unnest(b.genres) AS genre
             WHERE library_id=ANY($1) AND kind='artist' AND genre<>'' GROUP BY genre
             ORDER BY n DESC,genre LIMIT 1",
        ).bind(libs).fetch_optional(pool).await?.unzip();
        let shuffle: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM browse_item t JOIN media_source s ON s.item_id=t.id
             JOIN library_file file ON file.id=s.file_id
             WHERE t.library_id=ANY($1) AND t.kind='track' AND file.missing_since IS NULL
               AND NOT file.retired AND NOT (file.probe ? 'error')
               AND file.probe->>'encrypted' IS DISTINCT FROM 'true')",
        ).bind(libs).fetch_one(pool).await?;
        let radio_seed = sqlx::query_scalar(
            "SELECT t.id FROM media_progress p JOIN browse_item t ON t.id=p.item_id
             WHERE p.account_id=$1 AND t.kind='track' AND t.library_id=ANY($2)
               AND p.reading_state#>>'{music,last_played_at}' IS NOT NULL
               AND EXISTS(SELECT FROM media_source s JOIN library_file file ON file.id=s.file_id
                   WHERE s.item_id=t.id AND file.missing_since IS NULL AND NOT file.retired
                   AND NOT (file.probe ? 'error') AND file.probe->>'encrypted' IS DISTINCT FROM 'true')
             ORDER BY (p.reading_state#>>'{music,last_played_at}')::timestamptz DESC,t.id LIMIT 1",
        ).bind(user).bind(libs).fetch_optional(pool).await?;
        let mut sections = Vec::new();
        if albums > 0 {
            self.put("releases", sqlx::query_scalar(
                "SELECT b.id FROM browse_item b JOIN browse_item a ON a.id=b.parent_id
                 AND a.library_id=b.library_id AND a.kind='artist'
                 WHERE b.kind='album' AND b.library_id=ANY($1)
                 ORDER BY b.added_at DESC,b.id DESC LIMIT 16",
            ).bind(libs).fetch_all(pool).await?);
            sections.push(MediaShelf {
                title: "Recently added", shelf: "releases", total: albums,
                more: MediaDestination { view: "library", group: "albums", sort: "added", library_id: f.library_id },
            });
        }
        if artists > 0 {
            let ranked: Vec<(Uuid, i64)> = sqlx::query_as(concat!(
                "WITH viewer AS (SELECT $1::uuid AS account_id), listens AS (",
                include_str!("../music_counts.sql"),
                ") SELECT b.id,count(*) OVER () FROM listens l JOIN browse_item b ON b.id=l.id
                 WHERE b.kind='artist' AND b.library_id=ANY($2) AND l.plays>0
                 ORDER BY l.plays DESC,b.id DESC LIMIT 16",
            )).bind(user).bind(libs).fetch_all(pool).await?;
            let recent: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM browse_item WHERE kind='artist' AND library_id=ANY($1)
                 ORDER BY added_at DESC,id DESC LIMIT 16",
            ).bind(libs).fetch_all(pool).await?;
            let sidebar = sqlx::query_scalar(
                "SELECT id FROM (
                    SELECT a.id,0 AS priority,max(p.updated_at) AS played,NULL::bigint AS n
                    FROM media_progress p JOIN browse_item t ON t.id=p.item_id
                    JOIN browse_item b ON b.id=t.parent_id AND b.library_id=t.library_id AND b.kind='album'
                    JOIN browse_item a ON a.id=b.parent_id AND a.library_id=t.library_id AND a.kind='artist'
                    WHERE p.account_id=$1 AND t.kind='track' AND t.library_id=ANY($2) GROUP BY a.id
                    UNION ALL SELECT id,1,NULL,n FROM unnest($3::uuid[]) WITH ORDINALITY AS r(id,n)
                 ) candidates GROUP BY id ORDER BY min(priority),max(played) DESC NULLS LAST,min(n),id LIMIT 4",
            ).bind(user).bind(libs).bind(&recent).fetch_all(pool).await?;
            self.put("sidebar_artists", sidebar);
            let (title, total, sort, ids) = if let Some((_, total)) = ranked.first() {
                ("Most played", *total, "plays", ranked.iter().map(|r| r.0).collect())
            } else {
                ("Artists", artists, "added", recent)
            };
            self.put("artists", ids);
            sections.push(MediaShelf {
                title, shelf: "artists", total,
                more: MediaDestination { view: "library", group: "music", sort, library_id: f.library_id },
            });
        }
        self.music = Some(Music {
            artists, albums, songs, shuffle, radio_seed, top_genre,
            genre_artists: genre_artists.unwrap_or(0), sections,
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
        self.restart = item.kind == "audiobook" && item.playable == Some(true) && (active || finished);
        self.primary = match &item.next {
            Some(progress::NextItem::Chapter(chapter)) => {
                Some(if chapter.position > 0 { "resume" } else if finished { "replay" } else { "play" })
            }
            _ if item.display.has_reader() => Some(if active { "continue" } else { "read" }),
            _ => None,
        };
    }
}

impl Page {
    pub(super) async fn reading_shelf(
        &mut self, pool: &PgPool, libs: &[Uuid], f: &Browse, id: Uuid, kind: &str,
    ) -> Result<(), ApiError> {
        let (title, group) = if kind == "book" { ("More books", "books") }
            else { ("More audiobooks", "audiobooks") };
        let (total, ids): (i64, Vec<Uuid>) = sqlx::query_as(
            "WITH others AS NOT MATERIALIZED (
                SELECT id,added_at FROM browse_item WHERE library_id=ANY($1) AND kind=$2 AND id<>$3
             ) SELECT count(*),ARRAY(SELECT id FROM others ORDER BY added_at DESC,id DESC LIMIT 12) FROM others",
        ).bind(libs).bind(kind).bind(id).fetch_one(pool).await?;
        let mut sections = Vec::new();
        if total > 0 {
            self.put("more_reading", ids);
            sections.push(MediaShelf {
                shelf: "more_reading", title, total,
                more: MediaDestination { view: "library", group, sort: "added", library_id: f.library_id },
            });
        }
        self.reading = Some(ReadingDetail {
            item_id: id, library_total: total + 1, primary: None, restart: false, sections,
        });
        Ok(())
    }
}
