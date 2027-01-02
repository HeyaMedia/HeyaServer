//! Writes what Heya knows about a title beside its media, one title at a time.
//! The plan is made first, and a dry run ends there.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

/// The title `$1`, its seasons or albums, and their episodes or songs. Three
/// looks into an index: one condition with OR reads every title there is.
macro_rules! parts {
    () => {
        "WITH parts AS (
             SELECT id,changed_at FROM entities WHERE id=$1
             UNION ALL SELECT id,changed_at FROM entities WHERE parent_id=$1
             UNION ALL SELECT c.id,c.changed_at FROM entities s
                 JOIN entities c ON c.parent_id=s.id WHERE s.parent_id=$1) "
    };
}

mod queue;
pub use queue::{Saver, maintain};

use super::{
    nfo::{self, Nfo},
    parse, sidecar,
    volume::{
        self, Purpose, Root, Storage, Volume,
        write::{self, Mark},
    },
};

/// Larger files are no picture that Heya wrote.
const PICTURE_BYTES: u64 = 64 * 1024 * 1024;
/// Why a picture waits.
const NOT_STORED: &str = "the original is not stored yet";
/// Larger files are no NFO.
const NFO_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    /// Nothing is there yet.
    Create,
    /// The file is ours and says something else now.
    Replace,
    /// Another program wrote the file, and fields are missing in it.
    Add,
    /// Everything is there.
    Nothing,
    /// The file stays as it is, for the reason beside it.
    Leave,
}

#[derive(Debug, Serialize)]
struct Step {
    kind: &'static str,
    library_path_id: Uuid,
    path: String,
    entity_id: Uuid,
    action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// How much there is to write.
    bytes: usize,
    /// Set once the file is written.
    written: bool,
    /// The lines of an NFO that are not there yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    adds: Vec<String>,
    /// The address that a picture came from.
    #[serde(skip)]
    source: Option<String>,
    /// The video that a sheet belongs to.
    #[serde(skip)]
    file_id: Option<Uuid>,
    #[serde(skip)]
    home: String,
    #[serde(skip)]
    data: Vec<u8>,
    /// What is there now.
    #[serde(skip)]
    before: Option<Vec<u8>>,
    /// The hash of the kept original, when Heya added to this file before.
    #[serde(skip)]
    original: Option<Vec<u8>>,
}

/// Where a plan looks at the files that are there.
enum Side {
    /// The folder on this computer, which can be written to.
    Folder(PathBuf),
    /// The share, for a plan only.
    Share(Volume),
}

impl Side {
    async fn read(&self, path: &str, most: u64) -> Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;
        let volume = match self {
            Self::Folder(root) => {
                let (root, path) = (root.clone(), PathBuf::from(path));
                let read = move || write::read(&root, &path, most);
                return Ok(tokio::task::spawn_blocking(read).await??);
            }
            Self::Share(volume) => volume,
        };
        let path = Path::new(path);
        let stat = match volume.stat(path).await {
            Ok(stat) => stat,
            Err(volume::Error::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let file = volume.checked(path, &volume.stamp(path, &stat)).await?;
        ensure!(file.size() <= most, "the file is too large");
        let mut data = Vec::new();
        file.take(most + 1).read_to_end(&mut data).await?;
        ensure!(data.len() as u64 <= most, "the file is too large");
        Ok(Some(data))
    }
}

/// What a plan is for.
#[derive(Clone, Copy)]
struct Wanted {
    pictures: bool,
    nfo: bool,
    /// Write the files as well.
    write: bool,
}

impl Wanted {
    const fn all(write: bool) -> Self {
        Self {
            pictures: true,
            nfo: true,
            write,
        }
    }
}

/// A place for an NFO, and the titles that it is about.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    /// The folder of the media, which is there already.
    home: String,
    path: String,
    about: Vec<Uuid>,
}

/// One video or song, with the titles above it.
#[derive(Clone, sqlx::FromRow)]
struct Held {
    library_path_id: Uuid,
    path: String,
    file_id: Uuid,
    stamp: String,
    entity_id: Uuid,
    kind: String,
    parent_id: Option<Uuid>,
    parent_kind: Option<String>,
    top_id: Option<Uuid>,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// The deepest folder that holds all of these folders.
fn common<'a>(mut folders: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let first = folders.next()?;
    Some(folders.fold(first, |mut all, folder| {
        while !(all.is_empty() || folder == all || folder.starts_with(&format!("{all}/"))) {
            all = parent(all);
        }
        all
    }))
}

