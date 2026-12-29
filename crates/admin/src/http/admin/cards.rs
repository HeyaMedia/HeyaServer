//! What the Libraries page shows of each library, and the disks that hold them.
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
    time::{Duration, Instant},
};

use super::*;
use crate::{
    library,
    smb::{self, Purpose},
};

/// Pictures offered for each card. The client picks one for each visit.
const PICTURES: i64 = 5;
/// A share is asked for its free space this often at most.
const ASK: Duration = Duration::from_secs(5 * 60);

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new().api_route(
        "/v1/admin/library-cards",
        get_with(cards, |op| {
            admin(op, "adminLibraryCards")
                .summary("Read numbers, pictures and disks of all libraries")
                .response::<200, Json<Cards>>()
        }),
    )
}

#[derive(Serialize, JsonSchema)]
struct Cards {
    libraries: Vec<Card>,
    /// A disk that several libraries share appears once.
    disks: Vec<Volume>,
}

#[derive(Serialize, JsonSchema)]
struct Card {
    id: Uuid,
    name: String,
    kind: String,
    /// Items by kind: movie, series, season, episode, artist, album, track,
    /// book and audiobook. A kind that the library has none of is left out.
    items: BTreeMap<String, i64>,
    files: i64,
    bytes: i64,
    /// Files that are missing or cannot be read. Someone has to look at them.
    problems: i64,
    /// Files that work but have a remark, such as an NFO file or cover that
    /// disagrees or could not be checked.
    notes: i64,
    last_scan: Option<Scan>,
    /// Up to five backdrops or covers. Empty when the library has none.
    pictures: Vec<Picture>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Scan {
    started_at: crate::Timestamp,
    finished_at: Option<crate::Timestamp>,
    /// Null while it runs. Else completed, failed, cancelled or interrupted.
    outcome: Option<String>,
    added: i64,
    changed: i64,
    missing: i64,
    failed: i64,
}

#[derive(Serialize, JsonSchema)]
struct Picture {
    id: Uuid,
    title: String,
    /// An artwork address of this server. Its `w` can be changed.
    url: String,
}

#[derive(Serialize, JsonSchema)]
struct Volume {
    /// Where the disk is mounted, or the share's address.
    mount: String,
    total_bytes: u64,
    available_bytes: u64,
    /// Whether the server's own data is on this disk.
    data: bool,
    network: bool,
    libraries: Vec<Uuid>,
}

async fn cards(_: Admin, State(pool): State<PgPool>) -> Result<Json<Cards>> {
    let rows: Vec<(Uuid, String, String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT l.id,l.name,l.kind,
             coalesce((SELECT sum(files) FROM library_deltas s WHERE s.measure='files' AND s.library_id=l.id),0)::bigint,
             coalesce((SELECT sum(bytes) FROM library_deltas s WHERE s.measure='files' AND s.library_id=l.id),0)::bigint,
             x.problems,x.notes
         FROM libraries l CROSS JOIN LATERAL (
             SELECT count(*) FILTER (WHERE f.status<>'ok') AS problems,
                 count(*) FILTER (WHERE f.status='ok') AS notes
             FROM library_paths p JOIN library_files f ON f.library_path_id=p.id
             WHERE p.library_id=l.id AND (f.status<>'ok' OR f.last_error IS NOT NULL)) x
         WHERE l.removed_at IS NULL ORDER BY l.name,l.id",
    )
    .fetch_all(&pool)
    .await?;
    // A title counts once in its library, as browsing that library shows it.
    let libraries: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
    // The cards are for administrators, who have no age limit.
    let copies = crate::http::client::left_out(&pool, &libraries, Default::default()).await?;
    let counts: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT library_id,kind,sum(n)::bigint FROM (
             SELECT library_id,kind,items AS n FROM library_deltas WHERE measure='titles'
             UNION ALL
             SELECT library_id,kind,-1 FROM entities WHERE id=ANY($1)
         ) counted GROUP BY library_id,kind HAVING sum(n)>0",
    )
    .bind(&copies)
    .fetch_all(&pool)
    .await?;
    let mut items: HashMap<Uuid, BTreeMap<String, i64>> = HashMap::new();
    for (library, kind, count) in counts {
        items.entry(library).or_default().insert(kind, count);
    }
    // The pictures of the libraries are read side by side.
    let pictures = futures_util::future::try_join_all(
        rows.iter()
            .map(|(id, _, kind, ..)| pictures(&pool, *id, kind)),
    )
    .await?;
    let mut libraries = Vec::with_capacity(rows.len());
    for ((id, name, kind, files, bytes, problems, notes), pictures) in
        rows.into_iter().zip(pictures)
    {
        let last_scan = sqlx::query_as(
            "SELECT started_at,finished_at,outcome,added_count AS added,
                 changed_count AS changed,missing_count AS missing,failed_count AS failed
             FROM task_runs WHERE record_type='task' AND library_id=$1 AND task='library_scan'
             ORDER BY started_at DESC,id LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&pool)
        .await?;
        libraries.push(Card {
            id,
            items: items.remove(&id).unwrap_or_default(),
            name,
            kind,
            files,
            bytes,
            problems,
            notes,
            last_scan,
            pictures,
        });
    }
    let disks = volumes(&pool).await?;
    Ok(Json(Cards { libraries, disks }))
}

