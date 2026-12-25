//! The HTTP process owns one lazy text encoder. Only the worker fetches files.
use super::{inference, models, semantic};
use anyhow::{Context, Result};
use ort::{session::Session, value::TensorRef};
use sqlx::PgConnection;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, mpsc},
    time::{Duration, Instant},
};
use tokenizers::Tokenizer;
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

const IDLE: Duration = Duration::from_secs(120);
const MAX_VECTORS: usize = 100_000;
const BATCH: usize = 1024;

// A revision comes from the same repeatable-read snapshot as the grant and
// file eligibility checks. Never cache user-specific candidates or results.
type Cache = Arc<Mutex<HashMap<Uuid, (i64, Vec<f32>)>>>;

struct Encoder {
    tokenizer: Tokenizer,
    model: Session,
    cache: Cache,
}

impl Encoder {
    fn load() -> Result<Self> {
        let dir = models::directory()?;
        let tokenizer = Tokenizer::from_file(models::verified(&dir, models::TOKENIZER)?)
            .map_err(|e| anyhow::anyhow!("CLAP tokenizer: {e}"))?;
        let path = models::verified(&dir, models::TEXT)?;
        let model = inference::session(inference::environment()?, &path, None)?;
        Ok(Self {
            tokenizer,
            model,
            cache: Cache::default(),
        })
    }

    fn embed(&mut self, prompt: &str) -> Result<Query> {
        let encoding = self
            .tokenizer
            .encode(prompt, true)
            .map_err(|e| anyhow::anyhow!("CLAP tokenization: {e}"))?;
        // Match OldHeya's RoBERTa special tokens and post-tokenization cap.
        let ids: Vec<_> = encoding
            .get_ids()
            .iter()
            .take(77)
            .map(|&id| i64::from(id))
            .collect();
        let input = TensorRef::from_array_view(([1, ids.len()], ids.as_slice()))?;
        let out = self.model.run(ort::inputs!["input_ids" => input])?;
        let embedding = out
            .get("text_embeds")
            .context("missing CLAP text embedding")?
            .try_extract_tensor::<f32>()?
            .1;
        Ok(Query {
            vector: semantic::normalize(embedding.to_vec())?,
            cache: self.cache.clone(),
        })
    }
}

struct Request {
    prompt: String,
    reply: oneshot::Sender<Option<Query>>,
}

// Keep model initialization, CPU inference, and idle destruction off the
// async runtime. Dropping the encoder also releases its audio vector cache.
fn serve(requests: mpsc::Receiver<Request>) {
    let mut encoder = None;
    let mut retry = Instant::now();
    loop {
        let request = match requests.recv_timeout(IDLE) {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                encoder = None;
                continue;
            }
        };
        if request.reply.is_closed() {
            continue;
        }
        if encoder.is_none() && Instant::now() >= retry {
            match Encoder::load() {
                Ok(model) => encoder = Some(model),
                Err(error) => {
                    tracing::debug!(%error, "CLAP text model unavailable");
                    retry = Instant::now() + Duration::from_secs(30);
                }
            }
        }
        let result = encoder
            .as_mut()
            .and_then(|model| model.embed(&request.prompt).ok());
        let _ = request.reply.send(result);
    }
}

pub(crate) async fn embed(prompt: &str) -> Option<Query> {
    static REQUESTS: LazyLock<Option<mpsc::SyncSender<Request>>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel(8);
        std::thread::Builder::new()
            .name("clap-text".into())
            .spawn(move || serve(rx))
            .ok()?;
        Some(tx)
    });
    let (reply, result) = oneshot::channel();
    REQUESTS
        .as_ref()?
        .try_send(Request {
            prompt: prompt.to_owned(),
            reply,
        })
        .ok()?;
    tokio::time::timeout(Duration::from_secs(8), result)
        .await
        .ok()?
        .ok()?
}

pub(crate) struct Query {
    vector: Vec<f32>,
    cache: Cache,
}

// PostgreSQL array_send(real[]) is a network-order dimensions/flags/type
// header, one dimension (length and lower bound), then length-prefixed floats.
// Fetch it as bytea so SQLx need not decode 51 million individual values on
// async runtime threads for a cold 100k-song search. Reject NULL elements.
fn decode_vector(bytes: &[u8]) -> Option<Vec<f32>> {
    const FLOAT4_OID: i32 = 700;
    let (header, payload) = bytes.split_at_checked(20)?;
    if header[..4] != 1_i32.to_be_bytes()
        || header[4..8] != [0; 4]
        || header[8..12] != FLOAT4_OID.to_be_bytes()
        || header[12..16] != (semantic::WIDTH as i32).to_be_bytes()
        || payload.len() != 8 * semantic::WIDTH
    {
        return None;
    }
    let mut vector = Vec::with_capacity(semantic::WIDTH);
    let mut norm = 0.;
    for &[a, b, c, d, e, f, g, h] in payload.as_chunks::<8>().0 {
        if [a, b, c, d] != 4_i32.to_be_bytes() {
            return None;
        }
        let x = f32::from_be_bytes([e, f, g, h]);
        norm += x * x;
        vector.push(x);
    }
    if (norm - 1.).abs() < 1e-5 {
        Some(vector)
    } else {
        semantic::normalize(vector).ok()
    }
}