/// A folder for one disc of an album.
fn disc(folder: &str) -> bool {
    let name = folder.rsplit('/').next().unwrap_or(folder).to_lowercase();
    ["cd", "disc", "disk"].iter().any(|word| {
        name.strip_prefix(word).is_some_and(|number| {
            let number = number.trim_matches([' ', '-', '_', '.']);
            !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

/// The folder of a series, a season, an artist or an album. The library itself
/// is never one.
fn folder(kind: &str, files: &[&Held]) -> Option<String> {
    let parents = || files.iter().map(|file| parent(&file.path));
    let above = |folder: &str, step: fn(&str) -> bool| {
        if step(folder) {
            parent(folder).to_owned()
        } else {
            folder.to_owned()
        }
    };
    let season = |folder: &str| parse::season_folder(Path::new(folder));
    let found = match kind {
        "season" => common(parents())
            .filter(|folder| season(folder))?
            .to_owned(),
        "series" => above(common(parents())?, |folder| {
            parse::season_folder(Path::new(folder))
        }),
        "album" => above(common(parents())?, disc),
        // Each album has a folder of its own in that of the artist.
        "artist" => {
            let mut albums: Vec<Uuid> = files.iter().filter_map(|file| file.parent_id).collect();
            albums.sort_unstable();
            albums.dedup();
            let folders: Option<Vec<String>> = albums
                .iter()
                .map(|album| {
                    let songs: Vec<&Held> = files
                        .iter()
                        .copied()
                        .filter(|file| file.parent_id == Some(*album))
                        .collect();
                    folder("album", &songs)
                })
                .collect();
            let folders = folders?;
            let artist = parent(folders.first()?).to_owned();
            if folders.iter().any(|folder| parent(folder) != artist) {
                return None;
            }
            artist
        }
        _ => return None,
    };
    (!found.is_empty()).then_some(found)
}

fn beside(video: &str) -> String {
    let name = video.rsplit('/').next().unwrap_or(video);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    join(parent(video), &format!("{stem}.nfo"))
}

/// Whether the folder holds media of another title than this one.
async fn foreign(pool: &PgPool, path_id: Uuid, folder: &str, id: Uuid) -> sqlx::Result<bool> {
    // '0' follows '/' in the order of the index.
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM library_files f JOIN entity_files x ON x.file_id=f.id
             JOIN entities e ON e.id=x.entity_id LEFT JOIN entities p ON p.id=e.parent_id
             WHERE f.library_path_id=$1 AND f.path>=$2||'/' AND f.path<$2||'0'
               AND f.class='primary' AND f.status<>'missing'
               AND $3 IS DISTINCT FROM e.id AND $3 IS DISTINCT FROM p.id
               AND $3 IS DISTINCT FROM p.parent_id)",
    )
    .bind(path_id)
    .bind(folder)
    .bind(id)
    .fetch_one(pool)
    .await
}

/// The `movie.nfo` that is there already, when the folder holds this movie only
/// and no NFO has the name of the video.
async fn single(
    pool: &PgPool,
    path_id: Uuid,
    file: &Held,
    named: &str,
) -> sqlx::Result<Option<String>> {
    let home = parent(&file.path);
    let there: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM library_files WHERE library_path_id=$1 AND path=ANY($2)
         AND class='sidecar' AND status<>'missing'",
    )
    .bind(path_id)
    .bind(vec![named.to_owned(), join(home, "movie.nfo")])
    .fetch_all(pool)
    .await?;
    if home.is_empty()
        || there.iter().any(|path| path == named)
        || there.is_empty()
        || foreign(pool, path_id, home, file.entity_id).await?
    {
        return Ok(None);
    }
    Ok(there.into_iter().next())
}

/// Every NFO that belongs to a title: its own, and those of what is below it.
async fn targets(
    pool: &PgPool,
    path_id: Uuid,
    files: &[Held],
    asked: Uuid,
    refused: &mut Vec<String>,
) -> Result<Vec<Target>> {
    let mut found: Vec<Target> = Vec::new();
    let mut titles: Vec<(&str, Uuid)> = Vec::new();
    for file in files {
        match &file.kind[..] {
            "movie" | "episode" | "music_video" => {
                let mut path = beside(&file.path);
                if file.kind == "movie"
                    && let Some(single) = single(pool, path_id, file, &path).await?
                {
                    path = single;
                }
                if let Some(target) = found.iter_mut().find(|target| target.path == path) {
                    if !target.about.contains(&file.entity_id) {
                        target.about.push(file.entity_id);
                    }
                } else {
                    found.push(Target {
                        home: parent(&file.path).to_owned(),
                        path,
                        about: vec![file.entity_id],
                    });
                }
            }
            "track" => {}
            _ => continue,
        }
        let (top, middle) = match &file.kind[..] {
            "episode" => ("series", "season"),
            "track" => ("artist", "album"),
            _ => continue,
        };
        if file.parent_kind.as_deref() == Some(middle)
            && let Some(id) = file.parent_id
            && (id == asked || file.top_id == Some(asked))
        {
            titles.push((middle, id));
        }
        if file.top_id == Some(asked) {
            titles.push((top, asked));
        }
    }
    titles.sort_unstable();
    titles.dedup();
    for (kind, id) in titles {
        let files: Vec<&Held> = files
            .iter()
            .filter(|file| file.parent_id == Some(id) || file.top_id == Some(id))
            .collect();
        let name = match kind {
            "series" => "tvshow.nfo",
            "season" => "season.nfo",
            "artist" => "artist.nfo",
            _ => "album.nfo",
        };
        let Some(home) = folder(kind, &files) else {
            refused.push(format!("a {kind} has no folder of its own: {id}"));
            continue;
        };
        if foreign(pool, path_id, &home, id).await? {
            refused.push(format!(
                "other media lies in the folder of a {kind}: {home}"
            ));
            continue;
        }
        found.push(Target {
            path: join(&home, name),
            home,
            about: vec![id],
        });
    }
    Ok(found)
}

/// What to do with one place.
fn decide(there: Option<&[u8]>, own: bool, parts: &[Nfo]) -> Result<(Action, Vec<u8>)> {
    let ours = nfo::document(parts);
    let Some(there) = there else {
        return Ok((Action::Create, ours.into_bytes()));
    };
    let text = std::str::from_utf8(there).context("the NFO is not UTF-8")?;
    // A row alone is enough, and so is the comment after a wiped database.
    if own || nfo::ours(text).is_some() {
        return Ok(if text == ours {
            (Action::Nothing, Vec::new())
        } else {
            (Action::Replace, ours.into_bytes())
        });
    }
    let [nfo] = parts else {
        anyhow::bail!("another program wrote it for several episodes");
    };
    Ok(match nfo.shared(text)? {
        Some(text) => (Action::Add, text.into_bytes()),
        None => (Action::Nothing, Vec::new()),
    })
}

/// Keep a file of somebody else once, before the first change to it.
fn keep(folder: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(folder)?;
    let path = folder.join(hex::encode(Mark::of(data).sha256));
    if path.try_exists()? {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

async fn perform(pool: &PgPool, side: &Side, step: &Step) -> Result<()> {
    let Side::Folder(root) = side else {
        anyhow::bail!("a share is written to only through its local folder");
    };
    let mark = Mark::of(&step.data);
    let adds = step.action == Action::Add;
    // A second addition keeps the original of the first.
    let original = step.original.clone().or_else(|| {
        let before = step.before.as_deref().filter(|_| adds)?;
        Some(Mark::of(before).sha256.to_vec())
    });
    let before_hash = step
        .before
        .as_deref()
        .map(|before| Mark::of(before).sha256.to_vec());
    let row = |finished: bool| {
        sqlx::query(
            "INSERT INTO file_operations(operation,library_path_id,path,kind,entity_id,original_sha256,size_bytes,sha256,before_sha256,source,file_id,finished_at)
             VALUES ('save',$1,$2,$3,$4,$5,$6,$7,$8,$9,(SELECT id FROM library_files WHERE id=$11),CASE WHEN $10 THEN now() END)
             ON CONFLICT (library_path_id,path) WHERE operation='save' DO UPDATE SET kind=excluded.kind,source=excluded.source,entity_id=excluded.entity_id,
                 original_sha256=excluded.original_sha256,size_bytes=excluded.size_bytes,sha256=excluded.sha256,
                 before_sha256=excluded.before_sha256,file_id=excluded.file_id,finished_at=excluded.finished_at",
        )
        .bind(step.library_path_id)
        .bind(&step.path)
        .bind(step.kind)
        .bind(step.entity_id)
        .bind(original.clone())
        .bind(mark.size as i64)
        .bind(mark.sha256.to_vec())
        .bind(before_hash.clone().filter(|_| !finished))
        .bind(&step.source)
        .bind(finished)
        .bind(step.file_id)
    };
    let (root, home, path) = (
        root.clone(),
        PathBuf::from(&step.home),
        PathBuf::from(&step.path),
    );
    let (new, before) = (step.data.clone(), step.before.clone());
    if adds
        && step.original.is_none()
        && let Some(before) = before.clone()
    {
        let folder = crate::storage::dir("replaced");
        tokio::task::spawn_blocking(move || keep(&folder, &before)).await??;
    }
    // The row comes before the file and names what is there now as well, so
    // that no file of ours is ever unknown, also when the write fails.
    let mut tx = crate::db::begin_kept(pool).await?;
    row(false).execute(&mut *tx).await?;
    tx.commit().await?;
    tokio::task::spawn_blocking(move || -> Result<()> {
        // Only the very file that the plan was made with is replaced.
        write::put(&root, &home, &path, &new, before.as_deref().map(Mark::of))?;
        Ok(())
    })
    .await??;
    row(true).execute(pool).await?;
    Ok(())
}

/// The name of a picture without its ending, and the folder it goes to. Only a
/// poster tells the titles of one folder apart.
fn picture(
    kind: &str,
    slot: &str,
    alone: bool,
    target: &Target,
    season: Option<i32>,
) -> Option<(String, String)> {
    let home = target.home.clone();
    let video = || {
        let name = target.path.rsplit('/').next().unwrap_or(&target.path);
        name.strip_suffix(".nfo").unwrap_or(name).to_owned()
    };
    Some(match (kind, slot) {
        ("movie", "poster") if !alone => (home, format!("{}-poster", video())),
        ("movie" | "series", "poster" | "backdrop" | "logo") if alone => (home, slot.into()),
        ("season", "poster") => {
            let show = parent(&home);
            let name = match season? {
                0 => "season-specials-poster".into(),
                number => format!("season{number:02}-poster"),
            };
            if show.is_empty() {
                return None;
            }
            (show.to_owned(), name)
        }
        ("episode", "still") => (home, format!("{}-thumb", video())),
        ("album", "poster") => (home, "cover".into()),
        ("artist", "poster") => (home, "folder".into()),
        ("artist", "backdrop" | "logo") => (home, slot.into()),
        _ => return None,
    })
}

/// The pictures that belong beside one NFO.
async fn pictures(pool: &PgPool, side: &Side, path_id: Uuid, target: &Target) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    // The frame of a video with several episodes is that of the first.
    let id = target.about[0];
    let (kind, season): (String, Option<i32>) = sqlx::query_as(
        "SELECT e.kind,s.season_number FROM entities e LEFT JOIN entity_specs s ON s.kind='season' AND s.id=e.id
         WHERE e.id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let alone = kind != "movie"
        || !target.home.is_empty() && !foreign(pool, path_id, &target.home, id).await?;
    for shown in crate::http::shown_pictures(pool, id).await? {
        let Some((home, name)) = picture(&kind, shown.slot, alone, target, season) else {
            continue;
        };
        let mut step = Step {
            kind: "picture",
            library_path_id: path_id,
            path: join(&home, &format!("{name}.{}", shown.extension())),
            entity_id: id,
            action: Action::Leave,
            reason: None,
            bytes: 0,
            written: false,
            adds: Vec::new(),
            source: Some(shown.source),
            file_id: None,
            home,
            data: Vec::new(),
            before: None,
            original: None,
        };
        // A picture of ours can have another ending than the new one.
        let ours: Option<String> = sqlx::query_scalar(
            "SELECT path FROM file_operations WHERE operation='save' AND library_path_id=$1 AND entity_id=$2
             AND kind='picture' AND starts_with(path,$3) AND path<>$4",
        )
        .bind(path_id)
        .bind(id)
        .bind(join(&step.home, &format!("{name}.")))
        .bind(&step.path)
        .fetch_optional(pool)
        .await?;
        if shown.beside {
            step.action = Action::Nothing;
            step.reason = Some("a picture of this kind is there already".into());
        } else if let Some(ours) = ours {
            step.reason = Some(format!("the new picture has another format: {ours}"));
        } else if let Some(data) = shown.data {
            compare(pool, side, &mut step, data).await?;
        } else {
            step.reason = Some(NOT_STORED.into());
        }
        steps.push(step);
    }
    Ok(steps)
}

/// The sheets of a video that could go beside it: their paths there and where
/// they lie now. Empty when somebody else's are there, or when none are made.
async fn sheets(pool: &PgPool, file: &Held) -> Result<Vec<(String, PathBuf)>> {
    let stem = file
        .path
        .rsplit_once('.')
        .map_or(&file.path[..], |(stem, _)| stem);
    let folder = format!("{stem}.trickplay");
    // Most videos have no sheets here, and then nothing else matters.
    let kept = crate::http::prepared::kept_sheets(pool, file.file_id, &file.stamp).await?;
    if kept.is_empty() {
        return Ok(Vec::new());
    }
    let theirs: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM unnest($2::text[]) AS folder
             -- One index range per folder. As a join it reads the whole table.
             CROSS JOIN LATERAL (
                 SELECT f.path FROM library_files f
                 WHERE f.library_path_id=$1 AND f.status<>'missing'
                   AND f.path>=folder||'/' AND f.path<folder||'0' OFFSET 0) f
             WHERE NOT EXISTS (SELECT FROM file_operations s
                 WHERE s.operation='save' AND s.library_path_id=$1 AND s.path=f.path AND s.kind='trickplay'))",
    )
    .bind(file.library_path_id)
    .bind(vec![folder.clone(), format!("{}.trickplay", file.path)])
    .fetch_one(pool)
    .await?;
    if theirs {
        return Ok(Vec::new());
    }
    Ok(kept
        .into_iter()
        .map(|(place, at)| (join(&folder, &place), at))
        .collect())
}

async fn sheet_step(
    pool: &PgPool,
    side: &Side,
    file: &Held,
    (path, from): (String, PathBuf),
) -> Result<Step> {
    let mut step = Step {
        kind: "trickplay",
        library_path_id: file.library_path_id,
        path,
        entity_id: file.entity_id,
        action: Action::Leave,
        reason: None,
        bytes: 0,
        written: false,
        adds: Vec::new(),
        source: None,
        file_id: Some(file.file_id),
        home: parent(&file.path).to_owned(),
        data: Vec::new(),
        before: None,
        original: None,
    };
    match tokio::fs::read(from).await {
        Ok(data) => compare(pool, side, &mut step, data).await?,
        Err(error) => step.reason = Some(format!("the sheet cannot be read: {error}")),
    }
    Ok(step)
}

/// Decide about a file that is only written whole and never shared.
async fn compare(pool: &PgPool, side: &Side, step: &mut Step, data: Vec<u8>) -> Result<()> {
    match side.read(&step.path, PICTURE_BYTES).await {
        Ok(None) => (step.action, step.data) = (Action::Create, data),
        Ok(Some(there)) if there == data => step.action = Action::Nothing,
        Ok(Some(there)) => {
            let hash = Mark::of(&there).sha256;
            let known = sidecar::written(pool, step.library_path_id, &step.path, &hash).await?;
            if known.is_some() {
                (step.action, step.data, step.before) = (Action::Replace, data, Some(there));
            } else {
                step.reason = Some("a file of somebody else is there".into());
            }
        }
        Err(error) => step.reason = Some(error.to_string()),
    }
    Ok(())
}

/// The lines of a text that the older one does not have, however far in they
/// stand.
fn lines(before: &[u8], after: &[u8]) -> Vec<String> {
    let (before, after) = (
        String::from_utf8_lossy(before),
        String::from_utf8_lossy(after),
    );
    let known: HashSet<&str> = before.lines().map(str::trim).collect();
    after
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !known.contains(line))
        .map(str::to_owned)
        .collect()
}

/// Write the file if asked to, and let its content go: a series has gigabytes.
async fn finish(pool: &PgPool, side: &Side, mut step: Step, write: bool) -> Step {
    if write && !step.data.is_empty() {
        match perform(pool, side, &step).await {
            Ok(()) => step.written = true,
            Err(error) => step.reason = Some(format!("{error:#}")),
        }
    }
    if step.kind == "nfo" {
        let before = step.before.as_deref().unwrap_or_default();
        step.adds = lines(before, &step.data);
    }
    step.bytes = step.data.len();
    (step.data, step.before) = (Vec::new(), None);
    step
}

/// Each folder of a library, or why nothing can go there, with what a plan
/// has to say about it.
async fn sides(
    pool: &PgPool,
    library: Uuid,
    write: bool,
    notes: &mut Vec<String>,
) -> Result<HashMap<Uuid, Side>> {
    let mut sides = HashMap::new();
    for root in Root::for_library(pool, library).await? {
        match volume::writable(pool, &root).await? {
            Ok(local) => {
                sides.insert(root.id, Side::Folder(local));
            }
            Err(reason) if !write && root.storage == Storage::Smb => {
                notes.push(format!(
                    "{}: {reason}; read through the share",
                    root.root_path
                ));
                let volume = volume::open(pool, &root, Purpose::Scan).await?;
                sides.insert(root.id, Side::Share(volume));
            }
            Err(reason) => notes.push(format!("{}: {reason}", root.root_path)),
        }
    }
    Ok(sides)
}

/// Plan the files of one title, and write them when asked to.
pub(super) async fn title(pool: &PgPool, library: Uuid, id: Uuid, write: bool) -> Result<()> {
    // The kept original of another program's file has to lie where the server
    // that scans the library finds it.
    if write {
        crate::runtime::keeps_files()?;
    }
    let mut notes = Vec::new();
    let sides = sides(pool, library, write, &mut notes).await?;
    let (steps, refused) = plan(pool, &sides, library, id, Wanted::all(write)).await?;
    crate::cli::json(&serde_json::json!({
        "item_id": id, "dry_run": !write, "notes": notes, "files": steps, "left_out": refused,
    }))
}

/// Files that a plan treats alike.
#[derive(Default, Serialize)]
struct Group {
    files: usize,
    bytes: usize,
    examples: Vec<String>,
}

impl Group {
    fn add(&mut self, path: String, bytes: usize) {
        self.files += 1;
        self.bytes += bytes;
        if self.examples.len() < 5 {
            self.examples.push(path);
        }
    }
}

/// What a sentence says, without the path or the title that it names.
fn general(text: &str) -> &str {
    text.split(": ").next().unwrap_or(text)
}

/// Count what would be written for a whole library. Changes nothing.
pub(super) async fn library(pool: &PgPool, library: Uuid) -> Result<()> {
    use futures_util::StreamExt;
    let mut notes = Vec::new();
    let sides = &sides(pool, library, false, &mut notes).await?;
    let titles: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM entities WHERE library_id=$1 AND parent_id IS NULL AND available ORDER BY id",
    )
    .bind(library)
    .fetch_all(pool)
    .await?;
    let count = titles.len();
    let mut plans = futures_util::stream::iter(titles)
        .map(|id| async move { (id, plan(pool, sides, library, id, Wanted::all(false)).await) })
        .buffer_unordered(4);
    let mut files: BTreeMap<String, Group> = BTreeMap::new();
    let mut left_out: BTreeMap<String, Group> = BTreeMap::new();
    let mut failed: BTreeMap<String, Group> = BTreeMap::new();
    let mut done = 0;
    while let Some((id, plan)) = plans.next().await {
        done += 1;
        if done % 100 == 0 {
            eprintln!("{done} of {count} titles");
        }
        let (steps, refused) = match plan {
            Ok(plan) => plan,
            Err(error) => {
                // Without the storage every other title fails as well.
                ensure!(!volume::unreachable(&error), "the storage does not answer");
                failed
                    .entry(general(&format!("{error:#}")).to_owned())
                    .or_default()
                    .add(id.to_string(), 0);
                continue;
            }
        };
        for step in steps {
            let action = serde_json::to_value(step.action)?;
            let mut name = format!("{} {}", step.kind, action.as_str().unwrap_or_default());
            if let Some(reason) = &step.reason {
                name = format!("{name}: {}", general(reason));
            }
            files.entry(name).or_default().add(step.path, step.bytes);
        }
        for text in refused {
            let name = general(&text).to_owned();
            left_out.entry(name).or_default().add(text, 0);
        }
    }
    crate::cli::json(&serde_json::json!({
        "titles": count, "dry_run": true, "notes": notes, "files": files,
        "left_out": left_out, "failed": failed,
    }))
}