/// Of the first kind of item that has any.
async fn pictures(pool: &PgPool, library: Uuid, kind: &str) -> sqlx::Result<Vec<Picture>> {
    let wanted: &[(&str, &str)] = match kind {
        "music" => &[("artist", "backdrop"), ("album", "cover")],
        "movies" => &[("movie", "backdrop")],
        "tv" | "anime" => &[("series", "backdrop")],
        "books" => &[("book", "cover"), ("audiobook", "cover")],
        _ => &[],
    };
    for &(item, art) in wanted {
        let found = sample(pool, library, item, art).await?;
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Ok(Vec::new())
}

/// A few items of one kind that have this picture, from a random place in the
/// order of their ids.
async fn sample(pool: &PgPool, library: Uuid, kind: &str, art: &str) -> sqlx::Result<Vec<Picture>> {
    let ends: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT (SELECT id FROM entities WHERE library_id=$1 AND kind=$2 AND available
                     ORDER BY id LIMIT 1),
                (SELECT id FROM entities WHERE library_id=$1 AND kind=$2 AND available
                     ORDER BY id DESC LIMIT 1)",
    )
    .bind(library)
    .bind(kind)
    .fetch_one(pool)
    .await?;
    let (Some(first), Some(last)) = ends else {
        return Ok(Vec::new());
    };
    let span = last.as_u128() - first.as_u128() + 1;
    let start = Uuid::from_u128(first.as_u128() + Uuid::new_v4().as_u128() % span);
    let mut found: Vec<(Uuid, String, String)> = Vec::new();
    // On from there, and then from the front for what is still wanted.
    for from in [start, first] {
        let wanted = PICTURES - found.len() as i64;
        if wanted == 0 {
            break;
        }
        let more: Vec<(Uuid, String, String)> = sqlx::query_as(
            "SELECT e.id,e.display_title,d.value FROM entities e
             JOIN LATERAL (SELECT value FROM entity_fields WHERE field_type='detail' AND entity_id=e.id
                 AND key='artwork_'||$3 AND ordinal>=0 ORDER BY ordinal LIMIT 1) d ON true
             WHERE e.id>=$4 AND e.library_id=$1 AND e.kind=$2 AND e.available
             ORDER BY e.id LIMIT $5",
        )
        .bind(library)
        .bind(kind)
        .bind(art)
        .bind(from)
        .bind(wanted)
        .fetch_all(pool)
        .await?;
        for row in more {
            if !found.iter().any(|seen| seen.0 == row.0) {
                found.push(row);
            }
        }
    }
    Ok(found
        .into_iter()
        .filter_map(|(id, title, value)| {
            let url = crate::http::artwork_address(id, art, &value)?;
            Some(Picture { id, title, url })
        })
        .collect())
}