impl Query {
    /// Rank only the files selected for this account and snapshot. Stream
    /// cache misses in bounded batches instead of transferring every vector.
    pub(crate) async fn rank(
        &self,
        conn: &mut PgConnection,
        candidates: &[(Uuid, Uuid, i64)],
    ) -> sqlx::Result<Vec<(Uuid, f32)>> {
        let mut scores = HashMap::<Uuid, f32>::new();
        for rows in candidates.chunks(BATCH) {
            let mut cache = self.cache.clone().lock_owned().await;
            let missing: Vec<_> = rows
                .iter()
                .filter_map(|&(_, file, revision)| {
                    cache
                        .get(&file)
                        .is_none_or(|(stored, _)| *stored != revision)
                        .then_some(file)
                })
                .collect();
            let loaded: Vec<(Uuid, i64, Vec<u8>)> = if missing.is_empty() {
                vec![]
            } else {
                sqlx::query_as(
                    "SELECT file_id, xmin::text::bigint, array_send(clap_embedding)
                                FROM sonic_analysis WHERE file_id = ANY($1) AND clap_version = $2
                                    AND clap_embedding IS NOT NULL",
                )
                .bind(&missing)
                .bind(models::CLAP_VERSION)
                .fetch_all(&mut *conn)
                .await?
            };
            let rows = rows.to_vec();
            let text = self.vector.clone();
            let batch = tokio::task::spawn_blocking(move || {
                // Keep the first 100k files warm even when a library exceeds the
                // cache limit. A revision update replaces only its own entry.
                let mut overflow = HashMap::new();
                for (file, revision, vector) in loaded {
                    if let Some(unit) = decode_vector(&vector) {
                        if cache.len() < MAX_VECTORS || cache.contains_key(&file) {
                            cache.insert(file, (revision, unit));
                        } else {
                            overflow.insert(file, (revision, unit));
                        }
                    }
                }
                rows.into_iter()
                    .filter_map(|(id, file, revision)| {
                        let (stored, audio) = cache.get(&file).or_else(|| overflow.get(&file))?;
                        if *stored != revision {
                            return None;
                        }
                        let score = audio.iter().zip(&text).map(|(x, y)| x * y).sum::<f32>();
                        Some((id, score))
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            for (id, score) in batch {
                scores
                    .entry(id)
                    .and_modify(|v| *v = v.max(score))
                    .or_insert(score);
            }
        }
        tokio::task::spawn_blocking(move || {
            let mut scores: Vec<_> = scores.into_iter().collect();
            scores.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            scores
        })
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires Docker and a disposable 1 GB PostgreSQL volume"]
async fn clap_cache_at_100k() -> Result<()> {
    let pg = crate::test_postgres::Postgres::with_storage("1g").await;
    let (_, pool) = pg.database("vectors").await;
    let mut conn = pool.acquire().await?;
    sqlx::query(
        "CREATE TEMP TABLE sonic_analysis(file_id uuid PRIMARY KEY, clap_embedding real[])",
    )
    .execute(&mut *conn)
    .await?;
    let vector = semantic::normalize((0..semantic::WIDTH).map(|i| (i as f32).sin()).collect())?;
    sqlx::query("INSERT INTO sonic_analysis SELECT uuidv7(), $1 FROM generate_series(1,100000)")
        .bind(&vector)
        .execute(&mut *conn)
        .await?;
    sqlx::query("ANALYZE sonic_analysis")
        .execute(&mut *conn)
        .await?;
    let query = Query {
        vector,
        cache: Cache::default(),
    };
    for phase in ["cold", "warm"] {
        let start = Instant::now();
        let candidates =
            sqlx::query_as("SELECT file_id, file_id, xmin::text::bigint FROM sonic_analysis")
                .fetch_all(&mut *conn)
                .await?;
        let scores = query.rank(&mut conn, &candidates).await?;
        println!("{phase} vector lookup and scoring {:?}", start.elapsed());
        assert_eq!(scores.len(), 100_000);
        assert!(scores.iter().all(|(_, score)| *score > 0.999));
        assert_eq!(query.cache.lock().await.len(), MAX_VECTORS);
    }
    Ok(())
}

/// The optional reference file contains one JSON pair per line, [prompt or
/// absolute recording path, normalized OldHeya vector]. No database access.
#[cfg(test)]
#[tokio::test]
#[ignore = "requires HEYA_CLAP_REFERENCE, recordings and pinned models"]
async fn compare_clap_reference() -> Result<()> {
    use super::Volume;
    use std::path::Path;
    let source = std::fs::read_to_string(std::env::var("HEYA_CLAP_REFERENCE")?)?;
    let dir = models::directory()?;
    let mut tracks = Vec::new();
    let mut queries = Vec::new();
    let dot = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(a, b)| a * b).sum::<f32>();
    for line in source.lines() {
        let (name, expected): (String, Vec<f32>) = serde_json::from_str(line)?;
        let path = Path::new(&name);
        let similarity = if path.is_absolute() {
            let file = Volume::open_path(path).await?;
            let vector = semantic::audio(&file, 0, dir.clone()).await?;
            let similarity = dot(&vector, &expected);
            tracks.push((
                path.file_name().unwrap().to_string_lossy().into_owned(),
                vector,
            ));
            similarity
        } else {
            let query = embed(&name).await.context("missing text model")?;
            let similarity = dot(&query.vector, &expected);
            queries.push((name.clone(), query.vector));
            similarity
        };
        println!("{similarity:.7} {name}");
        assert_eq!(expected.len(), semantic::WIDTH);
        assert!(similarity >= 0.995);
    }
    assert!(!tracks.is_empty() && !queries.is_empty());
    for (prompt, text) in queries {
        let mut results: Vec<_> = tracks
            .iter()
            .map(|(track, audio)| (dot(audio, &text), track))
            .collect();
        results.sort_by(|a, b| b.0.total_cmp(&a.0));
        results.truncate(3);
        println!("{prompt} {results:?}");
    }
    Ok(())
}
