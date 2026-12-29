use super::*;
use ::server::http::client::browse::media::*;
impl Screen {
    pub(super) async fn music_album_preview(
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
    pub(super) async fn music_artist_section(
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
    pub(super) async fn music_artists(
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
    pub(super) async fn music_part(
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
            "SELECT t.id FROM account_items p JOIN entities t ON p.position_unit IS NOT NULL AND t.id=p.entity_id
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
