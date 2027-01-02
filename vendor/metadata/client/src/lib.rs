#![doc = include_str!("../README.md")]
use api::*;
pub use heya_metadata_api as api;
use reqwest::{RequestBuilder, Response, StatusCode, Url, header};
use serde::de::DeserializeOwned;
mod gather;
mod loopback;

#[cfg(all(test, debug_assertions))]
#[tokio::test]
async fn tests_report_a_refused_host_without_the_url() {
    if std::env::var_os("HEYA_TEST_OUTBOUND_PROBE").is_some() {
        let client = loopback::guard(reqwest::Client::builder().no_proxy())
            .resolve("outside.invalid", "127.0.0.1:1".parse().unwrap())
            .build()
            .unwrap();
        let _ = client.get("http://outside.invalid:1/private").send().await;
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests_report_a_refused_host_without_the_url"])
        .env("HEYA_TEST_LOOPBACK", "1")
        .env("HEYA_TEST_OUTBOUND_PROBE", "1")
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(86), "{message}");
    assert!(message.contains("outside.invalid"));
    assert!(!message.contains("/private"));
}

mod pace;
use gather::Desk;
pub use gather::keep_documents_in;
use pace::Pacer;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
pub use uuid::Uuid;

/// Several callers can wait for one answer, so an error can be cloned.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("invalid metadata server URL")]
    Base,
    #[error("metadata HTTP failure: {0}")]
    Transport(#[source] Arc<reqwest::Error>),
    #[error("metadata error {status} ({code})")]
    Service {
        status: u16,
        code: String,
        request_id: Option<String>,
    },
    #[error("unexpected metadata response")]
    Protocol,
    #[error("deadline reached waiting for metadata request {0}")]
    Timeout(Uuid),
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if e.is_decode() {
            Self::Protocol
        } else {
            Self::Transport(Arc::new(e.without_url()))
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub struct Pending {
    /// Receipt ID within the status route of the operation that returned it.
    pub id: Uuid,
    pub retry_after: Duration,
}

#[derive(Debug)]
pub enum Submission<T = Decision> {
    Complete(T),
    Pending(Pending),
}

/// A revision is meaningful only for the selected language. Use the opaque
/// ETag for conditional reads and preserve the original UUID on a redirect.
#[derive(Debug)]
pub enum Read<T> {
    /// An unsaved linked record is being fetched. Poll with Client::status.
    Pending(Pending),
    Found {
        value: T,
        etag: String,
        fresh: bool,
    },
    Unchanged {
        etag: String,
        fresh: bool,
    },
    Redirect(Uuid),
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// Sends no token. Documents are the same for everybody, and a cache in
    /// between only keeps what was asked for without one.
    open: reqwest::Client,
    base: Url,
    pacer: Arc<Pacer>,
    desk: Arc<Desk>,
    background: bool,
}

impl Client {
    /// Supply the server root, including any deployment prefix.
    pub fn new(base: &str) -> Result<Self> {
        let mut base = Url::parse(base).map_err(|_| Error::Base)?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.has_host()
            || base.query().is_some()
            || base.fragment().is_some()
            || !base.username().is_empty()
            || base.password().is_some()
        {
            return Err(Error::Base);
        }
        if !base.path().ends_with('/') {
            base.path_segments_mut().map_err(|_| Error::Base)?.push("");
        }
        let http = loopback::guard(reqwest::Client::builder())
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        let open = loopback::guard(reqwest::Client::builder())
            .connect_timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        let pacer = Pacer::shared(&base);
        let desk = Desk::shared(&base);
        Ok(Self {
            http,
            open,
            base,
            pacer,
            desk,
            background: false,
        })
    }

    /// Unattended work, such as an import. It keeps places free for what a
    /// person asks for, and is refused here instead of by the service.
    ///
    /// Its questions are gathered for a moment and go out together, and its
    /// records come from complete documents that are read once and kept.
    pub fn background(mut self) -> Self {
        self.background = true;
        self
    }

    /// Find the documents of these records and start to read them. Later reads
    /// of the records and of what belongs to them wait for that, or find it
    /// done. `newest` is for records that changed.
    pub async fn preload(&self, ids: &[Uuid], language: Option<&str>, newest: bool) -> Result<()> {
        gather::preload(self, ids, language, newest).await
    }

    /// The service's limits for this installation and what is open now.
    pub async fn limits(&self) -> Result<api::ClientLimits> {
        get(self, self.http.get(self.url("limits"))).await
    }

    /// Queue places free for this client's lookups, refreshed when old.
    pub async fn lookup_places(&self) -> u32 {
        self.pacer.refresh(self).await;
        self.pacer.places(self.background)
    }

    /// The queue limit, when the service publishes one.
    pub async fn queue_limit(&self) -> Option<u32> {
        self.pacer.refresh(self).await;
        self.pacer.queue_limit()
    }

    /// A refusal by the service that nothing has reported yet: its code and how
    /// long lookups are held. Each hold is returned once.
    pub fn take_refusal(&self) -> Option<(String, Duration)> {
        self.pacer.take_refusal()
    }

    fn url(&self, resource: &str) -> Url {
        // Only static names and parsed UUIDs/integers are ever interpolated.
        self.base
            .join(&format!("v1/{resource}"))
            .expect("validated service root")
    }

    /// The providers that the service does not ask now. A service without this
    /// route names none.
    pub async fn stopped_providers(&self) -> Result<Vec<StoppedProvider>> {
        let response = self
            .http
            .get(self.url("providers/stopped"))
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !response.status().is_success() || !matches!(response.content_length(), Some(1..=16384))
        {
            return Err(Error::Protocol);
        }
        Ok(response.json().await?)
    }

    pub async fn search(&self, query: &Search) -> Result<Vec<Hit>> {
        // One that waits for providers would hold up the others.
        if self.background && (query.saved == Some(true) || query.exact == Some(true)) {
            return gather::search(self, query).await;
        }
        get(self, self.http.get(self.url("search")).query(query)).await
    }
    pub async fn anime_titles(&self, title: &str) -> Result<Vec<AnimeTitle>> {
        get(
            self,
            self.http
                .get(self.url("anime/titles"))
                .query(&[("q", title)]),
        )
        .await
    }
    pub async fn recording_matches(&self, id: Uuid) -> Result<Vec<RecordingMatch>> {
        get(
            self,
            self.http.get(self.url(&format!("catalog/{id}/recordings"))),
        )
        .await
    }
    /// The saved editions of the album behind a release or release group, for
    /// an album with this many songs.
    pub async fn editions(&self, id: Uuid, songs: usize) -> Result<ReleaseEditions> {
        get(
            self,
            self.http
                .get(self.url(&format!("catalog/{id}/editions")))
                .query(&[("songs", songs)]),
        )
        .await
    }
    /// Other recordings of a recording's artist with one of the titles.
    pub async fn versions(&self, id: Uuid, title: &str, also: &str) -> Result<RecordingVersions> {
        get(
            self,
            self.http
                .get(self.url(&format!("catalog/{id}/versions")))
                .query(&[("title", title), ("also", also)]),
        )
        .await
    }
    /// The MusicBrainz releases with a barcode.
    pub async fn barcode(&self, code: &str) -> Result<BarcodeReleases> {
        get(
            self,
            self.http.get(self.url(&format!("catalog/barcode/{code}"))),
        )
        .await
    }
    /// The editions of up to 50 albums in one request. An album whose hash
    /// still holds is answered `unchanged`, and one that did not fit in the
    /// answer has the status 413.
    pub async fn editions_of(&self, albums: Vec<EditionsAsk>) -> Result<Vec<EditionsAnswer>> {
        let asked = albums.len();
        let request = self
            .http
            .post(self.url("exchange"))
            .timeout(Duration::from_secs(120))
            .json(&Exchange {
                editions: albums,
                ..Default::default()
            });
        let page: ExchangePage = get(self, request).await?;
        if page.editions.len() != asked {
            return Err(Error::Protocol);
        }
        Ok(page.editions)
    }
    /// [`Self::search_editions`] for up to 50 albums in one request.
    pub async fn search_editions_of(&self, albums: Vec<Uuid>) -> Result<Vec<EditionsSearch>> {
        let asked = albums.len();
        let request = self
            .http
            .post(self.url("exchange"))
            .timeout(Duration::from_secs(120))
            .json(&Exchange {
                store_searches: albums,
                ..Default::default()
            });
        let page: ExchangePage = get(self, request).await?;
        if page.store_searches.len() != asked {
            return Err(Error::Protocol);
        }
        Ok(page.store_searches)
    }
    /// Have Deezer searched for further editions of this album. Ask again
    /// while the state is pending.
    pub async fn search_editions(&self, id: Uuid) -> Result<EditionsSearch> {
        let path = format!("catalog/{id}/editions/search");
        get(self, self.http.post(self.url(&path))).await
    }
    pub async fn discover(&self, query: &Discovery) -> Result<Submission> {
        submit(self, self.http.post(self.url("discoveries")).json(query)).await
    }
    /// A pending lookup is tracked with lookup_status or lookup_results.
    pub async fn lookup(&self, input: &Lookup) -> Result<Submission<LookupResult>> {
        // Without a place the service still answers what needs no new
        // provider request. The rest fails as `needs_place`.
        let place = self.pacer.place(self).await?;
        if self.background {
            return gather::lookup(self, input, place.is_none()).await;
        }
        let mut request = self.http.post(self.url("lookups")).json(input);
        if place.is_none() {
            request = request.header("heya-queue", "none");
        }
        submit(self, request).await
    }
    /// Ask only for what the service can answer without a new provider request.
    /// The rest fails as `needs_place`, and no queue place is taken.
    pub async fn lookup_known(&self, input: &Lookup) -> Result<Submission<LookupResult>> {
        gather::lookup(self, input, true).await
    }
    /// Submit an edition or recording through the same lookup and change feed.
    pub async fn lookup_book(
        &self,
        key: Uuid,
        book: &BookLookup,
    ) -> Result<Submission<LookupResult>> {
        let evidence = book.discovery().ok_or(Error::Protocol)?;
        self.lookup(&Lookup {
            key,
            evidence,
            candidate: None,
            entity_id: None,
            sections: Vec::new(),
        })
        .await
    }
    pub async fn lookup_status(&self, id: Uuid) -> Result<LookupResult> {
        if self.background {
            return gather::receipt(self, id).await;
        }
        get(self, self.http.get(self.url(&format!("lookups/{id}")))).await
    }
    /// Ask for up to 64 receipts together. A missing result means the caller
    /// should repeat the original question. Never mistake an error for expiry.
    pub async fn lookup_results(&self, ids: &[Uuid]) -> Result<Vec<Option<LookupResult>>> {
        if !(1..=64).contains(&ids.len()) || ids.iter().any(Uuid::is_nil) {
            return Err(Error::Protocol);
        }
        let request = self
            .http
            .post(self.url("exchange"))
            .timeout(Duration::from_secs(120))
            .json(&Exchange {
                receipts: ids.to_vec(),
                ..Default::default()
            });
        let page: ExchangePage = get(self, request).await?;
        if page.receipts.len() != ids.len() {
            return Err(Error::Protocol);
        }
        let mut results = Vec::with_capacity(ids.len());
        for (answer, id) in page.receipts.into_iter().zip(ids) {
            match (answer.status, answer.result) {
                (200, Some(result)) if result.request_id == *id => results.push(Some(result)),
                (404, None) if answer.code.as_deref() == Some("request_not_found") => {
                    results.push(None)
                }
                (status, None) if status >= 400 => {
                    return Err(gather::refused(self, status, answer.code));
                }
                _ => return Err(Error::Protocol),
            }
        }
        self.desk
            .forget(results.iter().flatten().filter_map(|r| r.entity_id));
        Ok(results)
    }
    pub async fn resolve(&self, candidate: Uuid) -> Result<Submission> {
        submit(
            self,
            self.http
                .post(self.url("resolutions"))
                .json(&Selection { candidate }),
        )
        .await
    }
    pub async fn ensure(
        &self,
        id: Uuid,
        section: &str,
        language: Option<&str>,
    ) -> Result<Submission> {
        let req = self
            .http
            .post(self.url(&format!("catalog/{id}/ensure")))
            .query(&[("section", section)]);
        submit(self, with_locale(req, language)).await
    }
    /// Unknown or expired receipts are omitted. Keep the IDs private.
    pub async fn statuses(
        &self,
        ids: &[Uuid],
    ) -> Result<std::collections::BTreeMap<Uuid, Progress>> {
        if !(1..=32).contains(&ids.len()) || ids.iter().any(Uuid::is_nil) {
            return Err(Error::Protocol);
        }
        get(self, self.http.post(self.url("requests/batch")).json(ids)).await
    }

    pub async fn status(&self, id: Uuid) -> Result<Progress> {
        get(self, self.http.get(self.url(&format!("requests/{id}")))).await
    }

    /// Wait for a provider receipt from a record read, discovery, resolution or ensure.
    /// For durable lookups use lookup_status or lookup_results.
    /// Missing and failed outcomes are returned unchanged. Nothing is resubmitted.
    pub async fn wait(&self, receipt: &Pending, budget: Duration) -> Result<Progress> {
        let poll = async {
            loop {
                tokio::time::sleep(receipt.retry_after.max(Duration::from_secs(1))).await;
                let state = self.status(receipt.id).await?;
                match state.state.as_str() {
                    "queued" | "running" => continue,
                    "ready" | "missing" | "failed" => return Ok(state),
                    _ => return Err(Error::Protocol),
                }
            }
        };
        tokio::time::timeout(budget, poll)
            .await
            .map_err(|_| Error::Timeout(receipt.id))?
    }
    pub async fn record(
        &self,
        id: Uuid,
        language: Option<&str>,
        etag: Option<&str>,
    ) -> Result<Read<Edition>> {
        if let Some(found) = gather::record(self, id, language, etag).await? {
            return Ok(found);
        }
        read(
            self,
            with_locale(self.http.get(self.url(&format!("catalog/{id}"))), language),
            etag,
            self.base.path(),
        )
        .await
    }
    pub async fn sources(&self, id: Uuid, language: Option<&str>) -> Result<Explanation> {
        get(
            self,
            with_locale(
                self.http.get(self.url(&format!("catalog/{id}/sources"))),
                language,
            ),
        )
        .await
    }
    pub async fn links(&self, id: Uuid, query: &LinkQuery) -> Result<LinkPage> {
        if let Some(page) = gather::links(self, id, query).await? {
            return Ok(page);
        }
        get(
            self,
            self.http
                .get(self.url(&format!("catalog/{id}/links")))
                .query(query),
        )
        .await
    }
    /// Every collection with its viewing orders. Send the ETag of the last
    /// answer, as they rarely change.
    pub async fn viewing_orders(&self, etag: Option<&str>) -> Result<Read<ViewingOrders>> {
        read(
            self,
            self.http.get(self.url("viewing-orders")),
            etag,
            self.base.path(),
        )
        .await
    }
    pub async fn discography(&self, artist: Uuid) -> Result<Discography> {
        get(
            self,
            self.http
                .get(self.url(&format!("catalog/{artist}/discography"))),
        )
        .await
    }
    /// Band members and groups of one artist, from saved and mirrored data.
    pub async fn memberships(&self, artist: Uuid) -> Result<ArtistMemberships> {
        get(
            self,
            self.http
                .get(self.url(&format!("artists/{artist}/memberships"))),
        )
        .await
    }
    /// Whether an album record is this artist's, among several of one name.
    pub async fn move_proof(&self, artist: Uuid, record: Uuid) -> Result<MoveProof> {
        get(
            self,
            self.http
                .get(self.url(&format!("artists/{artist}/move-proof?record={record}"))),
        )
        .await
    }
    /// The artists named `name` that share a credit with this artist.
    pub async fn guests(&self, artist: Uuid, name: &str) -> Result<ArtistGuests> {
        get(
            self,
            self.http
                .get(self.url(&format!("artists/{artist}/guests")))
                .query(&[("name", name)]),
        )
        .await
    }
    /// Official videos of one artist, from the mirror.
    /// Ask only when somebody opens the artist. See `ArtistConcerts::reading`.
    pub async fn concerts(&self, artist: Uuid) -> Result<ArtistConcerts> {
        get(
            self,
            self.http
                .get(self.url(&format!("artists/{artist}/concerts"))),
        )
        .await
    }
    /// What links an item to others, such as the soundtracks of a film.
    pub async fn facts(&self, item: Uuid) -> Result<ItemFacts> {
        get(
            self,
            self.http.get(self.url(&format!("items/{item}/facts"))),
        )
        .await
    }
    /// Titles of music papers that name one artist.
    pub async fn news(&self, artist: Uuid) -> Result<ArtistNews> {
        get(
            self,
            self.http.get(self.url(&format!("artists/{artist}/news"))),
        )
        .await
    }
    pub async fn music_videos(
        &self,
        artist: Uuid,
        offset: usize,
    ) -> Result<heya_metadata_api::MusicVideoCatalog> {
        get(
            self,
            self.http
                .get(self.url(&format!("artists/{artist}/music-videos")))
                .query(&[("offset", offset)]),
        )
        .await
    }

    pub async fn videos(&self, artist: Uuid) -> Result<ArtistVideos> {
        get(
            self,
            self.http.get(self.url(&format!("artists/{artist}/videos"))),
        )
        .await
    }
    pub async fn bulk(&self, request: &CatalogBulk) -> Result<CatalogBulkPage> {
        if self.background {
            return gather::bulk(self, request).await;
        }
        self.bulk_direct(request).await
    }
    /// The names of up to 500 songs and albums in another script than their
    /// title. An unknown ID and any other kind of item are left out.
    pub async fn other_names(&self, ids: Vec<Uuid>) -> Result<Vec<ItemNames>> {
        get(
            self,
            self.http
                .post(self.url("catalog/names"))
                .json(&NameIds { ids }),
        )
        .await
    }

    /// Only the genres of up to 500 items. An unknown ID is left out.
    pub async fn genres(&self, ids: Vec<Uuid>) -> Result<Vec<ItemGenres>> {
        get(
            self,
            self.http
                .post(self.url("catalog/genres"))
                .json(&GenreIds { ids }),
        )
        .await
    }
    /// Those of up to 500 items that are songs a shop calls explicit.
    pub async fn explicit(&self, ids: Vec<Uuid>) -> Result<Vec<Uuid>> {
        get(
            self,
            self.http
                .post(self.url("catalog/explicit"))
                .json(&GenreIds { ids }),
        )
        .await
    }
    /// Read these records by themselves. For single changes of records that
    /// the caller has already: the document of an artist can hold thousands.
    pub async fn changed(&self, request: &CatalogBulk) -> Result<CatalogBulkPage> {
        gather::directly(self, request.ids.clone(), request).await
    }
    async fn bulk_direct(&self, request: &CatalogBulk) -> Result<CatalogBulkPage> {
        get(self, self.http.post(self.url("catalog/bulk")).json(request)).await
    }
    /// The series that release groups and releases are part of, by MusicBrainz ID.
    pub async fn album_series(&self, albums: Vec<Uuid>) -> Result<Vec<AlbumSeries>> {
        get(
            self,
            self.http
                .post(self.url("catalog/album-series"))
                .json(&SeriesRequest { albums }),
        )
        .await
    }
    /// Credits of recordings and releases, by MusicBrainz ID.
    pub async fn credits(&self, request: &CreditRequest) -> Result<CreditPage> {
        get(
            self,
            self.http.post(self.url("catalog/credits")).json(request),
        )
        .await
    }
    /// The versions, remixes and samples of up to 8 recordings.
    pub async fn song_families(
        &self,
        request: &FamilyRequest,
    ) -> Result<BTreeMap<Uuid, SongFamily>> {
        get(
            self,
            self.http
                .post(self.url("catalog/song-families"))
                .json(request),
        )
        .await
    }
    pub async fn batch(&self, batch: &Batch) -> Result<Vec<BatchStatus>> {
        get(self, self.http.post(self.url("batch")).json(batch)).await
    }
    pub async fn changes(&self, cursor: &Cursor) -> Result<ChangePage> {
        let page: ChangePage = get(self, self.http.get(self.url("changes")).query(cursor)).await?;
        self.desk.forget(page.changes.iter().map(|c| c.entity_id));
        Ok(page)
    }
    pub async fn movie(
        &self,
        id: i64,
        language: Option<&str>,
        etag: Option<&str>,
    ) -> Result<Read<Snapshot>> {
        read(
            self,
            with_locale(
                self.http.get(self.url(&format!("movies/tmdb/{id}"))),
                language,
            ),
            etag,
            self.base.path(),
        )
        .await
    }
    pub async fn ensure_movie(
        &self,
        id: i64,
        language: Option<&str>,
    ) -> Result<Submission<Snapshot>> {
        submit(
            self,
            with_locale(
                self.http
                    .post(self.url(&format!("movies/tmdb/{id}/ensure"))),
                language,
            ),
        )
        .await
    }
}

fn with_locale(req: RequestBuilder, language: Option<&str>) -> RequestBuilder {
    match language {
        Some(lang) => req.query(&[("language", lang)]),
        None => req,
    }
}

/// Unattended work waits when it asked too often, and goes on. A person is
/// told at once.
async fn checked(client: &Client, req: RequestBuilder) -> Result<Response> {
    // The pacer holds all requests together. Unattended work comes back after
    // that, a person learns of it.
    for _ in 0..12 {
        let Some(again) = req.try_clone().filter(|_| client.background) else {
            break;
        };
        match once(client, again).await {
            Err(Error::Service { code, .. }) if code == pace::TOO_MANY => {}
            other => return other,
        }
    }
    once(client, req).await
}

/// One request. A refusal comes with the seconds to wait.
async fn once(client: &Client, req: RequestBuilder) -> Result<Response> {
    let Some(_slot) = client.pacer.slot(client.background).await else {
        return Err(Error::Service {
            status: 429,
            code: pace::TOO_MANY.into(),
            request_id: None,
        });
    };
    let res = req.send().await?;
    client.pacer.observe(res.headers());
    if res.status().is_client_error() || res.status().is_server_error() {
        let status = res.status().as_u16();
        let request_id = value(&res, "x-request-id").map(str::to_owned);
        let retry_after = value(&res, "retry-after").and_then(|s| s.parse().ok());
        // A proxy in front of the service refuses in its own words.
        let unread = if status == 429 {
            pace::TOO_MANY
        } else {
            "invalid_response"
        };
        let code = res
            .json::<Problem>()
            .await
            .map_or_else(|_| unread.into(), |p| p.code);
        match status {
            429 if code == pace::TOO_MANY => client.pacer.pause(retry_after),
            429 => client.pacer.refused(&code, retry_after),
            _ => client.pacer.answered(),
        }
        return Err(Error::Service {
            status,
            code,
            request_id,
        });
    }
    client.pacer.answered();
    Ok(res)
}

fn value<'a>(res: &'a Response, key: &str) -> Option<&'a str> {
    res.headers().get(key)?.to_str().ok()
}

