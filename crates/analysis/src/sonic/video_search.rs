//! Local text retrieval for movies and series. Only the worker fetches files.
//! The HTTP process can always fall back to ordinary title matching.
use anyhow::{Context, Result, ensure};
use ort::{session::Session, value::TensorRef};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    path::{Path, PathBuf},
    sync::{LazyLock, mpsc},
    time::{Duration, Instant},
};
use tokenizers::Tokenizer;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const VERSION: &str = "multilingual-minilm-e8f8c211-v1";
const ROOT: &str = "https://huggingface.co/sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2/resolve/e8f8c211226b894fcb81acc59f3b34ba3efd5f42";
pub(super) const MODEL_FILE: &str = "video-minilm.onnx";
const FILES: [(&str, &str, usize, &str); 2] = [
    (
        MODEL_FILE,
        "onnx/model.onnx",
        470_301_610,
        "10f7a088420252b26caf819236ca2c9d2987afd0fc06fec7553b542a5655a05a",
    ),
    (
        "tokenizer.json",
        "tokenizer.json",
        9_081_518,
        "2c3387be76557bd40970cec13153b3bbf80407865484b209e655e5e4729076b8",
    ),
];
const WIDTH: usize = 384;
pub(super) const TOKENS: usize = 128;

fn directory() -> PathBuf {
    crate::storage::dir("models/video/multilingual-minilm-e8f8c211")
}

async fn prepare() -> Result<()> {
    let dir = directory();
    tokio::fs::create_dir_all(&dir).await?;
    let client = crate::pinned::client()?;
    for (name, remote, size, hash) in FILES {
        crate::pinned::fetch(
            &client,
            &format!("{ROOT}/{remote}"),
            size,
            hash,
            &dir.join(name),
        )
        .await?;
    }
    Ok(())
}

struct Encoder {
    tokenizer: Tokenizer,
    cpu: Session,
    chip: Option<(String, Session)>,
}

impl Encoder {
    fn load(dir: &Path, worker: bool) -> Result<Self> {
        for (name, _, size, hash) in FILES {
            crate::pinned::verify(&dir.join(name), size, hash)?;
        }
        let tokenizer = Tokenizer::from_file(dir.join(FILES[1].0))
            .map_err(|e| anyhow::anyhow!("video tokenizer: {e}"))?;
        let path = dir.join(MODEL_FILE);
        // Keep device compilation out of the first interactive search.
        let (cpu, chip) = if worker {
            super::inference::small(&path, |session| {
                encode(
                    &tokenizer,
                    session,
                    "A lost explorer searches for a way home through a winter storm.",
                )
            })?
        } else {
            (
                super::inference::session(super::inference::environment()?, &path, None)?,
                None,
            )
        };
        Ok(Self {
            tokenizer,
            cpu,
            chip,
        })
    }

    fn embed(&mut self, text: &str) -> Result<Vec<f32>> {
        if let Some((_, session)) = &mut self.chip {
            if let Ok(vector) = encode(&self.tokenizer, session, text) {
                return Ok(vector);
            }
            self.chip = None;
        }
        encode(&self.tokenizer, &mut self.cpu, text)
    }
}

fn encode(tokenizer: &Tokenizer, session: &mut Session, text: &str) -> Result<Vec<f32>> {
    let tokens = tokenizer
        .encode(text, true)
        .map_err(|_| anyhow::anyhow!("video tokenization failed"))?;
    let mut ids: Vec<i64> = tokens.get_ids().iter().map(|&id| i64::from(id)).collect();
    if ids.len() > TOKENS {
        // Preserve the tokenizer's end marker at the truncation boundary.
        ids[TOKENS - 1] = ids[ids.len() - 1];
        ids.truncate(TOKENS);
    }
    let valid = ids.len();
    ids.resize(TOKENS, 1); // The pinned tokenizer's pad ID.
    let mut mask = [0_i64; TOKENS];
    mask[..valid].fill(1);
    let types = [0_i64; TOKENS];
    let shape = [1, ids.len()];
    let output = session.run(ort::inputs![
        "input_ids" => TensorRef::from_array_view((shape, ids.as_slice()))?,
        "attention_mask" => TensorRef::from_array_view((shape, mask.as_slice()))?,
        "token_type_ids" => TensorRef::from_array_view((shape, types.as_slice()))?
    ])?;
    let (_, hidden) = output
        .get("last_hidden_state")
        .context("missing MiniLM output")?
        .try_extract_tensor::<f32>()?;
    ensure!(
        hidden.len() == ids.len() * WIDTH,
        "unexpected MiniLM output size"
    );
    pool_tokens(&hidden[..valid * WIDTH])
}