type ShareSpace = BTreeMap<String, (Instant, Option<(u64, u64)>)>;
/// What is known of each share: when it was asked, and its total and free bytes.
static SHARES: Mutex<ShareSpace> = Mutex::new(BTreeMap::new());

fn shares() -> std::sync::MutexGuard<'static, ShareSpace> {
    SHARES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The size of a share as last heard. Asks again in the background when that
/// is old, so the page never waits for a server.
fn share_space(mount: &str, server: smb::Server) -> Option<(u64, u64)> {
    let mut shares = shares();
    let known = shares.get(mount).copied();
    if known.is_none_or(|(asked, _)| asked.elapsed() >= ASK) {
        let space = known.and_then(|(_, space)| space);
        shares.insert(mount.to_owned(), (Instant::now(), space));
        let mount = mount.to_owned();
        tokio::spawn(async move {
            match smb::client(&server, Purpose::Scan).space().await {
                Ok(found) => {
                    self::shares().insert(mount, (Instant::now(), Some(found)));
                }
                Err(error) => {
                    tracing::debug!(target: "heya::http::admin::cards", %error, "could not read the size of a share")
                }
            }
        });
    }
    known.and_then(|(_, space)| space)
}

async fn volumes(pool: &PgPool) -> Result<Vec<Volume>> {
    let paths: Vec<(Uuid, Uuid, String, bool)> = sqlx::query_as(
        "SELECT l.id,p.id,p.path,EXISTS (SELECT FROM libraries_config c WHERE c.library_path_id=p.id
             AND c.library_id=l.id AND c.key='share_type' AND c.value='smb')
         FROM library_paths p JOIN libraries l ON l.id=p.library_id
         WHERE l.removed_at IS NULL ORDER BY l.name,p.path",
    )
    .fetch_all(pool)
    .await?;
    // A path is on a share when its settings say so, not by how it is written.
    let (mut remote, mut roots) = (Vec::new(), Vec::new());
    for (library, path_id, path, smb) in paths {
        if !smb {
            roots.push((library.to_string(), path));
            continue;
        }
        // The disk of a proven local folder says it without the network.
        let root = library::volume::Root::load(pool, path_id)
            .await
            .map_err(ApiError::unavailable)?;
        if root.local_path.is_some()
            && let Ok(Ok(folder)) = library::volume::near(pool, &root).await
            && let Some(folder) = folder.to_str()
        {
            roots.push((library.to_string(), folder.to_owned()));
        } else if let Some(server) = smb::load_path(pool, library, path_id, &path)
            .await
            .map_err(ApiError::unavailable)?
        {
            remote.push((library, server));
        }
    }
    let data = crate::storage::dir("");
    // A lost network mount can block a file system call. Answer without then.
    let mut volumes: Vec<Volume> = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || super::system::disks(&data, &roots)),
    )
    .await
    .ok()
    .and_then(std::result::Result::ok)
    .unwrap_or_default()
    .into_iter()
    .map(|disk| Volume {
        mount: disk.mount,
        total_bytes: disk.total_bytes,
        available_bytes: disk.available_bytes,
        data: disk.data,
        network: false,
        libraries: disk
            .libraries
            .iter()
            .filter_map(|id| id.parse().ok())
            .collect(),
    })
    .collect();
    for (library, server) in remote {
        let mount = format!("smb://{}:{}/{}", server.host, server.port, server.share);
        if let Some(volume) = volumes.iter_mut().find(|volume| volume.mount == mount) {
            if !volume.libraries.contains(&library) {
                volume.libraries.push(library);
            }
            continue;
        }
        let (total_bytes, available_bytes) = share_space(&mount, server).unwrap_or_default();
        volumes.push(Volume {
            mount,
            total_bytes,
            available_bytes,
            data: false,
            network: true,
            libraries: vec![library],
        });
    }
    Ok(volumes)
}