async fn get<T: DeserializeOwned>(client: &Client, req: RequestBuilder) -> Result<T> {
    let res = checked(client, req).await?;
    if res.status() != StatusCode::OK {
        return Err(Error::Protocol);
    }
    Ok(res.json().await?)
}

async fn receipt(res: Response) -> Result<Pending> {
    let seconds = value(&res, "retry-after")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .ok_or(Error::Protocol)?;
    let receipt: Receipt = res.json().await?;
    if receipt.request_id.is_nil() {
        return Err(Error::Protocol);
    }
    Ok(Pending {
        id: receipt.request_id,
        retry_after: Duration::from_secs(seconds),
    })
}

async fn submit<T: DeserializeOwned>(
    client: &Client,
    req: RequestBuilder,
) -> Result<Submission<T>> {
    let res = checked(client, req).await?;
    match res.status() {
        StatusCode::OK => Ok(Submission::Complete(res.json().await?)),
        StatusCode::ACCEPTED => Ok(Submission::Pending(receipt(res).await?)),
        StatusCode::NO_CONTENT => Err(Error::Service {
            status: 204,
            code: "needs_place".into(),
            request_id: None,
        }),
        _ => Err(Error::Protocol),
    }
}

async fn read<T: DeserializeOwned>(
    client: &Client,
    req: RequestBuilder,
    etag: Option<&str>,
    base_path: &str,
) -> Result<Read<T>> {
    let req = match etag {
        Some(tag) => req.header(header::IF_NONE_MATCH, tag),
        None => req,
    };
    let res = checked(client, req).await?;
    if res.status() == StatusCode::ACCEPTED {
        return Ok(Read::Pending(receipt(res).await?));
    }
    if res.status() == StatusCode::PERMANENT_REDIRECT {
        let id = value(&res, "location")
            .and_then(|location| {
                location.strip_prefix("/v1/catalog/").or_else(|| {
                    location
                        .strip_prefix(base_path)?
                        .strip_prefix("v1/catalog/")
                })
            })
            .and_then(|s| s.split('?').next())
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or(Error::Protocol)?;
        return Ok(Read::Redirect(id));
    }
    let etag = value(&res, "etag").ok_or(Error::Protocol)?.to_owned();
    let fresh = match value(&res, "x-heya-freshness") {
        Some("fresh") => true,
        Some("stale") => false,
        _ => return Err(Error::Protocol),
    };
    match res.status() {
        StatusCode::OK => Ok(Read::Found {
            value: res.json().await?,
            etag,
            fresh,
        }),
        StatusCode::NOT_MODIFIED => Ok(Read::Unchanged { etag, fresh }),
        _ => Err(Error::Protocol),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefixes_and_url_validation() {
        let client = Client::new("https://example.test/metadata").unwrap();
        assert_eq!(
            client.url("search").as_str(),
            "https://example.test/metadata/v1/search"
        );
        assert!(Client::new("https://user@example.test/").is_err());
        assert!(Client::new("ftp://example.test/").is_err());
    }
}