// After removing padding, normalizing the sum is equivalent to
// normalizing the attention-masked mean.
fn pool_tokens(hidden: &[f32]) -> Result<Vec<f32>> {
    let mut vector = vec![0_f32; WIDTH];
    for token in hidden.as_chunks::<WIDTH>().0 {
        for (sum, value) in vector.iter_mut().zip(token) {
            *sum += value;
        }
    }
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    ensure!(norm.is_finite() && norm > 1e-8, "invalid MiniLM vector");
    for x in &mut vector {
        *x /= norm;
    }
    Ok(vector)
}

struct Request {
    text: String,
    worker: bool,
    reply: oneshot::Sender<Option<Vec<f32>>>,
}

// One bounded queue per process. No prompt or per-account result is cached.
fn serve(requests: mpsc::Receiver<Request>) {
    let mut encoder = None;
    let mut retry = Instant::now();
    loop {
        let request = match requests.recv_timeout(Duration::from_secs(300)) {
            Ok(r) => r,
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
            match Encoder::load(&directory(), request.worker) {
                Ok(model) => encoder = Some(model),
                Err(error) => {
                    tracing::debug!(target: "heya::sonic::video_search", %error,"video search model unavailable");
                    retry = Instant::now() + Duration::from_secs(60);
                }
            }
        }
        let vector = encoder
            .as_mut()
            .and_then(|model| model.embed(&request.text).ok());
        let _ = request.reply.send(vector);
    }
}

async fn embed(text: String, worker: bool) -> Option<Vec<f32>> {
    static REQUESTS: LazyLock<Option<mpsc::SyncSender<Request>>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel(8);
        std::thread::Builder::new()
            .name("video-text".into())
            .spawn(move || serve(rx))
            .ok()?;
        Some(tx)
    });
    let (reply, rx) = oneshot::channel();
    REQUESTS
        .as_ref()?
        .try_send(Request {
            text,
            reply,
            worker,
        })
        .ok()?;
    let timeout = if worker {
        // Core ML can spend more than three minutes compiling the first
        // session. The worker checks cancellation independently of this wait.
        Duration::from_secs(600)
    } else {
        Duration::from_secs(3)
    };
    tokio::time::timeout(timeout, rx).await.ok()?.ok()?
}

pub async fn query(text: &str) -> Option<Vec<f32>> {
    embed(text.trim().to_owned(), false).await
}

// Build the fixture as the worker does. Verifying a cold model in a debug
// build can exceed the HTTP deadline before the first query runs.
#[cfg(any(test, feature = "testing"))]
pub async fn fixture_vector(text: &str) -> Result<Option<Vec<f32>>> {
    if std::env::var_os("HEYA_TEST_VIDEO_MODEL").is_none()
        || !directory().join(MODEL_FILE).is_file()
    {
        return Ok(None);
    }
    embed(text.to_owned(), true)
        .await
        .context("could not encode fixture story")
        .map(Some)
}

// A rare word such as an occupation or place can distinguish two similar
// plots. Common short words and repetitions should not dominate the score.
pub fn terms(text: &str) -> Vec<String> {
    let lowercase = text.to_lowercase();
    let mut keys: Vec<String> = lowercase
        .split(|c: char| !c.is_alphabetic())
        .filter(|s| s.chars().count() >= 4)
        .map(str::to_owned)
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

#[derive(sqlx::FromRow)]
struct Document {
    id: Uuid,
    text: Option<String>,
    story: Option<String>,
    words: Option<String>,
    previous: Option<Vec<u8>>,
}

// Scan by primary key in bounded pages. A join to details is made only for
// this page, and no transaction is held during download or inference.
async fn page(pool: &PgPool, after: Option<Uuid>) -> Result<Vec<Document>> {
    Ok(sqlx::query_as(
        "WITH page AS MATERIALIZED (
           SELECT e.id,e.display_title FROM entities e JOIN libraries l ON l.id=e.library_id
           WHERE e.available AND l.removed_at IS NULL AND e.kind IN ('movie','series')
             AND ($1::uuid IS NULL OR e.id>$1) ORDER BY e.id LIMIT 128
         )
         SELECT p.id,CASE WHEN d.overview IS NOT NULL OR d.words IS NOT NULL OR d.tagline IS NOT NULL
           THEN concat_ws('. ',d.overview,d.words,d.tagline,p.display_title) END AS text,
           d.overview AS story,d.words,
           CASE WHEN v.model=$2 THEN v.fingerprint END AS previous
         FROM page p LEFT JOIN video_embeddings v ON v.entity_id=p.id
         CROSS JOIN LATERAL (
           SELECT max(value) FILTER (WHERE key='overview') AS overview,
                  max(value) FILTER (WHERE key='tagline') AS tagline,
                  string_agg(value,', ' ORDER BY key,ordinal) FILTER (WHERE key IN ('genre','keyword','theme')) AS words
           FROM entity_fields WHERE field_type='detail' AND entity_id=p.id
             AND key IN ('overview','tagline','keyword','genre','theme') AND btrim(value)<>''
         ) d ORDER BY p.id"
    ).bind(after).bind(VERSION).fetch_all(pool).await?)
}

