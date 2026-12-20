use super::models;
use anyhow::{Context, Result, ensure};
use ort::{ep, session::Session, value::TensorRef};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub const BATCH: usize = 8;
const WIDTH: usize = 1280;
type Output = (Vec<f32>, Vec<f32>);

fn providers() -> Vec<(String, ep::ExecutionProviderDispatch)> {
    let mut list = Vec::new();
    #[cfg(target_os = "macos")]
    {
        use ep::coreml::{ComputeUnits, ModelFormat};
        for (name, units) in [
            ("coreml:all", ComputeUnits::All),
            ("coreml:gpu", ComputeUnits::CPUAndGPU),
            ("coreml:ane", ComputeUnits::CPUAndNeuralEngine),
        ] {
            list.push((
                name.into(),
                ep::CoreML::default()
                    .with_model_format(ModelFormat::MLProgram)
                    .with_compute_units(units)
                    .build()
                    .error_on_failure(),
            ));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // ML adapters are independent of video encoders. Probe the runtime even
        // for cards which cannot encode a single video frame.
        let count = adapter_count().clamp(1, 32);
        for i in 0..count {
            #[cfg(target_os = "windows")]
            list.push((
                format!("directml:{i}"),
                ep::DirectML::default()
                    .with_device_id(i)
                    .build()
                    .error_on_failure(),
            ));
            #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
            list.push((
                format!("cuda:{i}"),
                ep::CUDA::default()
                    .with_device_id(i)
                    .with_conv_algorithm_search(ep::cuda::ConvAlgorithmSearch::Heuristic)
                    .build()
                    .error_on_failure(),
            ));
            #[cfg(not(any(
                target_os = "windows",
                all(target_os = "linux", target_arch = "aarch64")
            )))]
            list.push((
                format!("webgpu:{i}"),
                ep::WebGPU::default()
                    .with_device_id(i)
                    .build()
                    .error_on_failure(),
            ));
        }
    }
    list
}

#[cfg(target_os = "windows")]
fn adapter_count() -> i32 {
    std::process::Command::new("powershell.exe")
        .args([
            "-NonInteractive",
            "-NoProfile",
            "-Command",
            "(Get-CimInstance Win32_VideoController).Name",
        ])
        .output()
        .ok()
        .map(|r| String::from_utf8_lossy(&r.stdout).lines().count() as i32)
        .unwrap_or(1)
}
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn adapter_count() -> i32 {
    let nvidia = std::env::var("CUDA_VISIBLE_DEVICES")
        .map(|list| {
            list.split(',')
                .filter(|v| !v.is_empty() && *v != "-1")
                .count() as i32
        })
        .unwrap_or_else(|_| {
            std::fs::read_dir("/dev")
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_prefix("nvidia")
                        .and_then(|n| n.parse::<u32>().ok())
                        .is_some()
                })
                .count() as i32
        });
    if cfg!(target_arch = "aarch64") {
        return nvidia;
    }
    let drm = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .count() as i32;
    drm.max(nvidia)
}

fn session(
    env: &ort::environment::Environment,
    path: &Path,
    provider: Option<ep::ExecutionProviderDispatch>,
) -> Result<Session> {
    let mut builder = Session::builder(env)?
        .with_intra_threads(2)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_parallel_execution(false)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(ep) = provider {
        builder = builder
            .with_memory_pattern(false)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_execution_providers([ep])
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok(builder.commit_from_file(path)?)
}

fn predict(session: &mut Session, input: &[f32]) -> Result<Output> {
    let tensor = TensorRef::from_array_view(([BATCH, 128, 96], input))?;
    let out = session.run(ort::inputs![tensor])?;
    let embedding = out
        .get("embeddings")
        .context("missing embeddings")?
        .try_extract_tensor::<f32>()?
        .1;
    let probs = out
        .get("activations")
        .context("missing activations")?
        .try_extract_tensor::<f32>()?
        .1;
    ensure!(
        embedding.len() == BATCH * WIDTH
            && probs.len() == BATCH * 400
            && embedding.iter().chain(probs).all(|n| n.is_finite()),
        "invalid model output"
    );
    Ok((embedding.to_vec(), probs.to_vec()))
}

fn timed(session: &mut Session, input: &[f32]) -> Result<(Output, u64)> {
    predict(session, input)?;
    let mut samples = [0; 5];
    let mut result = None;
    for sample in &mut samples {
        let start = Instant::now();
        result = Some(predict(session, input)?);
        *sample = start.elapsed().as_micros() as u64;
    }
    samples.sort_unstable();
    Ok((result.expect("non-empty batch"), samples[2]))
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut x, mut y) = (0., 0., 0.);
    for (a, b) in a.iter().zip(b) {
        dot += a * b;
        x += a * a;
        y += b * b;
    }
    dot / (x * y).sqrt().max(1e-12)
}

struct Engine {
    primary: Session,
    backup: Option<Session>,
    heads: Vec<(String, Session)>,
    selected: String,
    timings: Value,
    last_used: Instant,
}