/// Every file of one title, and what is left out.
async fn plan(
    pool: &PgPool,
    sides: &HashMap<Uuid, Side>,
    library: Uuid,
    id: Uuid,
    wanted: Wanted,
) -> Result<(Vec<Step>, Vec<String>)> {
    let write = wanted.write;
    // The kept original of another program's file has to lie where the server
    // that scans the library finds it.
    if write {
        crate::runtime::keeps_files()?;
    }
    let files: Vec<Held> = sqlx::query_as(concat!(
        parts!(),
        "SELECT f.library_path_id,f.path,f.id AS file_id,f.content_stamp AS stamp,e.id AS entity_id,e.kind,e.parent_id,
                p.kind AS parent_kind,p.parent_id AS top_id
         FROM parts JOIN entities e ON e.id=parts.id LEFT JOIN entities p ON p.id=e.parent_id
         JOIN entity_files x ON x.entity_id=e.id JOIN library_files f ON f.id=x.file_id
         WHERE e.library_id=$2 AND f.class='primary' AND f.status<>'missing'
         ORDER BY f.path,x.part_number,e.id",
    ))
    .bind(id)
    .bind(library)
    .fetch_all(pool)
    .await?;
    ensure!(!files.is_empty(), "this library has no files of that title");
    let mut paths: Vec<Uuid> = files.iter().map(|file| file.library_path_id).collect();
    paths.sort_unstable();
    paths.dedup();
    let (mut steps, mut refused) = (Vec::new(), Vec::new());
    for path_id in paths {
        let Some(side) = sides.get(&path_id) else {
            continue;
        };
        let held: Vec<Held> = files
            .iter()
            .filter(|file| file.library_path_id == path_id)
            .cloned()
            .collect();
        for target in targets(pool, path_id, &held, id, &mut refused).await? {
            if wanted.pictures {
                for step in pictures(pool, side, path_id, &target).await? {
                    steps.push(finish(pool, side, step, write).await);
                }
            }
            if !wanted.nfo {
                continue;
            }
            let mut parts = Vec::new();
            for about in &target.about {
                parts.extend(nfo::load(pool, *about).await?);
            }
            // One episode without a match would make the file say too little.
            if parts.len() != target.about.len() {
                refused.push(format!("no confirmed or safe match yet: {}", target.path));
                continue;
            }
            let there = side.read(&target.path, NFO_BYTES).await;
            let mut known = None;
            if let Ok(Some(there)) = &there {
                let hash = Mark::of(there).sha256;
                known = sidecar::written(pool, path_id, &target.path, &hash).await?;
            }
            let own = known == Some(None);
            let decided =
                there.and_then(|there| Ok((decide(there.as_deref(), own, &parts)?, there)));
            let mut step = Step {
                kind: "nfo",
                source: None,
                file_id: None,
                library_path_id: path_id,
                path: target.path,
                entity_id: target.about[0],
                action: Action::Leave,
                reason: None,
                bytes: 0,
                written: false,
                adds: Vec::new(),
                home: target.home,
                data: Vec::new(),
                before: None,
                original: None,
            };
            match decided {
                Ok(((action, data), before)) => {
                    // Rewritten by the other program, it is unknown here and
                    // gets a new original.
                    step.original = known.flatten();
                    (step.action, step.data, step.before) = (action, data, before);
                }
                Err(error) => step.reason = Some(format!("{error:#}")),
            }
            steps.push(finish(pool, side, step, write).await);
        }
        let mut videos: Vec<Uuid> = Vec::new();
        for file in held.iter().filter(|_| wanted.pictures) {
            // A video with two episodes is listed for both.
            if !matches!(&file.kind[..], "movie" | "episode" | "music_video")
                || videos.contains(&file.file_id)
            {
                continue;
            }
            videos.push(file.file_id);
            for sheet in sheets(pool, file).await? {
                let step = sheet_step(pool, side, file, sheet).await?;
                steps.push(finish(pool, side, step, write).await);
            }
        }
    }
    Ok((steps, refused))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_have_the_names_that_the_scan_reads() {
        let target = |path: &str| Target {
            home: parent(path).into(),
            path: path.into(),
            about: vec![Uuid::nil()],
        };
        let name = |kind, slot, alone, path: &str, season| {
            picture(kind, slot, alone, &target(path), season).map(|(home, name)| join(&home, &name))
        };
        let film = "Films/Quiet Hill.nfo";
        assert_eq!(
            name("movie", "poster", true, film, None).unwrap(),
            "Films/poster"
        );
        let named = name("movie", "poster", false, film, None).unwrap();
        assert_eq!(named, "Films/Quiet Hill-poster");
        // It would count for every film of the folder.
        assert_eq!(name("movie", "backdrop", false, film, None), None);
        let season = "Show/Season 01/season.nfo";
        let first = name("season", "poster", true, season, Some(1)).unwrap();
        assert_eq!(first, "Show/season01-poster");
        let extra = name(
            "season",
            "poster",
            true,
            "Show/Specials/season.nfo",
            Some(0),
        )
        .unwrap();
        assert_eq!(extra, "Show/season-specials-poster");
        let frame = name("episode", "still", true, "Show/Season 01/a.nfo", None).unwrap();
        assert_eq!(frame, "Show/Season 01/a-thumb");
    }

    fn held(kind: &str, parent: u128, paths: &[&str]) -> Vec<Held> {
        paths
            .iter()
            .map(|path| Held {
                library_path_id: Uuid::nil(),
                path: (*path).into(),
                file_id: Uuid::nil(),
                stamp: String::new(),
                entity_id: Uuid::nil(),
                kind: kind.into(),
                parent_id: Some(Uuid::from_u128(parent)),
                parent_kind: None,
                top_id: Some(Uuid::from_u128(1)),
            })
            .collect()
    }

    fn place(kind: &str, files: &[Held]) -> Option<String> {
        folder(kind, &files.iter().collect::<Vec<_>>())
    }

    #[test]
    fn a_series_and_its_seasons_have_folders() {
        let one = held(
            "episode",
            2,
            &["Show/Season 01/a.mkv", "Show/Season 01/b.mkv"],
        );
        assert_eq!(place("series", &one).as_deref(), Some("Show"));
        assert_eq!(place("season", &one).as_deref(), Some("Show/Season 01"));
        let mut two = one;
        two.extend(held("episode", 3, &["Show/Season 02/a.mkv"]));
        assert_eq!(place("series", &two).as_deref(), Some("Show"));
        // Without season folders, and without any folder.
        let flat = held("episode", 2, &["Show/a.mkv", "Show/b.mkv"]);
        assert_eq!(place("series", &flat).as_deref(), Some("Show"));
        assert_eq!(place("season", &flat), None);
        assert_eq!(place("series", &held("episode", 2, &["a.mkv"])), None);
        assert_eq!(
            place("series", &held("episode", 2, &["Season 1/a.mkv"])),
            None
        );
    }

    #[test]
    fn an_artist_has_a_folder_only_above_all_albums() {
        let mut songs = held("track", 2, &["Ada/One/CD 1/a.flac", "Ada/One/CD 2/a.flac"]);
        assert_eq!(place("album", &songs).as_deref(), Some("Ada/One"));
        assert_eq!(place("artist", &songs).as_deref(), Some("Ada"));
        let single = held("track", 3, &["Ada/Two/Disc1/a.flac"]);
        assert_eq!(place("album", &single).as_deref(), Some("Ada/Two"));
        songs.extend(single);
        assert_eq!(place("artist", &songs).as_deref(), Some("Ada"));
        songs.extend(held("track", 4, &["Various/Three/a.flac"]));
        assert_eq!(place("artist", &songs), None);
        assert_eq!(place("artist", &held("track", 2, &["One/a.flac"])), None);
    }
}