// Keep the same embedding space available during the background refresh.
// The recipe marker and separators distinguish a new split even if the
// flattened text did not change.
fn fingerprint(text: &str, story: Option<&str>, words: Option<&str>) -> Vec<u8> {
    let mut hash = Sha256::new();
    for field in [
        "story+words/1",
        text,
        story.unwrap_or_default(),
        words.unwrap_or_default(),
    ] {
        hash.update(field.as_bytes());
        hash.update([0]);
    }
    hash.finalize().to_vec()
}

async fn document_vector(
    text: &str,
    story: Option<String>,
    words: Option<String>,
) -> Result<Vec<f32>> {
    // Separate token windows keep a long plot from crowding out the themes.
    // Normalize their mean, so one existing pgvector entry still suffices.
    let mut parts = Vec::with_capacity(WIDTH * 2);
    for part in [story.as_deref(), words.as_deref()].into_iter().flatten() {
        parts.extend(
            embed(part.chars().take(8192).collect(), true)
                .await
                .context("video encoder unavailable")?,
        );
    }
    if parts.is_empty() {
        return embed(text.to_owned(), true)
            .await
            .context("video encoder unavailable");
    }
    pool_tokens(&parts)
}

async fn index(pool: &PgPool) -> Result<()> {
    let enabled: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_extension WHERE extname='vector')")
            .fetch_one(pool)
            .await?;
    if !enabled {
        return Ok(());
    }
    let mut prepared = false;
    let mut after = None;
    loop {
        let rows = page(pool, after).await?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in rows {
            after = Some(row.id);
            let Some(text) = row.text else {
                if row.previous.is_some() {
                    sqlx::query("DELETE FROM video_embeddings WHERE entity_id=$1")
                        .bind(row.id)
                        .execute(pool)
                        .await?;
                }
                continue;
            };
            let fingerprint = fingerprint(&text, row.story.as_deref(), row.words.as_deref());
            if row.previous.as_ref() == Some(&fingerprint) {
                continue;
            }
            if !prepared {
                prepare().await?;
                prepared = true;
            }
            let text: String = text.chars().take(8192).collect();
            let keys = terms(&text);
            let vector = document_vector(&text, row.story, row.words).await?;
            sqlx::query(
                "INSERT INTO video_embeddings(entity_id,model,fingerprint,embedding,terms)
                 SELECT id,$2,$3,$4,$5 FROM entities WHERE id=$1 AND available
                 ON CONFLICT(entity_id) DO UPDATE SET model=excluded.model,
                 fingerprint=excluded.fingerprint,embedding=excluded.embedding,terms=excluded.terms",
            )
            .bind(row.id)
            .bind(VERSION)
            .bind(fingerprint)
            .bind(vector)
            .bind(keys)
            .execute(pool)
            .await?;
        }
    }
}

