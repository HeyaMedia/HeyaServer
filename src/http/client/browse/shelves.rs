use super::*;

impl Page {
    pub(super) async fn home(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> Result<(), ApiError> {
        let wants = |id: &str| part.is_none_or(|part| part == id);
        // Hydration can return immediately for an empty library or a new account.
        self.put("featured", Vec::new());
        let kind = part.and_then(|part| home::NEWEST.iter().find(|row| row.0 == part));
        if wants("outline") || wants("shell") || kind.is_some() {
            let mut totals = catalog_totals(pool, libs, copies).await?;
            // A row of films or shows has not read the copies in music, so it
            // cannot say how much music there is. The outline does.
            if matches!(part, Some("movies" | "series" | "anime")) {
                totals.retain(|(kind, _)| {
                    matches!(
                        kind.as_str(),
                        "movie" | "tv" | "anime" | "season" | "episode"
                    )
                });
            }
            self.totals.extend(totals);
        }
        if part == Some("outline") {
            return Ok(());
        }
        if part == Some("banner") {
            return self.home_banner(pool, user, libs, copies).await;
        }
        let kinds: Vec<&str> = match (kind, part) {
            (Some((_, kind)), _) => vec![kind],
            (None, Some("shell")) => vec!["artist"],
            (None, Some(_)) => vec![],
            // The shows of the whole page are ranked with the sidebar's.
            (None, None) => vec!["movie", "artist", "album", "book", "audiobook"],
        };
        if !kinds.is_empty() {
            // Independent limits keep even a library of hundreds of thousands of songs bounded.
            self.shelves
                .extend(home::newest(pool, libs, &kinds, copies.hidden(), 0, 16).await?);
        }
        // The parts do not build on each other, so they are read together: the
        // page then takes about as long as its slowest part. Each fills a page
        // of its own, which is added to this one.
        let history = home::HISTORY.split_at(4);
        let ((), picks, early, late, activity) = tokio::try_join!(
            async {
                if wants("shell") {
                    self.home_shell(pool, user, libs, copies, part.is_none())
                        .await?;
                }
                Ok::<_, ApiError>(())
            },
            Self::home_suggested(pool, user, libs, copies, part),
            Self::home_history(pool, user, libs, copies, part, history.0),
            Self::home_history(pool, user, libs, copies, part, history.1),
            Self::home_activity(pool, user, libs, copies, part),
        )?;
        for page in [picks, early, late, activity] {
            self.shelves.extend(page.shelves);
            self.totals.extend(page.totals);
            self.headings.extend(page.headings);
        }
        Ok(())
    }

    /// Home's suggestions and the best rated titles.
    pub(super) async fn home_suggested(
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> Result<Self, ApiError> {
        let mut page = Self::default();
        page.home_picks(pool, user, libs, copies, part).await?;
        if part.is_none_or(|part| part == "top-rated") {
            let (rated, top) = home::top_rated(pool, libs, copies.hidden(), 0, 16).await?;
            page.totals.insert("top".into(), rated);
            page.put("top", top);
        }
        Ok(page)
    }

    /// Some of Home's album shelves from listening history.
    pub(super) async fn home_history(
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
        shelves: &[(&str, media::MusicAlbumShelf)],
    ) -> Result<Self, ApiError> {
        let mut page = Self::default();
        for (id, shelf) in shelves {
            if part.is_none_or(|part| part == *id)
                && let Some((title, ids, total)) =
                    shelf.preview(pool, user, libs, copies, 16).await?
            {
                let (key, _) = shelf.label();
                page.headings.insert(key, title);
                page.totals.insert(key.into(), total);
                page.put(key, ids);
            }
        }
        Ok(page)
    }

    /// What the account was watching, and what the banner can play.
    pub(super) async fn home_activity(
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        part: Option<&str>,
    ) -> Result<Self, ApiError> {
        let mut page = Self::default();
        if part.is_none_or(|part| part == "watching") {
            page.home_continuing(pool, user, libs).await?;
        }
        if part.is_none() {
            page.home_playable(pool, libs, copies).await?;
            if let Some(choice) = home::banner_choice(pool, user).await? {
                page.banner_picks(pool, user, libs, copies, &choice).await?;
            }
        }
        Ok(page)
    }

    pub(super) async fn home_continuing(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
    ) -> sqlx::Result<()> {
        let continuing =
            progress::continuing(pool, user, libs, &mut self.totals, &home::CONTINUE, 0, 24)
                .await?;
        self.put("continuing", continuing);
        Ok(())
    }

    /// Only the shelves that the account's banner choice looks at.
    pub(super) async fn home_banner(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
    ) -> Result<(), ApiError> {
        match home::banner_choice(pool, user).await?.as_deref() {
            Some("off") => {}
            Some(choice @ ("tonight" | "music")) => {
                self.banner_picks(pool, user, libs, copies, choice).await?;
            }
            Some("for-you") => {
                self.home_picks(pool, user, libs, copies, Some("for-you"))
                    .await?;
                self.put("playable", Vec::new());
            }
            Some("new") => {
                let kinds = ["movie", "tv", "anime"];
                self.shelves
                    // Enough for five banner titles with a backdrop.
                    .extend(home::newest(pool, libs, &kinds, copies.hidden(), 0, 8).await?);
                self.put("playable", Vec::new());
            }
            _ => {
                self.home_continuing(pool, user, libs).await?;
                // Rated titles only fill a banner that progress cannot, and
                // reading them costs more than the rest of it.
                if self.shelves["continuing"].len() < 12 {
                    self.home_playable(pool, libs, copies).await?;
                } else {
                    self.put("playable", Vec::new());
                }
            }
        }
        Ok(())
    }

    /// What the sidebar and the library cards take from Home.
    pub(super) async fn home_shell(
        &mut self,
        pool: &PgPool,
        user: Uuid,
        libs: &[Uuid],
        copies: &copies::Copies,
        newest_shows: bool,
    ) -> Result<(), ApiError> {
        let counts: Vec<(String, i64)> = sqlx::query_as(concat!(
            "SELECT 'saved_'||CASE WHEN b.kind IN ('series','season','episode') THEN 'tv' ELSE b.kind END,count(DISTINCT b.id)
             FROM lists l JOIN list_items m ON m.list_id=l.id JOIN entities b ON b.id=m.entity_id
             WHERE l.account_id=$1 AND l.type='saved' AND b.available AND b.library_id=ANY($2)",
            age_open!("b", "$1"),
            "GROUP BY 1"
        ))
        .bind(user)
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.totals.extend(counts);
        self.home_shows(pool, libs, copies.hidden(), newest_shows)
            .await?;
        let rows: Vec<(String, Vec<Uuid>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT l.id::text,ARRAY(SELECT id FROM entities b WHERE b.available AND b.library_id=l.id{}
             AND b.kind=CASE l.kind WHEN 'movies' THEN 'movie' ELSE 'book' END
             ORDER BY b.added_at DESC,{} DESC NULLS LAST,b.id LIMIT 12)
             FROM libraries l WHERE l.removed_at IS NULL AND l.id=ANY($1)
             AND l.kind IN ('movies','books') ORDER BY l.name LIMIT 36",
            copies.age_condition("b"),
            "b.year",
        )))
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.shelves.extend(rows);
        let recent: Vec<Uuid> = sqlx::query_scalar(
            "SELECT b.id FROM entity_progress p JOIN entities b ON b.id=p.entity_id
             WHERE p.account_id=$1 AND b.available AND b.library_id=ANY($2) AND b.kind='track'
               -- Songs count in time, which lets `entity_progress_listened` answer.
               AND p.position_unit='ms' AND p.last_played_at IS NOT NULL
             ORDER BY p.last_played_at DESC,b.id LIMIT 24",
        )
        .bind(user)
        .bind(libs)
        .fetch_all(pool)
        .await?;
        let side: Vec<Uuid> = sqlx::query_scalar(
            "SELECT artist FROM (
                SELECT album.parent_id AS artist,r.pos
                FROM unnest($1::uuid[]) WITH ORDINALITY AS r(id,pos)
                JOIN entities t ON t.id=r.id AND t.available
                JOIN entities album ON album.id=t.parent_id AND album.available
                UNION ALL
                SELECT id,24+pos FROM unnest($2::uuid[]) WITH ORDINALITY AS a(id,pos)
             ) artists WHERE artist IS NOT NULL GROUP BY artist ORDER BY min(pos) LIMIT 16",
        )
        .bind(&recent)
        .bind(&self.shelves["artist"])
        .fetch_all(pool)
        .await?;
        self.put("sidebar_artists", side);
        self.put("listening", recent);
        Ok(())
    }

    pub(super) async fn home_playable(
        &mut self,
        pool: &PgPool,
        libs: &[Uuid],
        copies: &copies::Copies,
    ) -> sqlx::Result<()> {
        // Pending files get inspected at playback. For a series return one
        // actual episode, so opening Home never loads the entire episode guide.
        let features = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT b.id FROM entities b WHERE b.available AND b.library_id=ANY($1){}
            AND b.kind IN ('movie','episode') AND EXISTS (
              SELECT FROM entity_files s JOIN library_files f ON f.id=s.file_id
              WHERE s.entity_id=b.id AND f.status='ok')
            ORDER BY b.rating DESC NULLS LAST,{} DESC NULLS LAST,b.id LIMIT 12",
            copies.age_condition("b"),
            "b.year",
        )))
        .bind(libs)
        .fetch_all(pool)
        .await?;
        self.put("playable", features);
        Ok(())
    }
}

