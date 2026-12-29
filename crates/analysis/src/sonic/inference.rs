use super::models;
use anyhow::{Context, Result, ensure};
use ort::{ep, session::Session, value::TensorRef};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

pub const BATCH: usize = 8;
const WIDTH: usize = 1280;
type Output = (Vec<f32>, Vec<f32>);

fn providers() -> Vec<(String, ep::ExecutionProviderDispatch)> {
    let mut list = Vec::new();
    // To compare the vectors of an accelerator with those of the processor.
    #[cfg(test)]
    if std::env::var_os("HEYA_TEST_CPU").is_some() {
        return list;
    }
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
            #[cfg(all(target_os = "linux", any(target_arch = "aarch64", heya_ort = "cuda")))]
            list.push((
                format!("cuda:{i}"),
                ep::CUDA::default()
                    .with_device_id(i)
                    .with_conv_algorithm_search(ep::cuda::ConvAlgorithmSearch::Heuristic)
                    .build()
                    .error_on_failure(),
            ));
            #[cfg(all(target_os = "linux", target_arch = "x86_64", heya_ort = "openvino"))]
            list.push((
                format!("openvino:{i}"),
                ep::OpenVINO::default()
                    .with_device_type(format!("GPU.{i}"))
                    .build()
                    .error_on_failure(),
            ));
            #[cfg(not(any(
                target_os = "windows",
                all(target_os = "linux", target_arch = "aarch64"),
                heya_ort = "cuda",
                heya_ort = "openvino"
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
    if cfg!(any(target_arch = "aarch64", heya_ort = "cuda")) {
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

// ort permits one environment per process. Keep it across idle session reloads.
pub(super) fn environment() -> Result<&'static ort::environment::Environment> {
    static ENV: LazyLock<ort::Result<ort::environment::Environment>> = LazyLock::new(|| {
        ort::init()
            .with_telemetry(false)
            .with_name("heya-sonic")
            .build()
    });
    ENV.as_ref().map_err(|error| anyhow::anyhow!("{error}"))
}

pub(super) fn session(
    env: &ort::environment::Environment,
    path: &Path,
    provider: Option<ep::ExecutionProviderDispatch>,
) -> Result<Session> {
    let mut builder = Session::builder(env)?
        .with_intra_threads(2)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_parallel_execution(false)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // The beat finder leaves its sizes open, and OpenVINO then fails on a
    // graphics chip. Each piece has the same size.
    if path.ends_with(format!("{}.onnx", models::BEATS)) {
        for (name, size) in [("batch", 1), ("time", FRAMES as i64)] {
            builder = builder
                .with_dimension_override(name, size)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
    }
    // A dynamic sequence can abort the process in Core ML's Metal matrix
    // multiplication. Give the graph the same shape as the padded tensors.
    if path.ends_with(super::video_search::MODEL_FILE) {
        for (name, size) in [
            ("batch_size", 1),
            ("sequence_length", super::video_search::TOKENS as i64),
        ] {
            builder = builder
                .with_dimension_override(name, size)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
    }
    if let Some(ep) = provider {
        // Its errors are told in our words, and the processor takes over.
        builder = builder
            .with_log_level(ort::logging::LogLevel::Fatal)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_memory_pattern(false)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_execution_providers([ep])
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok(builder.commit_from_file(path)?)
}

/// A small model for other modules: on the processor, and on a graphics chip
/// with its name if one is faster and gives the same numbers for a `sample`.
pub fn small(
    path: &Path,
    sample: impl Fn(&mut Session) -> Result<Vec<f32>>,
) -> Result<(Session, Option<(String, Session)>)> {
    let env = environment()?;
    let mut cpu = session(env, path, None)?;
    let time = |session: &mut Session| -> Result<(Vec<f32>, Duration)> {
        // The first run also prepares the device.
        sample(session)?;
        let mut best = Duration::MAX;
        let mut numbers = Vec::new();
        for _ in 0..3 {
            let start = Instant::now();
            numbers = sample(session)?;
            best = best.min(start.elapsed());
        }
        Ok((numbers, best))
    };
    let (wanted, mut best) = time(&mut cpu)?;
    let mut chip = None;
    for (name, provider) in providers() {
        let Ok(mut candidate) = session(env, path, Some(provider)) else {
            continue;
        };
        let Ok((numbers, took)) = time(&mut candidate) else {
            continue;
        };
        if numbers.len() == wanted.len() && cosine(&wanted, &numbers) >= 0.995 && took < best {
            best = took;
            chip = Some((name, candidate));
        }
    }
    Ok((cpu, chip))
}

const STYLE_INPUT: [usize; 3] = [BATCH, 128, 96];
const BEAT_INPUT: [usize; 3] = [1, FRAMES, BANDS];
const AUDIO_INPUT: [usize; 3] = [1, super::semantic::PATCHES, super::semantic::PATCH];

// Identify a failed prediction without logging the samples or a file name.
fn input_description(model: &str, values: usize) -> String {
    let shape = match model {
        models::BASE => STYLE_INPUT,
        models::BEATS => BEAT_INPUT,
        models::AUDIO => AUDIO_INPUT,
        _ => return format!("{values} f32 values"),
    };
    format!("f32 {shape:?} ({values} values)")
}

fn predict(session: &mut Session, input: &[f32]) -> Result<Output> {
    let tensor = TensorRef::from_array_view((STYLE_INPUT, input))?;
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

type Predict = fn(&mut Session, &[f32]) -> Result<Output>;

fn timed(session: &mut Session, input: &[f32], predict: Predict) -> Result<(Output, u64)> {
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
    model: String,
    primary: Session,
    backup: Option<Session>,
    heads: Vec<(String, Session)>,
    selected: String,
    timings: Value,
    last_used: Instant,
}

impl Engine {
    fn load(dir: &Path, input: &[f32]) -> Result<Self> {
        Self::select(dir, input, models::BASE, WIDTH, predict)
    }

    fn select(dir: &Path, input: &[f32], model: &str, width: usize, run: Predict) -> Result<Self> {
        let env = environment()?;
        let path = models::path(dir, model);
        let mut cpu = session(env, &path, None)?;
        let (reference, mut best) = timed(&mut cpu, input, run)?;
        let mut selected = "cpu".to_owned();
        let mut timings = json!({"cpu":{"us":best,"verified":true}});
        let mut winner = None;
        // Core ML needs minutes to build the CLAP2 audio encoder, at every
        // start, to save half a second a window. The processor serves it, and
        // the beat finder, which the same kind of network is.
        let accelerators = if cfg!(target_os = "macos") && model != models::BASE {
            Vec::new()
        } else {
            providers()
        };
        for (name, provider) in accelerators {
            let Ok(mut candidate) = session(env, &path, Some(provider)) else {
                timings[&name] = json!({"verified":false,"error":"provider_unavailable"});
                continue;
            };
            let (result, elapsed) = match timed(&mut candidate, input, run) {
                Ok(found) => found,
                Err(error) => {
                    let error = format!("{error:#}");
                    let error = error.lines().rfind(|line| !line.trim().is_empty());
                    tracing::warn!(target: "heya::sonic::inference",
                        model,
                        provider = name,
                        error,
                        "this device cannot run the model, trying the next"
                    );
                    timings[&name] = json!({"verified":false,"error":"inference_failed"});
                    continue;
                }
            };
            let similarity = reference
                .0
                .chunks_exact(width)
                .zip(result.0.chunks_exact(width))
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
        for name in models::manifest()
            .into_keys()
            .filter(|name| model == models::BASE && models::is_head(name))
        {
            heads.push((name.clone(), session(env, &models::path(dir, &name), None)?));
        }
        Ok(Self {
            model: model.to_owned(),
            primary,
            backup,
            heads,
            selected,
            timings,
            last_used: Instant::now(),
        })
    }

    fn run(&mut self, input: &[f32], predict: Predict) -> Result<Output> {
        self.last_used = Instant::now();
        match predict(&mut self.primary, input) {
            Ok(x) => Ok(x),
            Err(err) => {
                let Some(cpu) = self.backup.take() else {
                    return Err(err);
                };
                tracing::warn!(target: "heya::sonic::inference",
                    model = self.model,
                    input = %input_description(&self.model, input.len()),
                    provider = self.selected,
                    error = %format!("{err:#}"),
                    "a model failed on this device, the processor takes over"
                );
                self.primary = cpu;
                self.selected = "cpu".into();
                predict(&mut self.primary, input)
            }
        }
    }

    fn analyze(&mut self, input: &[f32]) -> Result<(Vec<f32>, Value)> {
        let (embeddings, styles) = self.run(input, predict)?;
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
static AUDIO: LazyLock<Mutex<Option<Engine>>> = LazyLock::new(Default::default);

pub fn loaded() -> bool {
    MODEL.try_lock().is_ok_and(|s| s.is_some())
}
pub fn audio_loaded() -> bool {
    AUDIO.try_lock().is_ok_and(|s| s.is_some())
}
/// The two networks of the beat finder, for one song. Songs share the network
/// that finds beats and take turns for each piece. All else runs side by side,
/// so that a graphics chip does not wait for the processor.
pub(super) struct Beats<'a> {
    dir: &'a Path,
    mel: Session,
}
static BEATS: LazyLock<Mutex<Option<Engine>>> = LazyLock::new(Default::default);
/// The small network before it, one for each song at once.
static MELS: Mutex<Vec<Session>> = Mutex::new(Vec::new());

/// Bands and frames of one piece: 15 seconds at 50 frames.
const BANDS: usize = 128;
const FRAMES: usize = 750;

fn predict_beats(session: &mut Session, input: &[f32]) -> Result<Output> {
    let tensor = TensorRef::from_array_view((BEAT_INPUT, input))?;
    let out = session.run(ort::inputs![tensor])?;
    let read = |name: &str| -> Result<Vec<f32>> {
        let found = out.get(name).context("missing beats")?;
        let found = found.try_extract_tensor::<f32>()?.1;
        ensure!(
            found.len() == FRAMES && found.iter().all(|n| n.is_finite()),
            "invalid beats"
        );
        Ok(found.to_vec())
    };
    Ok((read("beat")?, read("downbeat")?))
}

impl heya_audio::beats::Networks for Beats<'_> {
    fn mel(&mut self, wave: &[f32]) -> Result<Vec<f32>> {
        let tensor = TensorRef::from_array_view(([1, wave.len()], wave))?;
        let out = self.mel.run(ort::inputs![tensor])?;
        Ok(out[0].try_extract_tensor::<f32>()?.1.to_vec())
    }

    fn beats(&mut self, piece: &[f32]) -> Result<Output> {
        let mut slot = BEATS.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            let net = Engine::select(
                self.dir,
                &heya_audio::beats::sample(),
                models::BEATS,
                FRAMES,
                predict_beats,
            )?;
            tracing::info!(target: "heya::sonic::inference", provider = net.selected, timings = %net.timings, "beat finder");
            *slot = Some(net);
        }
        slot.as_mut()
            .expect("just loaded")
            .run(piece, predict_beats)
    }
}

/// Let `work` use the beat finder for a song. Others may do so at the same time.
pub(super) fn beats<T>(dir: &Path, work: impl FnOnce(&mut Beats) -> Result<T>) -> Result<T> {
    let ready = MELS.lock().unwrap_or_else(PoisonError::into_inner).pop();
    let mel = match ready {
        Some(mel) => mel,
        None => session(environment()?, &models::path(dir, models::MEL), None)?,
    };
    let mut nets = Beats { dir, mel };
    let found = work(&mut nets);
    MELS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(nets.mel);
    found
}

pub fn unload() {
    if let Ok(mut beats) = BEATS.try_lock()
        && beats
            .as_ref()
            .is_some_and(|net| net.last_used.elapsed() > Duration::from_secs(900))
    {
        *beats = None;
        MELS.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }
    for model in [&MODEL, &AUDIO] {
        if let Ok(mut engine) = model.try_lock()
            && engine
                .as_ref()
                .is_some_and(|e| e.last_used.elapsed() > Duration::from_secs(900))
        {
            *engine = None;
        }
    }
}

fn predict_audio(session: &mut Session, input: &[f32]) -> Result<Output> {
    let tensor = TensorRef::from_array_view((AUDIO_INPUT, input))?;
    let out = session.run(ort::inputs!["patches" => tensor])?;
    let embedding = out
        .get("audio_embeds")
        .context("missing CLAP audio embedding")?
        .try_extract_tensor::<f32>()?
        .1;
    Ok((super::semantic::normalize(embedding.to_vec())?, Vec::new()))
}

pub fn audio(dir: &Path, windows: &[Vec<f32>]) -> Result<Vec<f32>> {
    let mut slot = AUDIO.lock().unwrap();
    if slot.is_none() {
        let first = windows.first().context("missing CLAP input")?;
        let engine = Engine::select(
            dir,
            first,
            models::AUDIO,
            super::semantic::WIDTH,
            predict_audio,
        )?;
        tracing::info!(target: "heya::sonic::inference", provider = engine.selected, timings = %engine.timings, "CLAP audio provider");
        *slot = Some(engine);
    }
    let engine = slot.as_mut().unwrap();
    let mut sum = vec![0.; super::semantic::WIDTH];
    for window in windows {
        let (embedding, _) = engine.run(window, predict_audio)?;
        for (total, x) in sum.iter_mut().zip(embedding) {
            *total += x;
        }
    }
    super::semantic::normalize(sum)
}
pub fn analyze(dir: &Path, input: &[f32]) -> Result<(Vec<f32>, Value)> {
    let mut session = MODEL.lock().unwrap();
    if session.is_none() {
        *session = Some(Engine::load(dir, input)?);
    }
    session.as_mut().unwrap().analyze(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_reports_the_shape_and_the_actual_input_length() {
        let sample = heya_audio::beats::sample();
        assert_eq!(
            input_description(models::BEATS, sample.len()),
            "f32 [1, 750, 128] (96000 values)"
        );
        assert_eq!(
            input_description(models::BASE, 0),
            "f32 [8, 128, 96] (0 values)"
        );
        assert_eq!(
            input_description(models::AUDIO, 2),
            format!("f32 {AUDIO_INPUT:?} (2 values)")
        );
    }
}