pub async fn follow(pool: PgPool, stop: CancellationToken) -> Result<()> {
    loop {
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            result = index(&pool) => if let Err(error) = result {
                tracing::warn!(target: "heya::sonic::video_search", %error, "could not update film and series search");
            }
        }
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            () = tokio::time::sleep(Duration::from_secs(900)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_word_counts_once() {
        assert_eq!(terms("Sne og is, NY sne. Sne igen! Sne igen."), ["igen"]);
    }

    #[test]
    fn pooling_normalizes_and_rejects_bad_outputs() {
        let mut hidden = vec![0.; WIDTH * 2];
        hidden[0] = 3.;
        hidden[WIDTH + 1] = 4.;
        let vector = pool_tokens(&hidden).unwrap();
        assert_eq!(&vector[..2], &[0.6, 0.8]);
        assert!(pool_tokens(&[0.; WIDTH]).is_err());
        assert!(pool_tokens(&[f32::NAN; WIDTH]).is_err());
    }

    #[tokio::test]
    #[ignore = "requires Docker and disposable PostgreSQL"]
    async fn video_documents_change_with_metadata() -> Result<()> {
        let postgres = crate::test_postgres::Postgres::start().await;
        let (_, pool) = postgres.database("video_documents").await;
        crate::db::migrate(&pool).await?;
        sqlx::raw_sql(
            "INSERT INTO libraries(id,name,kind) VALUES (md5('tv')::uuid,'Evenings','tv');
             INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,available)
             VALUES (md5('drama')::uuid, md5('tv')::uuid,'drama','Quiet Harbour','Quiet Harbour','Quiet Harbour','series',true);
             INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',md5('drama')::uuid,k,0,v FROM (VALUES ('overview','A storm approaches'),('genre','Drama'),('keyword','flood')) s(k,v);"
        ).execute(&pool).await?;
        let first = page(&pool, None).await?.pop().unwrap();
        assert_eq!(
            first.text.as_deref(),
            Some("A storm approaches. Drama, flood. Quiet Harbour")
        );
        assert_eq!(first.story.as_deref(), Some("A storm approaches"));
        assert_eq!(first.words.as_deref(), Some("Drama, flood"));
        assert_ne!(
            fingerprint("A. B", Some("A"), Some("B")),
            fingerprint("A. B", Some("A. B"), None)
        );
        assert!(first.previous.is_none());
        assert!(page(&pool, Some(first.id)).await?.is_empty());
        // A preinstalled fixture permits a full round without a network request.
        if std::env::var_os("HEYA_TEST_VIDEO_MODEL").is_some()
            && directory().join(FILES[0].0).is_file()
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_available_extensions WHERE name='vector')",
            )
            .fetch_one(&pool)
            .await?
        {
            sqlx::query("CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public")
                .execute(&pool)
                .await?;
            index(&pool).await?;
            let fingerprint = page(&pool, None).await?.pop().unwrap().previous.unwrap();
            assert_eq!(
                fingerprint,
                super::fingerprint(
                    first.text.as_deref().unwrap(),
                    first.story.as_deref(),
                    first.words.as_deref()
                )
            );
            let query = query("en storm ved havnen")
                .await
                .context("missing query")?;
            let similarity: f64 = sqlx::query_scalar(
                "SELECT 1-(embedding::public.vector OPERATOR(public.<=>) $1::real[]::public.vector) FROM video_embeddings",
            )
            .bind(query)
            .fetch_one(&pool)
            .await?;
            assert!(similarity.is_finite());
            sqlx::query("UPDATE entity_fields SET value='A calm day' WHERE field_type='detail' AND key='overview'")
                .execute(&pool)
                .await?;
            index(&pool).await?;
            assert_ne!(
                page(&pool, None).await?.pop().unwrap().previous,
                Some(fingerprint)
            );
            sqlx::query("DELETE FROM entity_fields WHERE field_type='detail' AND entity_id=$1")
                .bind(first.id)
                .execute(&pool)
                .await?;
            index(&pool).await?;
            assert!(page(&pool, None).await?.pop().unwrap().previous.is_none());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires the pinned MiniLM files in HEYA_TEST_VIDEO_MODEL"]
    fn danish_and_english_find_the_same_story() -> Result<()> {
        let Ok(dir) = std::env::var("HEYA_TEST_VIDEO_MODEL") else {
            return Ok(());
        };
        let mut encoder = Encoder::load(Path::new(&dir), true)?;
        let first =
            encoder.embed("A sailor is stranded on a desert island after his ship sinks.")?;
        let second =
            encoder.embed("An opera singer prepares for a concert in a crowded theater.")?;
        for q in [
            "en mand overlever alene på en ø",
            "a shipwrecked man on an island",
        ] {
            let v = encoder.embed(q)?;
            let dot = |other: &[f32]| v.iter().zip(other).map(|(x, y)| x * y).sum::<f32>();
            assert!(dot(&first) > dot(&second));
        }
        Ok(())
    }
}
