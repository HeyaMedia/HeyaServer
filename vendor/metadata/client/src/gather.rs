//! Fewer and larger requests for unattended work. Questions that come close
//! together go out as one exchange. Records and links are read from complete
//! documents, which never change and are therefore kept.
use crate::{
    Client, Error, Pending, Read, Result, StatusCode, Submission, Uuid, checked, get, value,
};
use heya_metadata_api::*;
use reqwest::Url;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Semaphore, oneshot};

/// How long the first question of a kind waits for others: lookups, questions
/// about records, and searches, which only background checks send.
const GATHER: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(50),
    Duration::from_millis(1000),
];
/// Exchanges of one kind and documents that are under way at the same time.
const EXCHANGES: usize = 8;
const LOADS: usize = 32;
/// A record is taken from its document for this long before asking again
/// where it is. The change feed says earlier when it changed.
const PLACED_FOR: Duration = Duration::from_secs(20 * 60);
const REFERENCE_FOR: Duration = Duration::from_secs(120);
const MISSING_FOR: Duration = Duration::from_secs(20);
/// Records and links that are held in memory.
const HELD: usize = 400_000;
/// Files that nobody read for this long are removed.
const KEEP_FILES: Duration = Duration::from_secs(30 * 24 * 3600);

static FOLDER: OnceLock<PathBuf> = OnceLock::new();