impl Engine {
    fn load(dir: &Path, input: &[f32]) -> Result<Self> {
        let env = ort::init()
            .with_telemetry(false)
            .with_name("heya-sonic")
            .build()?;
        let path = models::path(dir, models::BASE);
        let mut cpu = session(&env, &path, None)?;
        let (reference, mut best) = timed(&mut cpu, input)?;
        let mut selected = "cpu".to_owned();
        let mut timings = json!({"cpu":{"us":best,"verified":true}});
        let mut winner = None;
        for (name, provider) in providers() {
            let Ok(mut candidate) = session(&env, &path, Some(provider)) else {
                timings[&name] = json!({"verified":false,"error":"provider_unavailable"});
                continue;
            };
            let Ok((result, elapsed)) = timed(&mut candidate, input) else {
                timings[&name] = json!({"verified":false,"error":"inference_failed"});
                continue;
            };
            let similarity = reference
                .0
                .as_chunks::<WIDTH>()
                .0
                .iter()
                .zip(result.0.as_chunks::<WIDTH>().0)
                .map(|(cpu, accelerated)| cosine(cpu, accelerated))
                .fold(1_f32, f32::min);
            let verified = similarity >= 0.995;
            timings[&name] = json!({"us":elapsed,"cosine":similarity,"verified":verified});
            if verified && elapsed < best {
                selected = name;
                best = elapsed;
                winner = Some(candidate);
            }
        }
        let (primary, backup) = match winner {
            Some(model) => (model, Some(cpu)),
            None => (cpu, None),
        };
        let mut heads = Vec::new();
        for name in models::manifest().into_keys().filter(|s| s != models::BASE) {
            heads.push((
                name.clone(),
                session(&env, &models::path(dir, &name), None)?,
            ));
        }
        Ok(Self {
            primary,
            backup,
            heads,
            selected,
            timings,
            last_used: Instant::now(),
        })
    }

    fn analyze(&mut self, input: &[f32]) -> Result<(Vec<f32>, Value)> {
        self.last_used = Instant::now();
        let (embeddings, styles) = match predict(&mut self.primary, input) {
            Ok(x) => x,
            Err(err) => {
                let Some(cpu) = self.backup.take() else {
                    return Err(err);
                };
                self.primary = cpu;
                self.selected = "cpu".into();
                predict(&mut self.primary, input)?
            }
        };
        let mut tags = json!({});
        for (name, head) in &mut self.heads {
            let input = TensorRef::from_array_view(([BATCH, WIDTH], embeddings.as_slice()))?;
            let result = head.run(ort::inputs![input])?;
            let values = result[0].try_extract_tensor::<f32>()?.1;
            ensure!(
                values.len() == BATCH * 2 && values.iter().all(|n| (0.0..=1.0).contains(n)),
                "invalid classifier output"
            );
            let pos = usize::from(matches!(
                name.as_str(),
                "voice_instrumental" | "mood_party" | "mood_sad" | "mood_relaxed"
            ));
            let prob = values
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| p[pos])
                .sum::<f32>()
                / BATCH as f32;
            tags[if name == "voice_instrumental" {
                "voice"
            } else {
                name.as_str()
            }] = json!(prob);
        }
        let labels: Vec<String> = serde_json::from_str(include_str!("genres.json"))?;
        let mut genres: Vec<_> = mean(&styles, 400).into_iter().enumerate().collect();
        genres.sort_by(|a, b| b.1.total_cmp(&a.1));
        let genres: Vec<_> = genres
            .into_iter()
            .take(5)
            .map(|(i, score)| json!({"name":labels[i],"score":score}))
            .collect();
        let mut vector = mean(&embeddings, WIDTH);
        let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
        ensure!(norm > 1e-8, "empty embedding");
        for x in &mut vector {
            *x /= norm;
        }
        Ok((
            vector,
            json!({"provider":self.selected,"timings":self.timings,"styles":genres,"tags":tags}),
        ))
    }
}
fn mean(data: &[f32], width: usize) -> Vec<f32> {
    let mut result = vec![0.; width];
    for row in data.chunks_exact(width) {
        for (x, y) in result.iter_mut().zip(row) {
            *x += y / BATCH as f32;
        }
    }
    result
}

static MODEL: LazyLock<Mutex<Option<Engine>>> = LazyLock::new(Default::default);
pub fn loaded() -> bool {
    MODEL.try_lock().is_ok_and(|s| s.is_some())
}
pub fn unload() {
    if let Ok(mut engine) = MODEL.try_lock()
        && engine
            .as_ref()
            .is_some_and(|e| e.last_used.elapsed() > Duration::from_secs(120))
    {
        *engine = None;
    }
}
pub fn analyze(dir: &Path, input: &[f32]) -> Result<(Vec<f32>, Value)> {
    let mut session = MODEL.lock().unwrap();
    if session.is_none() {
        *session = Some(Engine::load(dir, input)?);
    }
    session.as_mut().unwrap().analyze(input)
}