pub(super) fn start_history(
    sql: &mut QueryBuilder<Postgres>,
    user: Uuid,
    libs: &[Uuid],
    kinds: &[&str],
) {
    const SHOWS: &str = "SELECT root,CASE WHEN watched=total THEN 'watched' ELSE 'in_progress' END,
            fraction,viewed FROM episode_summary WHERE viewed IS NOT NULL";
    let show = |kind: &&str| matches!(*kind, "tv" | "anime");
    let series = kinds.iter().any(show);
    sql.push("WITH viewer AS (SELECT ")
        .push_bind(user)
        .push("::uuid account_id,")
        .push_bind(libs)
        .push("::uuid[] AS libraries), ");
    if series {
        sql.push(include_str!("shows_watched.sql")).push(", ");
    }
    // A list of shows alone needs no episode for itself.
    if series && kinds.iter().all(show) {
        sql.push("history(item_id,state,progress,viewed) AS (")
            .push(SHOWS)
            .push(") ");
        return;
    }
    sql.push("activity AS (SELECT p.entity_id AS item_id, b.parent_id,b.kind,b.library_id,
        CASE WHEN p.finished OR b.kind='track' THEN 'watched' ELSE 'in_progress' END state,
        CASE WHEN p.finished OR b.kind='track' THEN 1.0
        WHEN p.position_unit='percent' THEN p.position::double precision/100
        WHEN p.position_unit='page' THEN (
            SELECT least(1.0,p.position::double precision/nullif(d.value::bigint,0))
            FROM entities_details d WHERE d.entity_id=b.id AND d.key='pages' AND d.value ~ '^[1-9][0-9]{0,9}$'
            ORDER BY d.ordinal LIMIT 1)
        WHEN p.position_unit='ms' AND b.duration_ms>0 THEN
            least(1.0,p.position::double precision/b.duration_ms)
        END progress, CASE WHEN b.kind='track' THEN coalesce(p.last_played_at,p.updated_at)
            ELSE p.updated_at END viewed
        FROM entity_progress p JOIN entities b ON b.id=p.entity_id CROSS JOIN viewer v
        WHERE p.account_id=v.account_id AND b.available AND b.kind<>'series'")
        // Asked once, not for each place.
        .push(crate::rights::age_open!("b", "(SELECT account_id FROM viewer)"))
        .push("
        -- A song has no place; its history is that it was played.
        AND (p.finished OR p.reading_progression>0
            OR CASE WHEN b.kind='track' THEN p.play_count>0 ELSE p.position>0 END)
        AND b.library_id=ANY(")
        .push_bind(libs).push(")");
    // A long listening history is nearly all songs, each of which would be
    // looked up only to be left out again.
    if !kinds.is_empty() && !kinds.contains(&"track") {
        // Said as the index `entity_progress_watched` says it.
        sql.push(" AND NOT p.of_song AND (p.finished OR p.position>0 OR p.reading_progression>0)");
        // So are the episodes for a list of films or books.
        if !kinds.contains(&"episode") && !kinds.contains(&"season") {
            sql.push(" AND p.season_id IS NULL");
        }
    }
    sql.push("), history AS (SELECT item_id,state,progress,viewed FROM activity");
    if series {
        sql.push(" UNION ALL ").push(SHOWS);
    }
    if kinds.contains(&"season") {
        sql.push(
            " UNION ALL SELECT s.id,
            CASE WHEN count(*) FILTER(WHERE a.state='watched')=n.total THEN 'watched' ELSE 'in_progress' END,
            sum(a.progress)/n.total,max(a.viewed)
            FROM activity a JOIN entities s ON s.id=a.parent_id AND s.available AND s.kind='season'
            CROSS JOIN LATERAL (SELECT count(*) total FROM entities e
                WHERE e.parent_id=s.id AND e.available AND e.kind='episode') n
            WHERE a.kind='episode' GROUP BY s.id,n.total",
        );
    }
    sql.push(") ");
}

pub(super) fn row_type(id: &str) -> Option<(&'static [&'static str], &'static str)> {
    Some(match id {
        "movies" => (&["movie"], "Movies"),
        "shows" => (&["tv", "anime"], "Shows"),
        "artists" => (&["artist"], "Artists"),
        "albums" => (&["album"], "Albums"),
        "songs" => (&["track"], "Songs"),
        "books" => (&["book"], "Books"),
        "audiobooks" => (&["audiobook"], "Audiobooks"),
        _ => return None,
    })
}