/// Keep documents in this folder between restarts. Files that were not used
/// for a month are removed here. Call it once, at the start.
pub fn keep_documents_in(folder: PathBuf) {
    let files = |folder: &Path| std::fs::read_dir(folder).into_iter().flatten().flatten();
    for entry in files(&folder) {
        let path = entry.path();
        if !path.is_dir() {
            // They all lay in one folder once.
            if let Some(part) = entry.file_name().to_str().and_then(part) {
                let part = folder.join(part);
                let _ = std::fs::create_dir_all(&part);
                let _ = std::fs::rename(&path, part.join(entry.file_name()));
            }
            continue;
        }
        for file in files(&path) {
            let old = file
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .is_some_and(|age| age > KEEP_FILES);
            if old {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
    let _ = FOLDER.set(folder);
}

type Answer<T> = oneshot::Sender<Result<T>>;

pub(crate) enum Ask {
    Lookup(Box<ExchangeLookup>, Answer<LookupAnswer>),
    Receipt(Uuid, Answer<LookupAnswer>),
    Search(Search, Answer<SearchAnswer>),
    Record(ExchangeRecord, Answer<RecordAnswer>),
}

struct Loaded {
    address: DocumentAddress,
    items: HashMap<Uuid, CatalogBundle>,
    size: usize,
}

#[derive(Default)]
struct State {
    /// By kind, as in `GATHER`. A slow lookup must not hold up the others.
    asks: [VecDeque<Ask>; 3],
    gathering: [bool; 3],
    /// The document of each record, by its ID and the language of the document.
    placed: HashMap<(Uuid, String), (Arc<Loaded>, Instant)>,
    /// The language that the service reads for one that was asked for.
    languages: HashMap<String, String>,
    missing: HashMap<(Uuid, String), Instant>,
    /// Where records are whose document is not read yet.
    located: HashMap<(Uuid, String), (DocumentAddress, Instant)>,
    /// Records that are only a name with links so far. They answer questions
    /// about links, and never one for the record.
    references: HashMap<(Uuid, String), (Arc<Loaded>, Instant)>,
    /// The latest used last.
    loaded: VecDeque<Arc<Loaded>>,
    loading: HashMap<DocumentAddress, Vec<Answer<Arc<Loaded>>>>,
}

pub(crate) struct Desk {
    state: Mutex<State>,
    exchanges: [Semaphore; 3],
    loads: Semaphore,
}

impl Default for Desk {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            exchanges: std::array::from_fn(|_| Semaphore::new(EXCHANGES)),
            loads: Semaphore::new(LOADS),
        }
    }
}

impl Desk {
    pub(crate) fn shared(base: &Url, token: &str) -> Arc<Self> {
        type Registry = Mutex<HashMap<(String, String), Arc<Desk>>>;
        static ALL: LazyLock<Registry> = LazyLock::new(Default::default);
        ALL.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((base.to_string(), token.to_owned()))
            .or_default()
            .clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// These records changed, so ask again where they are.
    pub(crate) fn forget(&self, ids: impl Iterator<Item = Uuid>) {
        let ids: HashSet<Uuid> = ids.collect();
        if !ids.is_empty() {
            let mut state = self.state();
            state.placed.retain(|(id, _), _| !ids.contains(id));
            state.missing.retain(|(id, _), _| !ids.contains(id));
            state.located.retain(|(id, _), _| !ids.contains(id));
            state.references.retain(|(id, _), _| !ids.contains(id));
        }
    }

    fn held(&self, id: Uuid, language: Option<&str>) -> Option<Arc<Loaded>> {
        let state = self.state();
        let language = state.languages.get(language.unwrap_or_default())?;
        let (loaded, at) = state.placed.get(&(id, language.clone()))?;
        (at.elapsed() < PLACED_FOR).then(|| loaded.clone())
    }
}

impl State {
    fn hold(&mut self, loaded: &Arc<Loaded>) {
        let now = Instant::now();
        for (id, item) in &loaded.items {
            let key = (*id, loaded.address.language.clone());
            let newer = self
                .placed
                .get(&key)
                .and_then(|(held, _)| held.items.get(id))
                .is_some_and(|held| held.edition.revision > item.edition.revision);
            if !newer {
                self.placed.insert(key, (loaded.clone(), now));
            }
        }
        self.loaded.retain(|l| l.address != loaded.address);
        self.loaded.push_back(loaded.clone());
        let mut size: usize = self.loaded.iter().map(|l| l.size).sum();
        while size > HELD && self.loaded.len() > 1 {
            let Some(old) = self.loaded.pop_front() else {
                break;
            };
            size -= old.size;
            self.placed.retain(|_, (held, _)| !Arc::ptr_eq(held, &old));
        }
    }

    /// Hold a record that came by itself, for the questions that follow.
    fn refer(&mut self, keys: &[(Uuid, String)], bundle: CatalogBundle) -> Arc<Loaded> {
        let id = bundle.edition.record.id;
        let reference = Arc::new(Loaded {
            address: DocumentAddress {
                id,
                language: bundle.edition.record.language.clone(),
                version: String::new(),
            },
            size: 0,
            items: HashMap::from([(id, bundle)]),
        });
        if self.references.len() >= 5_000 {
            self.references.clear();
        }
        for key in keys {
            self.references
                .insert(key.clone(), (reference.clone(), Instant::now()));
        }
        reference
    }
}

async fn ask<T>(client: &Client, make: impl FnOnce(Answer<T>) -> Ask) -> Result<T> {
    let (answer, wait) = oneshot::channel();
    {
        let ask = make(answer);
        let kind = match ask {
            Ask::Lookup(..) => 0,
            Ask::Record(..) | Ask::Receipt(..) => 1,
            Ask::Search(..) => 2,
        };
        let mut state = client.desk.state();
        state.asks[kind].push_back(ask);
        if !state.gathering[kind] {
            state.gathering[kind] = true;
            start(client.clone(), kind);
        }
    }
    wait.await.map_err(|_| Error::Protocol)?
}

/// An exchange that leaves questions over starts the next one.
fn start(client: Client, kind: usize) {
    let send: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(send(client, kind));
    tokio::spawn(send);
}

async fn send(client: Client, kind: usize) {
    tokio::time::sleep(GATHER[kind]).await;
    // While all exchanges are under way, more questions join this one.
    let Ok(_turn) = client.desk.exchanges[kind].acquire().await else {
        return;
    };
    let mut exchange = Exchange::default();
    let (mut lookups, mut receipts, mut searches) = (Vec::new(), Vec::new(), Vec::new());
    let mut records: Vec<Vec<Answer<RecordAnswer>>> = Vec::new();
    {
        let mut state = client.desk.state();
        let mut later = VecDeque::new();
        // Questions about records are answered fast and fit in with others.
        let along: Vec<Ask> = if kind == 1 {
            Vec::new()
        } else {
            let along = state.asks[1].len().min(32);
            state.asks[1].drain(..along).collect()
        };
        state.asks[kind].extend(along);
        while let Some(ask) = state.asks[kind].pop_front() {
            match ask {
                Ask::Lookup(lookup, answer) if lookups.len() < 64 => {
                    exchange.lookups.push(*lookup);
                    lookups.push(answer);
                }
                Ask::Receipt(id, answer) if receipts.len() < 64 => {
                    exchange.receipts.push(id);
                    receipts.push(answer);
                }
                Ask::Search(search, answer) if searches.len() < 32 => {
                    exchange.searches.push(search);
                    searches.push(answer);
                }
                Ask::Record(record, answer) => {
                    let same = exchange.records.iter().position(|r| {
                        r.id == record.id
                            && r.language == record.language
                            && r.etag == record.etag
                            && r.saved == record.saved
                    });
                    match same {
                        Some(at) => records[at].push(answer),
                        None if records.len() < 64 => {
                            exchange.records.push(record);
                            records.push(vec![answer]);
                        }
                        None => later.push_back(Ask::Record(record, answer)),
                    }
                }
                ask => later.push_back(ask),
            }
        }
        state.gathering[kind] = !later.is_empty();
        state.asks[kind] = later;
        if state.gathering[kind] {
            start(client.clone(), kind);
        }
    }
    // Another exchange took them along.
    if lookups.is_empty() && receipts.is_empty() && searches.is_empty() && records.is_empty() {
        return;
    }
    let request = client
        .http
        .post(client.url("exchange"))
        .timeout(Duration::from_secs(120))
        .json(&exchange);
    let page = get::<ExchangePage>(&client, request)
        .await
        .and_then(|page| {
            let complete = page.lookups.len() == lookups.len()
                && page.receipts.len() == receipts.len()
                && page.searches.len() == searches.len()
                && page.records.len() == records.len();
            complete.then_some(page).ok_or(Error::Protocol)
        });
    // Whoever stopped waiting does not need the answer.
    match page {
        Ok(page) => {
            for (to, answer) in lookups.into_iter().zip(page.lookups) {
                let _ = to.send(Ok(answer));
            }
            for (to, answer) in receipts.into_iter().zip(page.receipts) {
                let _ = to.send(Ok(answer));
            }
            for (to, answer) in searches.into_iter().zip(page.searches) {
                let _ = to.send(Ok(answer));
            }
            for (to, answer) in records.into_iter().zip(page.records) {
                for to in to {
                    let _ = to.send(Ok(answer.clone()));
                }
            }
        }
        Err(error) => {
            for to in lookups.into_iter().chain(receipts) {
                let _ = to.send(Err(error.clone()));
            }
            for to in searches {
                let _ = to.send(Err(error.clone()));
            }
            for to in records.into_iter().flatten() {
                let _ = to.send(Err(error.clone()));
            }
        }
    }
}

fn refused(client: &Client, status: u16, code: Option<String>) -> Error {
    let code = code.unwrap_or_else(|| "invalid_response".into());
    if status == 429 {
        client.pacer.refused(&code, None);
    }
    Error::Service {
        status,
        code,
        request_id: None,
    }
}

fn answered(client: &Client, answer: LookupAnswer, language: Option<&str>) -> Result<LookupResult> {
    let Some(result) = answer.result else {
        return Err(refused(client, answer.status, answer.code));
    };
    if let (Some(id), Some(address)) = (result.entity_id, answer.document) {
        // It is read next. Start now, and let the reader join.
        locate(client, id, language, &address);
        let client = client.clone();
        tokio::spawn(async move { load(&client, address).await });
    }
    Ok(result)
}

/// Remember where a record is now. That can be another document than the one
/// it was last seen in.
fn locate(client: &Client, id: Uuid, language: Option<&str>, address: &DocumentAddress) {
    let mut state = client.desk.state();
    state.languages.insert(
        language.unwrap_or_default().to_owned(),
        address.language.clone(),
    );
    let key = (id, address.language.clone());
    let same = state
        .placed
        .get(&key)
        .is_some_and(|(held, at)| held.address == *address && at.elapsed() < PLACED_FOR);
    if same {
        return;
    }
    state.placed.remove(&key);
    if state.located.len() >= 50_000 {
        state
            .located
            .retain(|_, (_, at)| at.elapsed() < PLACED_FOR / 4);
    }
    state.located.insert(key, (address.clone(), Instant::now()));
}

fn located(client: &Client, id: Uuid, language: Option<&str>) -> Option<DocumentAddress> {
    let state = client.desk.state();
    let language = state.languages.get(language.unwrap_or_default())?;
    let (address, at) = state.located.get(&(id, language.clone()))?;
    (at.elapsed() < PLACED_FOR).then(|| address.clone())
}

pub(crate) async fn preload(
    client: &Client,
    ids: &[Uuid],
    language: Option<&str>,
    newest: bool,
) -> Result<()> {
    let mut asks: Vec<tokio::task::JoinHandle<Result<()>>> = Vec::new();
    for id in ids.iter().copied().collect::<HashSet<_>>() {
        let known =
            || client.desk.held(id, language).is_some() || located(client, id, language).is_some();
        if !newest && known() {
            continue;
        }
        let (client, language) = (client.clone(), language.map(str::to_owned));
        asks.push(tokio::spawn(async move {
            let record = ExchangeRecord {
                id,
                language: language.clone(),
                etag: newest.then(|| "\"\"".to_owned()),
                saved: true,
            };
            let answer = ask(&client, |to| Ask::Record(record, to)).await?;
            if let Some(address) = answer.document {
                locate(&client, id, language.as_deref(), &address);
                tokio::spawn(async move { load(&client, address).await });
            }
            Ok(())
        }));
    }
    for ask in asks {
        ask.await.map_err(|_| Error::Protocol)??;
    }
    Ok(())
}

pub(crate) async fn lookup(
    client: &Client,
    input: &Lookup,
    known_only: bool,
) -> Result<Submission<LookupResult>> {
    let lookup = Box::new(ExchangeLookup {
        lookup: input.clone(),
        known_only,
    });
    let answer = ask(client, |to| Ask::Lookup(lookup, to)).await?;
    let pending = answer.status == StatusCode::ACCEPTED.as_u16();
    let result = answered(client, answer, input.evidence.language.as_deref())?;
    Ok(if pending {
        Submission::Pending(Pending {
            id: result.request_id,
            retry_after: Duration::from_secs(2),
        })
    } else {
        Submission::Complete(result)
    })
}

pub(crate) async fn receipt(client: &Client, id: Uuid) -> Result<LookupResult> {
    let answer = ask(client, |to| Ask::Receipt(id, to)).await?;
    answered(client, answer, None)
}

pub(crate) async fn search(client: &Client, query: &Search) -> Result<Vec<Hit>> {
    let answer = ask(client, |to| Ask::Search(query.clone(), to)).await?;
    if answer.status == 200 {
        Ok(answer.hits)
    } else {
        Err(refused(client, answer.status, answer.code))
    }
}

/// How a record was found.
enum Found {
    In(Arc<Loaded>),
    /// The answer has no document for another reason than an error.
    Said(RecordAnswer),
}

async fn find(
    client: &Client,
    id: Uuid,
    language: Option<&str>,
    etag: Option<&str>,
    saved: bool,
) -> Result<Found> {
    let key = (id, language.unwrap_or_default().to_owned());
    // A caller with an edition asks because that one may be old.
    if etag.is_none() {
        if let Some(loaded) = client.desk.held(id, language) {
            return Ok(Found::In(loaded));
        }
        // A record that was just read by itself needs no document.
        if saved
            && let Some((reference, at)) = client.desk.state().references.get(&key)
            && at.elapsed() < REFERENCE_FOR
        {
            return Ok(Found::In(reference.clone()));
        }
        if let Some(address) = located(client, id, language) {
            let loaded = load(client, address).await?;
            if loaded.items.contains_key(&id) {
                return Ok(Found::In(loaded));
            }
        }
        let state = client.desk.state();
        if saved
            && state
                .missing
                .get(&key)
                .is_some_and(|at| at.elapsed() < MISSING_FOR)
        {
            return Ok(Found::Said(RecordAnswer {
                status: 404,
                code: Some("not_cached".into()),
                ..Default::default()
            }));
        }
    }
    let record = ExchangeRecord {
        id,
        language: language.map(str::to_owned),
        etag: etag.map(str::to_owned),
        saved,
    };
    let answer = ask(client, |to| Ask::Record(record, to)).await?;
    if answer.status == 404 {
        let mut state = client.desk.state();
        if state.missing.len() >= 10_000 {
            state.missing.retain(|_, at| at.elapsed() < MISSING_FOR);
        }
        state.missing.insert(key.clone(), Instant::now());
    }
    if let Some(bundle) = answer.reference {
        return Ok(Found::In(client.desk.state().refer(&[key], *bundle)));
    }
    let Some(address) = answer.document.clone() else {
        return Ok(Found::Said(answer));
    };
    locate(client, id, language, &address);
    let loaded = load(client, address).await?;
    if loaded.items.contains_key(&id) {
        return Ok(Found::In(loaded));
    }
    // It left this document between the answer and the read.
    Ok(Found::Said(RecordAnswer {
        status: 413,
        ..Default::default()
    }))
}

/// Read a record from its document. Nothing means: read it by itself.
pub(crate) async fn record(
    client: &Client,
    id: Uuid,
    language: Option<&str>,
    etag: Option<&str>,
) -> Result<Option<Read<Edition>>> {
    if !client.background {
        // A person does not wait for a whole document, but uses one that is here.
        return Ok(etag
            .is_none()
            .then(|| client.desk.held(id, language))
            .flatten()
            .and_then(|loaded| found(&loaded, id)));
    }
    let said = match find(client, id, language, etag, false).await? {
        Found::In(loaded) => {
            let item = loaded.items.get(&id);
            if let Some(item) = item.filter(|item| Some(item.etag.as_str()) == etag) {
                return Ok(Some(Read::Unchanged {
                    etag: item.etag.clone(),
                    fresh: true,
                }));
            }
            return Ok(found(&loaded, id));
        }
        Found::Said(said) => said,
    };
    match (said.status, said.target, said.etag) {
        (413, ..) => Ok(None),
        (202, Some(id), _) => Ok(Some(Read::Pending(Pending {
            id,
            retry_after: Duration::from_secs(2),
        }))),
        (308, Some(id), _) => Ok(Some(Read::Redirect(id))),
        (304, _, Some(etag)) => Ok(Some(Read::Unchanged { etag, fresh: true })),
        _ => Err(refused(client, said.status, said.code)),
    }
}

fn found(loaded: &Loaded, id: Uuid) -> Option<Read<Edition>> {
    loaded.items.get(&id).map(|item| Read::Found {
        value: item.edition.clone(),
        etag: item.etag.clone(),
        fresh: true,
    })
}

/// A page of links from the document of their record.
pub(crate) async fn links(
    client: &Client,
    id: Uuid,
    query: &LinkQuery,
) -> Result<Option<LinkPage>> {
    let language = query.language.as_deref();
    let loaded = if client.background {
        match find(client, id, language, None, true).await? {
            Found::In(loaded) => loaded,
            Found::Said(said) if said.status == 413 => return Ok(None),
            Found::Said(said) => return Err(refused(client, said.status, said.code)),
        }
    } else {
        match client.desk.held(id, language) {
            Some(loaded) => loaded,
            None => return Ok(None),
        }
    };
    let Some(item) = loaded.items.get(&id) else {
        return Ok(None);
    };
    let limit = query.limit.unwrap_or(25).clamp(1, 100);
    let offset = query.offset.unwrap_or_default().max(0);
    let mut links: Vec<Link> = item
        .links
        .iter()
        .filter(|link| query.matches(link))
        .skip(offset as usize)
        .take(limit as usize + 1)
        .cloned()
        .collect();
    let next = (links.len() > limit as usize).then_some(offset + limit);
    links.truncate(limit as usize);
    Ok(Some(LinkPage {
        revision: item.edition.revision,
        links,
        next,
    }))
}

/// How many more documents one bulk read opens for what its records mention.
const OTHERS: usize = 8;

/// The same answer as the service gives for a bulk read, but without its
/// limits, because everything below a record is in the same document.
pub(crate) async fn bulk(client: &Client, request: &CatalogBulk) -> Result<CatalogBulkPage> {
    let mut page = CatalogBulkPage {
        items: Vec::new(),
        pending: BTreeMap::new(),
        busy: Vec::new(),
        unavailable: Vec::new(),
        deferred: Vec::new(),
    };
    let mut seen = HashSet::new();
    let mut level: Vec<Uuid> = request
        .ids
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect();
    let mut direct = Vec::new();
    let mut others = OTHERS;
    for depth in 0..=request.depth {
        if depth > 0 {
            // The albums of an artist without a complete document would each
            // be a document. The caller reads the few it needs by itself.
            level.retain(|id| {
                client.desk.held(*id, request.language.as_deref()).is_some() || {
                    let room = others > 0;
                    others = others.saturating_sub(1);
                    room
                }
            });
        }
        let mut finds = Vec::new();
        for id in &level {
            let (client, id, language) = (client.clone(), *id, request.language.clone());
            finds.push(tokio::spawn(async move {
                find(&client, id, language.as_deref(), None, true).await
            }));
        }
        let mut next = Vec::new();
        for (id, find) in std::mem::take(&mut level).into_iter().zip(finds) {
            match find.await.map_err(|_| Error::Protocol)?? {
                Found::In(loaded) => {
                    let Some(item) = loaded.items.get(&id) else {
                        continue;
                    };
                    if depth < request.depth {
                        next.extend(
                            item.links
                                .iter()
                                .filter(|link| item.follows(&link.relation))
                                .filter_map(|link| link.entity_id)
                                .filter(|child| !child.is_nil() && seen.insert(*child)),
                        );
                    }
                    page.items.push(item.clone());
                }
                Found::Said(said) if said.status == 413 => direct.push(id),
                Found::Said(_) if depth == 0 && request.queue_missing => direct.push(id),
                Found::Said(said) if said.status == 404 => page.unavailable.push(id),
                Found::Said(said) => return Err(refused(client, said.status, said.code)),
            }
        }
        level = next;
    }
    // Those without a document, and those that have to be looked up first.
    let more = directly(client, direct, request).await?;
    page.items.extend(more.items);
    page.pending.extend(more.pending);
    page.busy.extend(more.busy);
    page.unavailable.extend(more.unavailable);
    page.deferred.extend(more.deferred);
    Ok(page)
}

/// Read records without their documents, as many in one request as it takes.
pub(crate) async fn directly(
    client: &Client,
    ids: Vec<Uuid>,
    request: &CatalogBulk,
) -> Result<CatalogBulkPage> {
    let mut reads = Vec::new();
    for ids in ids.chunks(32) {
        let client = client.clone();
        let part = CatalogBulk {
            ids: ids.to_vec(),
            language: request.language.clone(),
            depth: 0,
            queue_missing: request.queue_missing,
        };
        reads.push(tokio::spawn(async move { client.bulk_direct(&part).await }));
    }
    let mut page = CatalogBulkPage {
        items: Vec::new(),
        pending: BTreeMap::new(),
        busy: Vec::new(),
        unavailable: Vec::new(),
        deferred: Vec::new(),
    };
    for read in reads {
        let more = read.await.map_err(|_| Error::Protocol)??;
        for item in &more.items {
            let id = item.edition.record.id;
            let mut keys = vec![(id, request.language.clone().unwrap_or_default())];
            // Who names no language gets this one.
            if heya_metadata_api::locale(None) == request.language.as_deref() {
                keys.push((id, String::new()));
            }
            client.desk.state().refer(&keys, item.clone());
        }
        page.items.extend(more.items);
        page.pending.extend(more.pending);
        page.busy.extend(more.busy);
        page.unavailable.extend(more.unavailable);
        page.deferred.extend(more.deferred);
    }
    Ok(page)
}

/// Read a document from memory, from its file or from the service. All who
/// want the same one wait for the same read, and it goes on without them.
async fn load(client: &Client, address: DocumentAddress) -> Result<Arc<Loaded>> {
    let wait = {
        let mut state = client.desk.state();
        if let Some(loaded) = state.loaded.iter().find(|l| l.address == address).cloned() {
            state.hold(&loaded);
            return Ok(loaded);
        }
        let (answer, wait) = oneshot::channel();
        let waiting = state.loading.entry(address.clone()).or_default();
        waiting.push(answer);
        if waiting.len() == 1 {
            let client = client.clone();
            tokio::spawn(async move {
                let loaded = read(&client, &address).await;
                let mut state = client.desk.state();
                if let Ok(loaded) = &loaded {
                    state.hold(loaded);
                }
                for answer in state.loading.remove(&address).unwrap_or_default() {
                    let _ = answer.send(loaded.clone());
                }
            });
        }
        wait
    };
    wait.await.map_err(|_| Error::Protocol)?
}

async fn read(client: &Client, address: &DocumentAddress) -> Result<Arc<Loaded>> {
    let _turn = client
        .desk
        .loads
        .acquire()
        .await
        .map_err(|_| Error::Protocol)?;
    if let Some(file) = file(address)
        && let Ok(body) = tokio::fs::read(&file).await
        && let Ok(loaded) = parse(address.clone(), body, true).await
    {
        // The time of the last use decides what is removed.
        let _ = std::fs::File::open(&file).and_then(|f| f.set_modified(SystemTime::now()));
        return Ok(loaded);
    }
    let mut at = address.clone();
    // It can change once more on the way, but not forever.
    for _ in 0..4 {
        let path = format!("documents/{}/{}/{}", at.language, at.id, at.version);
        let response = checked(client, client.open.get(client.url(&path))).await?;
        if response.status() == StatusCode::TEMPORARY_REDIRECT {
            at = value(&response, "location")
                .and_then(|to| moved(to, &at))
                .ok_or(Error::Protocol)?;
            continue;
        }
        if response.status() != StatusCode::OK {
            return Err(Error::Protocol);
        }
        let body = response.bytes().await?.to_vec();
        return parse(at, body, false).await;
    }
    Err(Error::Protocol)
}

/// The version in `/v1/documents/{language}/{id}/{version}`.
fn moved(location: &str, from: &DocumentAddress) -> Option<DocumentAddress> {
    let (rest, version) = location.rsplit_once('/')?;
    let same = rest.ends_with(&format!("/{}/{}", from.language, from.id));
    (same && version.bytes().all(|b| b.is_ascii_hexdigit())).then(|| DocumentAddress {
        version: version.to_owned(),
        ..from.clone()
    })
}

fn file(address: &DocumentAddress) -> Option<PathBuf> {
    // The parts come from the service, so they are checked before use.
    let plain =
        |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    (plain(&address.language) && plain(&address.version)).then_some(())?;
    let name = format!(
        "{}-{}-{}.json.gz",
        address.id.simple(),
        address.language,
        address.version
    );
    Some(FOLDER.get()?.join(part(&name)?).join(name))
}

/// The folder of a document: the last two digits of its ID, which are random
/// for every kind. One folder for all is slow to look through at each write.
fn part(name: &str) -> Option<&str> {
    let digits = name.get(30..32)?;
    (name.as_bytes().get(32) == Some(&b'-') && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(digits)
}

async fn parse(address: DocumentAddress, body: Vec<u8>, zipped: bool) -> Result<Arc<Loaded>> {
    tokio::task::spawn_blocking(move || {
        let document: Document = if zipped {
            // Reading JSON out of a stream goes byte by byte.
            let mut plain = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&*body), &mut plain)
                .map_err(|_| Error::Protocol)?;
            serde_json::from_slice(&plain)
        } else {
            serde_json::from_slice(&body)
        }
        .map_err(|_| Error::Protocol)?;
        if document.id != address.id || document.version != address.version {
            return Err(Error::Protocol);
        }
        if !zipped && let Some(file) = file(&address) {
            // Without the file it is only read again after a restart.
            let _ = keep(&file, &body);
        }
        let size = document.items.iter().map(|i| i.links.len() + 5).sum();
        Ok(Arc::new(Loaded {
            address,
            size,
            items: document
                .items
                .into_iter()
                .map(|item| (item.edition.record.id, item))
                .collect(),
        }))
    })
    .await
    .map_err(|_| Error::Protocol)?
}

/// Write the file and remove the versions before it.
fn keep(file: &Path, body: &[u8]) -> std::io::Result<()> {
    let Some(folder) = file.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(folder)?;
    let part = file.with_extension("part");
    let mut out =
        flate2::write::GzEncoder::new(std::fs::File::create(&part)?, flate2::Compression::fast());
    out.write_all(body)?;
    out.finish()?;
    std::fs::rename(&part, file)?;
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let Some((same, _)) = name.rsplit_once('-') else {
        return Ok(());
    };
    for other in std::fs::read_dir(folder)?.flatten() {
        let other_name = other.file_name();
        let other_name = other_name.to_string_lossy();
        if other_name != name && other_name.rsplit_once('-').is_some_and(|(o, _)| o == same) {
            let _ = std::fs::remove_file(other.path());
        }
    }
    Ok(())
}
