//! Select a working FFmpeg pipeline by measuring the actual job. A binary's
//! list of encoders is only a way to narrow down candidates.
use anyhow::{Result, bail};
use schemars::JsonSchema;
use serde::Serialize;
use std::process::Stdio;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command, sync::watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Software,
    VideoToolbox,
    Nvidia,
    Vaapi,
    QuickSync,
    Amf,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Device {
    pub id: String,
    pub engine: Engine,
    pub index: u32,
    pub name: String,
    pub decode: bool,
    pub encode: bool,
    /// OpenCL can tone map this card's VA-API frames.
    #[serde(skip)]
    #[schemars(skip)]
    opencl: bool,
}

#[derive(Clone, Debug)]
pub struct Route {
    decode: Option<Device>,
    encode: Option<Device>,
}
impl Device {
    fn cpu() -> Self {
        Self {
            id: "cpu".into(),
            engine: Engine::Software,
            index: 0,
            name: "CPU".into(),
            decode: true,
            encode: true,
            opencl: false,
        }
    }
    fn init(&self, cmd: &mut Command, name: &str) {
        let n = self.index;
        match self.engine {
            Engine::Vaapi | Engine::QuickSync if !cfg!(windows) => {
                cmd.args([
                    "-init_hw_device",
                    &format!("vaapi={name}:/dev/dri/renderD{n}"),
                ]);
            }
            Engine::QuickSync | Engine::Amf => {
                cmd.args(["-init_hw_device", &format!("d3d11va={name}:{n}")]);
            }
            _ => {}
        }
    }
}

impl Route {
    fn cpu() -> Self {
        Self {
            decode: None,
            encode: None,
        }
    }
    #[cfg(any(test, feature = "testing"))]
    pub fn card(engine: Engine, opencl: bool) -> Self {
        let card = Device {
            id: "card:128".into(),
            engine,
            index: 128,
            opencl,
            ..Device::cpu()
        };
        Self {
            decode: Some(card.clone()),
            encode: Some(card),
        }
    }
    pub fn decoder(&self) -> &str {
        self.decode.as_ref().map_or("cpu", |d| &d.id)
    }
    pub fn encoder(&self) -> &str {
        self.encode.as_ref().map_or("cpu", |d| &d.id)
    }

    pub fn native_scale(&self) -> Option<(&'static str, &'static str)> {
        if self.decoder() != self.encoder() {
            return None;
        }
        match self.encode.as_ref()?.engine {
            Engine::VideoToolbox => Some(("videotoolbox_vld", "scale_vt")),
            Engine::Nvidia => Some(("cuda", "scale_cuda")),
            Engine::Vaapi => Some(("vaapi", "scale_vaapi")),
            // The same card under Linux: only its encoder is another one.
            Engine::QuickSync if !cfg!(windows) => Some(("vaapi", "scale_vaapi")),
            _ => None,
        }
    }

    pub fn native_vaapi(&self) -> Option<(&'static str, &'static str)> {
        self.native_scale().filter(|(format, _)| *format == "vaapi")
    }

    pub fn opencl(&self) -> bool {
        self.encode.as_ref().is_some_and(|device| device.opencl)
    }

    /// `native` says that the frames stay on the card, with filters of VA-API.
    pub fn input(&self, cmd: &mut Command, native: bool) {
        use Engine::*;
        let same = self.decoder() == self.encoder();
        if let Some(device) = &self.encode {
            device.init(cmd, "outdev");
            match device.engine {
                QuickSync => {
                    cmd.args([
                        "-init_hw_device",
                        "qsv=qs@outdev",
                        "-filter_hw_device",
                        if native { "outdev" } else { "qs" },
                    ]);
                }
                Amf | Vaapi => {
                    cmd.args(["-filter_hw_device", "outdev"]);
                }
                _ => {}
            }
        }
        let Some(device) = &self.decode else {
            return;
        };
        let name = if same { "outdev" } else { "indev" };
        if !same {
            device.init(cmd, name);
        }
        match device.engine {
            Vaapi | QuickSync if !cfg!(windows) => {
                cmd.args(["-hwaccel", "vaapi", "-hwaccel_device", name]);
            }
            QuickSync | Amf => {
                cmd.args(["-hwaccel", "d3d11va", "-hwaccel_device", name]);
            }
            Nvidia => {
                cmd.args([
                    "-hwaccel",
                    "cuda",
                    "-hwaccel_device",
                    &device.index.to_string(),
                ]);
            }
            VideoToolbox => {
                cmd.args(["-hwaccel", "videotoolbox"]);
            }
            _ => {}
        }
    }

    pub fn video(&self, cmd: &mut Command, filters: &mut Vec<String>, native: bool) {
        use Engine::*;
        let engine = self.encode.as_ref().map_or(Software, |d| d.engine);
        match engine {
            Software => {
                filters.push("format=yuv420p".into());
                cmd.args(["-c:v", "libx264", "-preset", "veryfast", "-threads:v", "2"]);
            }
            VideoToolbox => {
                if !native {
                    filters.push("format=nv12".into());
                }
                cmd.args([
                    "-c:v",
                    "h264_videotoolbox",
                    "-allow_sw",
                    "0",
                    "-realtime",
                    "1",
                ]);
            }
            Nvidia => {
                if !native {
                    filters.push("format=nv12".into());
                }
                cmd.args([
                    "-c:v",
                    "h264_nvenc",
                    "-gpu",
                    &self.encode.as_ref().unwrap().index.to_string(),
                    "-preset",
                    "p4",
                ]);
            }
            Vaapi | QuickSync | Amf => {
                if !native {
                    filters.push("format=nv12,hwupload=extra_hw_frames=32".into());
                } else if engine == QuickSync {
                    filters.push("hwmap=derive_device=qsv,format=qsv".into());
                }
                cmd.args([
                    "-c:v",
                    match engine {
                        Vaapi => "h264_vaapi",
                        QuickSync => "h264_qsv",
                        _ => "h264_amf",
                    },
                ]);
            }
        }
    }
}

async fn listing(binary: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(binary);
    cmd.args(args);
    match tokio::time::timeout(
        Duration::from_secs(3),
        crate::library::probe::output(cmd, 1024 * 1024),
    )
    .await
    {
        Ok(Ok(Some(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        _ => String::new(),
    }
}

/// Tone maps HDR frames of a VA-API card with OpenCL, without a copy to memory.
/// The peak of 1,000 nits is what `tonemapx` takes. Without it, a film that names
/// a higher one or none gets dark highlights.
/// Of Dolby Vision it takes the HDR10 base layer, as the processor does. Only
/// profile 5 has none, so `reshape` applies the Dolby Vision data. The
/// format at the end is needed: a filter that takes frames of any card would
/// otherwise be given those of OpenCL, which the way back refuses.
pub fn opencl_tone_map(reshape: bool) -> String {
    format!(
        "hwmap=derive_device=opencl,tonemap_opencl=tonemap=bt2390:peak=10:format=nv12:p=bt709:t=bt709:m=bt709:r=tv:apply_dovi={},hwmap=derive_device=vaapi:reverse=1,format=vaapi",
        u8::from(reshape)
    )
}

/// Whether that works on this card: it needs the filter, the card's OpenCL
/// driver and frames that both share. One small picture tells.
async fn tone_maps_with_opencl(node: u32) -> bool {
    static WORKS: LazyLock<Mutex<std::collections::HashSet<u32>>> = LazyLock::new(Default::default);
    if WORKS.lock().unwrap().contains(&node) {
        return true;
    }
    let frames = listing(
        "ffmpeg",
        &[
            "-nostdin",
            "-v",
            "error",
            "-init_hw_device",
            &format!("vaapi=card:/dev/dri/renderD{node}"),
            "-filter_hw_device",
            "card",
            "-f",
            "lavfi",
            "-i",
            "color=gray:s=256x256:r=1:d=1,format=p010,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-vf",
            &format!("hwupload,{},hwdownload,format=nv12", opencl_tone_map(false)),
            "-f",
            "framecrc",
            "-",
        ],
    )
    .await;
    let works = frames
        .lines()
        .any(|line| !line.is_empty() && !line.starts_with('#'));
    if works {
        WORKS.lock().unwrap().insert(node);
    }
    works
}

/// An FFmpeg that can apply Dolby Vision reshaping, which profile 5 needs for
/// correct colors. It has jellyfin-ffmpeg's `tonemapx` filter.
#[derive(Clone, Debug)]
pub struct Reshaper {
    pub program: PathBuf,
    /// It also reshapes VideoToolbox frames with Metal.
    pub metal: bool,
}

static RESHAPER: LazyLock<Mutex<(Option<Instant>, Option<Reshaper>)>> =
    LazyLock::new(Default::default);

/// The one found by [`find_reshaper`].
pub fn reshaper() -> Option<Reshaper> {
    RESHAPER.lock().unwrap().1.clone()
}

/// For tests of profile 5: as if the common FFmpeg could reshape.
#[cfg(any(test, feature = "testing"))]
pub fn assume_reshaper() {
    RESHAPER.lock().unwrap().1 = Some(Reshaper {
        program: "ffmpeg".into(),
        metal: false,
    });
}

/// Look for an FFmpeg that can reshape. `HEYA_DOVI_FFMPEG` names one, which
/// then is the only candidate. A search that finds nothing runs again after a
/// minute, so an added binary needs no restart.
pub async fn find_reshaper() {
    {
        let mut state = RESHAPER.lock().unwrap();
        let fresh = state
            .0
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60));
        if state.1.is_some() || fresh {
            return;
        }
        state.0 = Some(Instant::now());
    }
    let candidates = match std::env::var_os("HEYA_DOVI_FFMPEG").filter(|path| !path.is_empty()) {
        Some(path) => vec![PathBuf::from(path)],
        None => vec![
            "ffmpeg".into(),
            crate::storage::dir("tools").join("jellyfin-ffmpeg/ffmpeg"),
            "/usr/lib/jellyfin-ffmpeg/ffmpeg".into(),
        ],
    };
    for program in candidates {
        let Some(name) = program.to_str() else {
            continue;
        };
        let help = listing(name, &["-hide_banner", "-h", "filter=tonemapx"]).await;
        if !help.contains("apply_dovi") {
            continue;
        }
        let filters = listing(name, &["-hide_banner", "-filters"]).await;
        let has = |name| {
            filters
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(name))
        };
        let metal = cfg!(target_os = "macos") && has("tonemap_videotoolbox") && has("scale_vt");
        tracing::info!(target: "heya::accelerator", program = name, metal, "found Dolby Vision conversion");
        RESHAPER.lock().unwrap().1 = Some(Reshaper { program, metal });
        return;
    }
}

static DEVICES: tokio::sync::Mutex<Option<(Instant, Vec<Device>)>> =
    tokio::sync::Mutex::const_new(None);

pub async fn devices() -> Vec<Device> {
    let mut cached = DEVICES.lock().await;
    if let Some((until, devices)) = &*cached
        && *until > Instant::now()
    {
        return devices.clone();
    }
    let (enc, dec) = tokio::join!(
        listing("ffmpeg", &["-hide_banner", "-encoders"]),
        listing("ffmpeg", &["-hide_banner", "-hwaccels"]),
    );
    let incomplete = enc.is_empty() || dec.is_empty();
    let devices = discover(&enc, &dec).await;
    let ttl = if incomplete || devices.len() == 1 {
        30
    } else {
        300
    };
    if cached.as_ref().is_some_and(|(_, old)| {
        !old.iter()
            .map(|d| (&d.id, &d.name, d.decode, d.encode))
            .eq(devices.iter().map(|d| (&d.id, &d.name, d.decode, d.encode)))
    }) {
        STATE.lock().unwrap().samples.clear();
    }
    *cached = Some((Instant::now() + Duration::from_secs(ttl), devices.clone()));
    devices
}

async fn discover(enc: &str, dec: &str) -> Vec<Device> {
    let mut devices = vec![Device::cpu()];
    devices[0].encode = enc.split_whitespace().any(|name| name == "libx264");
    let mut add = |id: String, engine, index, name: String, decoder: &str, encoder: &str| {
        let decode = dec.lines().any(|l| l.trim() == decoder);
        let encode = enc.split_whitespace().any(|s| s == encoder);
        if decode || encode {
            devices.push(Device {
                id,
                engine,
                index,
                name,
                decode,
                encode,
                opencl: false,
            });
        }
    };
    use Engine::*;
    if cfg!(target_os = "macos") {
        add(
            "videotoolbox".into(),
            VideoToolbox,
            0,
            "Apple VideoToolbox".into(),
            "videotoolbox",
            "h264_videotoolbox",
        );
    }
    if enc.contains("h264_nvenc") || dec.contains("cuda") {
        let cards = listing(
            "nvidia-smi",
            &[
                "--query-gpu=index,name,uuid,pci.bus_id",
                "--format=csv,noheader,nounits",
            ],
        )
        .await;
        let mut names: Vec<_> = cards
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(',').map(str::trim);
                Some((
                    fields.next()?.to_owned(),
                    fields.next()?.to_owned(),
                    fields.next()?.to_owned(),
                    fields.next().unwrap_or_default().to_ascii_lowercase(),
                ))
            })
            .collect();
        // CUDA exposes logical ordinals after visibility filtering.
        if let Ok(visible) = std::env::var("CUDA_VISIBLE_DEVICES") {
            names = visible
                .split(',')
                .map(str::trim)
                .take_while(|v| {
                    v.parse::<u32>().is_ok() || v.starts_with("GPU-") || v.starts_with("MIG-")
                })
                .take(32)
                .map(|v| {
                    names
                        .iter()
                        .find(|(i, _, u, _)| i == v || u.starts_with(v))
                        .cloned()
                        .unwrap_or_else(|| {
                            (v.into(), "NVIDIA".into(), String::new(), String::new())
                        })
                })
                .collect();
        } else if names.is_empty() {
            let count = std::fs::read_dir("/dev")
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
                .count();
            names.resize(
                if cfg!(windows) || std::path::Path::new("/dev/dxg").exists() {
                    count.max(1)
                } else {
                    count
                },
                (String::new(), "NVIDIA".into(), String::new(), String::new()),
            );
        }
        let mut aliases = HashMap::new();
        for (i, (ordinal, name, _, bus)) in names.into_iter().enumerate() {
            let physical = render_node(&bus).unwrap_or_else(|| {
                let index = ordinal.parse::<usize>().unwrap_or(i);
                format!("cuda:{index}")
            });
            aliases.insert(format!("cuda:{i}"), physical);
            add(
                format!("cuda:{i}"),
                Nvidia,
                i as u32,
                name,
                "cuda",
                "h264_nvenc",
            );
        }
        *CUDA.lock().unwrap() = aliases;
    }
    if cfg!(target_os = "linux") {
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .strip_prefix("renderD")?
                    .parse::<u32>()
                    .ok()
            })
            .collect();
        nodes.sort_unstable();
        for n in nodes {
            let vendor =
                std::fs::read_to_string(format!("/sys/class/drm/renderD{n}/device/vendor"))
                    .unwrap_or_default();
            let name = match vendor.trim() {
                "0x8086" => "Intel",
                "0x1002" => "AMD",
                "0x10de" => "NVIDIA",
                _ => "DRM",
            };
            add(
                format!("vaapi:{n}"),
                Vaapi,
                n,
                format!("{name} renderD{n}"),
                "vaapi",
                "h264_vaapi",
            );
            if vendor.trim() == "0x8086" || vendor.is_empty() {
                add(
                    format!("qsv:{n}"),
                    QuickSync,
                    n,
                    format!("{name} renderD{n}"),
                    "vaapi",
                    "h264_qsv",
                );
            }
        }
    }
    if cfg!(windows) {
        let controllers = listing(
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-CimInstance Win32_VideoController).Name",
            ],
        )
        .await;
        for n in 0..controllers.lines().count().clamp(1, 32) as u32 {
            for (id, engine, encoder) in [("qsv", QuickSync, "h264_qsv"), ("amf", Amf, "h264_amf")]
            {
                add(
                    format!("{id}:{n}"),
                    engine,
                    n,
                    format!("Direct3D adapter {n}"),
                    "d3d11va",
                    encoder,
                );
            }
        }
    }
    for device in devices
        .iter_mut()
        .filter(|d| cfg!(target_os = "linux") && matches!(d.engine, Vaapi | QuickSync) && d.encode)
    {
        device.opencl = tone_maps_with_opencl(device.index).await;
    }
    devices
}

/// Why a path is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// Every step runs on the graphics card.
    OnCard,
    /// Of the paths that keep up, or of those about as fast when none does, it
    /// leaves the fewest steps to the processor.
    LeastProcessor,
    /// No path keeps up with room to spare, and this one is the fastest.
    Fastest,
    /// No graphics card can do the work, or the settings allow none.
    Processor,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Measurement {
    pub decoder: String,
    pub encoder: String,
    pub elapsed_ms: u64,
    /// The FFmpeg sample succeeded. Load and recent failures affect selection separately.
    pub usable: bool,
    /// How many of decoding, filters and encoding the processor does.
    pub processor_steps: u8,
    /// Why this path is used while the server is idle. Null when another one is.
    pub chosen: Option<Choice>,
    #[serde(skip)]
    #[schemars(skip)]
    route: Option<Route>,
}

#[derive(Default)]
struct State {
    samples: HashMap<String, (Instant, Vec<Measurement>, bool)>,
    loads: HashMap<String, u32>,
    failures: HashMap<(String, String, String), Instant>,
    /// When a path last ran out of time.
    late: HashMap<(String, String, String), Instant>,
}
static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
static CALIBRATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub const MAX_JOBS: usize = 16;
pub const DEFAULT_JOBS: usize = 6;
/// Choose among every engine: the path that keeps up and asks the least of the
/// processor.
pub const AUTO: &str = "auto";
/// Use the processor for decode and encode.
pub const SOFTWARE: &str = "software";

static LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_JOBS);
static PREFERENCE: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(AUTO.into()));
static ACTIVE: LazyLock<watch::Sender<usize>> = LazyLock::new(|| watch::Sender::new(0));

/// Change how many video jobs run at once and which engine they prefer.
/// Running jobs finish under the values they started with.
pub fn configure(jobs: usize, engine: &str) {
    let jobs = jobs.clamp(1, MAX_JOBS);
    if LIMIT.swap(jobs, Ordering::Relaxed) != jobs {
        // Wake waiting jobs so they see a higher limit.
        ACTIVE.send_modify(|_| {});
    }
    let mut preference = PREFERENCE.lock().unwrap();
    if *preference != engine {
        *preference = engine.into();
        // Measurements made under another preference lack some pipelines.
        STATE.lock().unwrap().samples.clear();
    }
}

fn preference() -> String {
    PREFERENCE.lock().unwrap().clone()
}

/// Whether a pipeline fits the preference. Software always does, so it remains
/// the fallback when the preferred engine fails.
fn allowed(preference: &str, decoder: &str, encoder: &str) -> bool {
    preference == AUTO
        || [decoder, encoder]
            .into_iter()
            .all(|id| matches!(id, "cpu" | "none") || id == preference)
}

/// The media time of a sample that is converted.
pub const SAMPLE_SECONDS: u64 = 2;
/// A path keeps up while its samples take at most this long, the work it shares
/// a device with counted in. That leaves a quarter to spare.
const KEEPS_UP_MS: u64 = SAMPLE_SECONDS * 1000 * 3 / 4;

/// Fewer steps on the processor come first, then the engines in this order,
/// then one card for the whole path.
fn effort(steps: u8, decoder: &str, encoder: &str) -> (u8, u8, bool) {
    let card = if matches!(encoder, "cpu" | "none") {
        decoder
    } else {
        encoder
    };
    let engine = match card.split(':').next() {
        Some("cuda") => 0,
        Some("qsv") => 1,
        Some("vaapi") => 2,
        Some("cpu") => 4,
        _ => 3,
    };
    let apart = decoder != encoder && !matches!(encoder, "cpu" | "none") && decoder != "cpu";
    (steps, engine, apart)
}

/// The steps that a command leaves to the processor. Only frames that never
/// come back to memory are filtered on the card.
fn processor_steps(route: &Route, encode: bool, command: &Command) -> u8 {
    let filtered = command
        .as_std()
        .get_args()
        .any(|arg| arg == "-hwaccel_output_format");
    u8::from(route.decode.is_none())
        + u8::from(!filtered)
        + u8::from(encode && route.encode.is_none())
}

fn keeps_up(sample: &Measurement) -> bool {
    sample.usable && sample.elapsed_ms <= KEEPS_UP_MS
}

fn hardware(sample: &Measurement) -> bool {
    sample.decoder != "cpu" || !matches!(sample.encoder.as_str(), "cpu" | "none")
}

/// Order a preferred engine ahead of software, whatever their speeds.
fn prefer(preference: &str, samples: &mut Vec<Measurement>) {
    samples.retain(|m| allowed(preference, &m.decoder, &m.encoder));
    if preference != AUTO && samples.iter().any(|m| m.usable && hardware(m)) {
        for sample in samples.iter_mut().filter(|m| !hardware(m)) {
            sample.elapsed_ms = u64::MAX;
        }
    }
}

pub fn active_jobs() -> i32 {
    *ACTIVE.borrow() as i32
}

struct Permit;
impl Permit {
    async fn acquire() -> Self {
        let mut changed = ACTIVE.subscribe();
        loop {
            let claimed = ACTIVE.send_if_modified(|active| {
                let free = *active < LIMIT.load(Ordering::Relaxed);
                *active += usize::from(free);
                free
            });
            if claimed {
                return Self;
            }
            // The sender is static, so the channel stays open.
            let _ = changed.changed().await;
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.send_modify(|active| *active -= 1);
    }
}

// A Linux adapter can appear through both CUDA and DRM. CUDA's logical
// ordinal also changes when processes have different visibility lists.
fn render_node(bus: &str) -> Option<String> {
    if !cfg!(target_os = "linux") || bus.is_empty() {
        return None;
    }
    let nodes = std::fs::read_dir("/sys/class/drm").ok()?;
    for node in nodes.flatten() {
        let name = node.file_name();
        let Some(index) = name
            .to_str()
            .and_then(|s| s.strip_prefix("renderD"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(device) = node.path().join("device").canonicalize() else {
            continue;
        };
        if device
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|pci| pci.trim_start_matches('0') == bus.trim_start_matches('0'))
        {
            return Some(format!("render:{index}"));
        }
    }
    None
}

static CUDA: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

fn physical(id: &str) -> String {
    match id.split_once(':') {
        Some(("cuda", _)) => CUDA
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.into()),
        Some(("qsv" | "vaapi" | "amf", i)) => format!("render:{i}"),
        _ => id.into(),
    }
}
fn resources(sample: &Measurement) -> Vec<String> {
    let mut v = vec![physical(&sample.decoder), physical(&sample.encoder)];
    v.retain(|d| d != "copy" && d != "none");
    v.dedup();
    v
}

fn workload_resources(key: &str, sample: &Measurement) -> Vec<String> {
    let mut keys = resources(sample);
    if key.contains("/cpu-filter/") && !keys.iter().any(|k| k == "cpu") {
        keys.push("cpu".into());
    }
    keys
}

// The gate serializes reading the slot table and claiming a slot. Separate
// per-slot locks live as long as FFmpeg does. The OS releases them on crash,
// so a stale record never counts as active work. No paths or tickets are stored.
mod host {
    use super::*;
    use std::{
        fs::{File, OpenOptions},
        hash::{DefaultHasher, Hash, Hasher},
        io::{self, Read, Seek, Write},
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[derive(serde::Deserialize, Serialize, Default)]
    struct Table {
        jobs: Vec<Vec<String>>,
        failed: Vec<(u64, u64)>,
    }

    pub struct Snapshot {
        gate: File,
        table: Table,
        free: Option<(usize, File)>,
        pub loads: HashMap<String, u32>,
    }

    fn directory() -> Option<PathBuf> {
        let path = crate::storage::dir("accelerator-v1");
        std::fs::create_dir_all(&path).ok()?;
        Some(path)
    }

    fn open(path: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn signature(key: &str, m: &Measurement) -> u64 {
        let mut h = DefaultHasher::new();
        let device = |id: &str| {
            if id.starts_with("cuda:") {
                physical(id)
            } else {
                id.to_owned()
            }
        };
        (key, device(&m.decoder), device(&m.encoder)).hash(&mut h);
        h.finish()
    }

    impl Snapshot {
        pub fn read() -> Option<Self> {
            let dir = directory()?;
            let mut gate = open(&dir.join("devices")).ok()?;
            gate.lock().ok()?;
            let mut bytes = vec![];
            (&mut gate).take(64 * 1024).read_to_end(&mut bytes).ok()?;
            let mut table: Table = serde_json::from_slice(&bytes).unwrap_or_default();
            let at = now();
            table
                .failed
                .retain(|&(_, until)| until > at && until <= at + 180);
            let mut free = None;
            let mut held = 0;
            let mut loads = HashMap::new();
            // Every process looks at all slots, so a lowered limit still
            // counts the jobs that hold higher ones.
            table.jobs.resize(MAX_JOBS, Vec::new());
            for (index, resources) in table.jobs.iter_mut().enumerate() {
                let slot = open(&dir.join(format!("slot-{index}"))).ok()?;
                match slot.try_lock() {
                    Ok(()) => {
                        resources.clear();
                        if free.is_none() {
                            free = Some((index, slot));
                        }
                    }
                    Err(std::fs::TryLockError::WouldBlock) => {
                        held += 1;
                        for resource in resources.iter().take(3) {
                            *loads.entry(resource.clone()).or_default() += 1;
                        }
                    }
                    Err(std::fs::TryLockError::Error(_)) => return None,
                }
            }
            if held >= LIMIT.load(Ordering::Relaxed) {
                free = None;
            }
            Some(Self {
                gate,
                table,
                free,
                loads,
            })
        }

        fn save(&mut self) -> io::Result<()> {
            let bytes = serde_json::to_vec(&self.table)?;
            self.gate.rewind()?;
            self.gate.write_all(&bytes)?;
            self.gate.set_len(bytes.len() as u64)
        }

        pub fn full(&self) -> bool {
            self.free.is_none()
        }

        pub fn claim(mut self, keys: &[String]) -> Option<File> {
            let (index, lock) = self.free.take()?;
            self.table.jobs[index] = keys.to_vec();
            let _ = self.save();
            Some(lock)
        }

        pub fn cooling(&self, key: &str, m: &Measurement) -> bool {
            let sig = signature(key, m);
            self.table.failed.iter().any(|&(id, _)| id == sig)
        }

        pub fn failures(&self) -> usize {
            self.table.failed.len()
        }

        pub fn failed(mut self, key: &str, m: &Measurement) {
            let sig = signature(key, m);
            self.table.failed.retain(|&(id, _)| id != sig);
            if self.table.failed.len() >= 256 {
                self.table.failed.remove(0);
            }
            self.table
                .failed
                .push((sig, now() + cooldown(&m.decoder, &m.encoder).as_secs()));
            let _ = self.save();
        }
    }

    pub fn calibrator() -> io::Result<Option<File>> {
        let Some(dir) = directory() else {
            return Ok(None);
        };
        let Ok(file) = open(&dir.join("calibrate")) else {
            return Ok(None);
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
            Err(std::fs::TryLockError::Error(_)) => Ok(None),
        }
    }
}

fn cooldown(decoder: &str, encoder: &str) -> Duration {
    Duration::from_secs(if decoder == "cpu" && matches!(encoder, "cpu" | "none") {
        15
    } else {
        180
    })
}

struct Reservation(Vec<String>, Option<std::fs::File>);
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut s = STATE.lock().unwrap();
        for key in &self.0 {
            if let Some(load) = s.loads.get_mut(key) {
                *load = load.saturating_sub(1);
            }
        }
    }
}

impl State {
    fn choose(&mut self, key: &str, samples: &[Measurement]) -> Option<(Measurement, Reservation)> {
        self.choose_loaded(key, samples, None)
    }

    fn choose_loaded(
        &mut self,
        key: &str,
        samples: &[Measurement],
        host: Option<&host::Snapshot>,
    ) -> Option<(Measurement, Reservation)> {
        self.failures
            .retain(|(_, d, e), when| when.elapsed() < cooldown(d, e));
        let best = self.best(key, samples, host, true)?.0.clone();
        let keys = workload_resources(key, &best);
        for id in &keys {
            *self.loads.entry(id.clone()).or_default() += 1;
        }
        Some((best, Reservation(keys, None)))
    }

    /// Whether this path failed within minutes, or two others of its card did.
    /// One card has up to three, and nobody should wait for the last one then.
    /// Only real failures count: a path that is left out is not marked, so the
    /// card gets its turn again however many segments are asked meanwhile.
    fn rests(&self, key: &str, m: &Measurement) -> bool {
        let failed: Vec<_> = self
            .failures
            .iter()
            .filter(|((workload, d, e), when)| workload == key && when.elapsed() < cooldown(d, e))
            .map(|((_, d, e), _)| (d, e))
            .collect();
        failed.contains(&(&m.decoder, &m.encoder))
            || cards(m).iter().any(|card| {
                let of_card = failed.iter().filter(|(d, e)| *d == card || *e == card);
                of_card.count() > 1
            })
    }

    /// The path to use, and whether it keeps up. Speed decides between equals.
    /// When nothing keeps up, the processor still gets the least work, but not
    /// from a path that takes more than twice as long as the fastest.
    fn best<'a>(
        &self,
        key: &str,
        samples: &'a [Measurement],
        host: Option<&host::Snapshot>,
        busy: bool,
    ) -> Option<(&'a Measurement, bool)> {
        let timed: Vec<_> = samples
            .iter()
            .filter(|m| m.usable && !host.is_some_and(|h| h.cooling(key, m)) && !self.rests(key, m))
            .map(|m| {
                let load = workload_resources(key, m)
                    .iter()
                    .map(|k| {
                        let local = self.loads.get(k).copied().unwrap_or_default();
                        local.max(
                            host.and_then(|h| h.loads.get(k))
                                .copied()
                                .unwrap_or_default(),
                        )
                    })
                    .max()
                    .filter(|_| busy)
                    .unwrap_or_default();
                let time = m.elapsed_ms.max(1).saturating_mul(1 + u64::from(load));
                (m, time)
            })
            .collect();
        let fastest = timed.iter().map(|(_, time)| *time).min()?;
        let limit = KEEPS_UP_MS.max(fastest.saturating_mul(2));
        timed
            .into_iter()
            .min_by_key(|&(m, time)| {
                let effort =
                    (time <= limit).then(|| effort(m.processor_steps, &m.decoder, &m.encoder));
                // A path that keeps up goes before every other one.
                (
                    time > KEEPS_UP_MS,
                    effort.is_none(),
                    effort,
                    time,
                    &m.decoder,
                    &m.encoder,
                )
            })
            .map(|(m, time)| (m, time <= KEEPS_UP_MS))
    }

    /// Mark the path that an idle server uses for this workload.
    fn mark(&self, key: &str, mut samples: Vec<Measurement>, preference: &str) -> Vec<Measurement> {
        let mut allowed = samples.clone();
        prefer(preference, &mut allowed);
        if let Some((best, keeps_up)) = self.best(key, &allowed, None, false) {
            let choice = match best.processor_steps {
                _ if !hardware(best) => Choice::Processor,
                _ if !keeps_up
                    && !allowed
                        .iter()
                        .any(|m| m.usable && m.elapsed_ms < best.elapsed_ms) =>
                {
                    Choice::Fastest
                }
                0 => Choice::OnCard,
                _ => Choice::LeastProcessor,
            };
            for sample in &mut samples {
                if sample.decoder == best.decoder && sample.encoder == best.encoder {
                    sample.chosen = Some(choice);
                }
            }
        }
        samples
    }
}

#[derive(Serialize, JsonSchema)]
pub struct Diagnostics {
    pub devices: Vec<Device>,
    /// Measured paths, the least work for the processor first. `chosen` marks the one in use.
    /// Those behind the first that keeps up are only measured when it fails or is busy.
    pub benchmarks: BTreeMap<String, Vec<Measurement>>,
    /// Active reservations by physical device. QSV, AMF and VAAPI share render:<index>.
    pub active: HashMap<String, u32>,
    pub cooling_down: usize,
}
use std::collections::BTreeMap;
pub async fn diagnostics() -> Diagnostics {
    let devices = devices().await;
    let shared = tokio::task::spawn_blocking(host::Snapshot::read)
        .await
        .ok()
        .flatten();
    let preference = preference();
    let state = STATE.lock().unwrap();
    Diagnostics {
        devices,
        benchmarks: state
            .samples
            .iter()
            .map(|(k, (_, v, _))| (k.clone(), state.mark(k, v.clone(), &preference)))
            .collect(),
        active: shared
            .as_ref()
            .map_or_else(|| state.loads.clone(), |h| h.loads.clone()),
        cooling_down: state
            .failures
            .iter()
            .filter(|((_, d, e), t)| t.elapsed() < cooldown(d, e))
            .count()
            .max(shared.as_ref().map_or(0, host::Snapshot::failures)),
    }
}

// Try native decode and encode together on each adapter before mixing
// hardware with software. Cross-adapter copies must earn their cost.
fn candidates(
    devices: &[Device],
    encode: bool,
    hardware_decode: bool,
) -> std::collections::VecDeque<Route> {
    let mut routes = std::collections::VecDeque::from([Route::cpu()]);
    let hardware = &devices[1..devices.len().min(33)];
    let decoders: Vec<_> = hardware
        .iter()
        .filter(|d| {
            hardware_decode
                && d.decode
                && (d.engine != Engine::QuickSync
                    || !hardware.iter().any(|other| {
                        other.engine != Engine::QuickSync
                            && other.decode
                            && physical(&other.id) == physical(&d.id)
                    }))
        })
        .collect();
    let encoders: Vec<_> = hardware.iter().filter(|d| encode && d.encode).collect();
    for &d in &encoders {
        if hardware_decode && d.decode {
            routes.push_back(Route {
                decode: Some(d.clone()),
                encode: Some(d.clone()),
            });
        }
    }
    for &d in &encoders {
        routes.push_back(Route {
            decode: None,
            encode: Some(d.clone()),
        });
    }
    for &d in &decoders {
        routes.push_back(Route {
            decode: Some(d.clone()),
            encode: None,
        });
    }
    for &src in &decoders {
        for &dst in &encoders {
            if physical(&src.id) != physical(&dst.id) {
                routes.push_back(Route {
                    decode: Some(src.clone()),
                    encode: Some(dst.clone()),
                });
            }
        }
    }
    routes
}

/// FFmpeg can advertise VideoToolbox even when the Mac lacks the source decoder.
/// Keep CPU decode with a hardware encoder eligible for the first segment.
#[cfg(target_os = "macos")]
fn videotoolbox_can_decode(key: &str) -> bool {
    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        fn VTIsHardwareDecodeSupported(codec: u32) -> u8;
    }
    let codec = match key.strip_prefix("video/").and_then(|s| s.split('/').next()) {
        Some("h264") => *b"avc1",
        Some("hevc") => *b"hvc1",
        Some("av1") => *b"av01",
        Some("vp9") => *b"vp09",
        _ => return true,
    };
    // SAFETY: these four constants are Core Media video codec types.
    unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(codec)) != 0 }
}

fn unmeasured_cpu(encode: bool) -> Measurement {
    Measurement {
        decoder: "cpu".into(),
        encoder: if encode { "cpu" } else { "none" }.into(),
        elapsed_ms: 0,
        usable: false,
        processor_steps: 2 + u8::from(encode),
        chosen: None,
        route: Some(Route::cpu()),
    }
}

/// Run one sample and time the conversion itself. FFmpeg's benchmark clock
/// starts once the inputs are open, so a source that is slow to open does not
/// hide which path converts faster. `None` when the sample failed.
async fn sample_time(mut command: Command) -> Option<u64> {
    let started = Instant::now();
    // Global options, so they may follow the output. The last `-v` applies.
    let mut child = command
        .args(["-benchmark", "-nostats", "-v", "info"])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stderr = child.stderr.take()?;
    // The log names the input, so it is parsed here and never passed on. The
    // timing is at its end.
    let mut log = Vec::new();
    let mut part = [0; 4096];
    loop {
        match stderr.read(&mut part).await.ok()? {
            0 => break,
            n => log.extend_from_slice(&part[..n]),
        }
        if log.len() > 64 << 10 {
            log.drain(..log.len() - (16 << 10));
        }
    }
    if !child.wait().await.ok()?.success() {
        return None;
    }
    let seconds = String::from_utf8_lossy(&log)
        .rsplit_once(" rtime=")
        .and_then(|(_, rest)| rest.split_once('s')?.0.parse::<f64>().ok());
    Some(seconds.map_or_else(
        || started.elapsed().as_millis() as u64,
        |seconds| (seconds * 1000.) as u64,
    ))
}

/// How long a path that keeps up is used without another sample. A new driver
/// comes with a restart, another card clears the samples, and a path that fails
/// rests by itself.
const HOLDS: u64 = 24 * 60 * 60;

type Path = (String, String);

fn path(m: &Measurement) -> Path {
    (m.decoder.clone(), m.encoder.clone())
}

/// Measure the paths, the least work for the processor first, until one keeps
/// up: the others could not win any more. The rest is measured when that one
/// fails, is in `tried`, or has too much to do.
async fn measure(
    key: &str,
    encode: bool,
    hardware_decode: bool,
    build: &impl Fn(&Route, bool) -> Command,
    tried: &[Path],
    devices: &[Device],
) -> Vec<Measurement> {
    let settled = |samples: &[Measurement]| {
        let left: Vec<_> = samples
            .iter()
            .filter(|m| !tried.contains(&path(m)))
            .cloned()
            .collect();
        STATE
            .lock()
            .unwrap()
            .best(key, &left, None, true)
            .is_some_and(|(_, keeps_up)| keeps_up)
    };
    let cached = || {
        STATE
            .lock()
            .unwrap()
            .samples
            .get(key)
            .filter(|(at, samples, done)| {
                let sound = samples.iter().all(|m| m.usable);
                let ttl = if samples.iter().any(keeps_up) {
                    if sound { HOLDS } else { 1800 }
                } else if *done && !samples.iter().any(|m| m.usable) {
                    30
                } else if !sound {
                    180
                } else {
                    1800
                };
                at.elapsed() < Duration::from_secs(ttl)
            })
            .cloned()
            .map(|(_, samples, done)| (samples, done))
    };
    let enough = || cached().filter(|(samples, done)| *done || settled(samples));
    if let Some((samples, _)) = enough() {
        return samples;
    }
    // Do not block a working stream behind further benchmarking.
    let guard = match CALIBRATE.try_lock() {
        Ok(g) => g,
        Err(_) => {
            if let Some((samples, _)) = cached() {
                return samples;
            }
            let Ok(guard) = tokio::time::timeout(Duration::from_secs(2), CALIBRATE.lock()).await
            else {
                return vec![unmeasured_cpu(encode)];
            };
            guard
        }
    };
    if let Some((samples, _)) = enough() {
        return samples;
    }
    let mut samples = cached().map_or_else(Vec::new, |(samples, _)| samples);
    let Ok(Ok(_process_guard)) = tokio::task::spawn_blocking(host::calibrator).await else {
        return if samples.is_empty() {
            vec![unmeasured_cpu(encode)]
        } else {
            samples
        };
    };
    let budget = Instant::now();
    let mut complete = true;
    let mut routes = candidates(devices, encode, hardware_decode);
    #[cfg(target_os = "macos")]
    if hardware_decode && !videotoolbox_can_decode(key) {
        routes.retain(|route| {
            !route
                .decode
                .as_ref()
                .is_some_and(|d| d.engine == Engine::VideoToolbox)
        });
    }
    let preference = preference();
    routes.retain(|route| allowed(&preference, route.decoder(), route.encoder()));
    // The likely choice first: a slow probe leaves the others for later.
    let steps = |route: &Route| processor_steps(route, encode, &build(route, true));
    routes
        .make_contiguous()
        .sort_by_cached_key(|route| effort(steps(route), route.decoder(), route.encoder()));
    let mut probes = 0;
    let known = samples.len();
    // A film that plays already waits for one more at most.
    let most = if samples.iter().any(|m| m.usable) {
        1
    } else {
        6
    };
    while let Some(route) = routes.pop_front() {
        if samples
            .iter()
            .any(|m| m.decoder == route.decoder() && (!encode || m.encoder == route.encoder()))
        {
            continue;
        }
        // Spread slow driver probes over later segments on multi-card hosts.
        let slow = budget.elapsed() >= Duration::from_secs(3);
        if probes >= most || slow && samples.iter().any(|m| m.usable) || settled(&samples) {
            complete = false;
            break;
        }
        let mut sample = Measurement {
            decoder: route.decoder().into(),
            encoder: if encode {
                route.encoder().into()
            } else {
                "none".into()
            },
            elapsed_ms: 0,
            usable: false,
            processor_steps: steps(&route),
            chosen: None,
            route: Some(route.clone()),
        };
        let probe = sample.clone();
        let workload = key.to_owned();
        let Ok(Some((cooling, _slot))) = tokio::task::spawn_blocking(move || {
            let Some(host) = host::Snapshot::read() else {
                return Some((false, None));
            };
            if host.cooling(&workload, &probe) {
                return Some((true, None));
            }
            if host.full() {
                return None;
            }
            Some((false, host.claim(&workload_resources(&workload, &probe))))
        })
        .await
        else {
            complete = false;
            break;
        };
        if cooling || rests(key, &sample) {
            // Revisit a skipped path after expiry without recording a fake
            // failed probe or invalidating successful samples.
            complete = false;
            continue;
        }
        probes += 1;
        let start = Instant::now();
        // The limit includes opening the source, unlike the measured time.
        let result = tokio::time::timeout(
            Duration::from_secs(6)
                .saturating_sub(budget.elapsed())
                .max(Duration::from_secs(3)),
            sample_time(build(&route, true)),
        )
        .await;
        let card = hardware(&sample);
        if result.is_err() && card && !too_late(key, &sample).await {
            // Measure it again with a later segment.
            complete = false;
            continue;
        }
        let failure = matches!(result, Ok(None));
        let result = result.ok().flatten();
        sample.usable = result.is_some();
        sample.elapsed_ms = result.unwrap_or_else(|| start.elapsed().as_millis() as u64);
        if failure && card {
            failed(key.to_owned(), sample.clone()).await;
        }
        samples.push(sample);
    }
    if !samples.is_empty() {
        let mut state = STATE.lock().unwrap();
        if probes > 0 {
            // The workload names formats and sizes, never the file.
            let marked = state.mark(key, samples.clone(), &preference);
            for m in marked.into_iter().skip(known) {
                tracing::info!(target: "heya::accelerator", workload = key, decoder = m.decoder, encoder = m.encoder,
                    ms = m.elapsed_ms, usable = m.usable, processor_steps = m.processor_steps,
                    chosen = ?m.chosen, "measured a video path");
            }
        }
        if state.samples.len() >= 64
            && let Some(oldest) = state
                .samples
                .iter()
                .min_by_key(|(_, v)| v.0)
                .map(|(k, _)| k.clone())
        {
            state.samples.remove(&oldest);
        }
        state
            .samples
            .insert(key.into(), (Instant::now(), samples.clone(), complete));
    }
    drop(guard);
    samples
}

pub async fn run(
    key: &str,
    encode: bool,
    hardware_decode: bool,
    limit: u64,
    build: impl Fn(&Route, bool) -> Command,
    valid: impl Fn(&[u8]) -> bool,
) -> Result<(Vec<u8>, Measurement)> {
    let (bytes, selected, _) =
        run_report(key, encode, hardware_decode, limit, PATIENCE, build, valid).await?;
    Ok((bytes, selected))
}

pub async fn run_report(
    key: &str,
    encode: bool,
    hardware_decode: bool,
    limit: u64,
    patience: Duration,
    build: impl Fn(&Route, bool) -> Command,
    valid: impl Fn(&[u8]) -> bool,
) -> Result<(Vec<u8>, Measurement, usize)> {
    let (bytes, selected, lease) = launch(key, encode, hardware_decode, patience, build, |cmd| {
        let valid = &valid;
        async move {
            let bytes = crate::library::probe::output(cmd, limit).await.ok()??;
            valid(&bytes).then_some(bytes)
        }
    })
    .await?;
    Ok((bytes, selected, lease.retries))
}

/// Keep both global capacity and the selected devices reserved while a
/// long-running FFmpeg process is streaming to a client.
pub struct Lease {
    _permit: Permit,
    _hold: Reservation,
    workload: String,
    selected: Measurement,
    pub retries: usize,
}

impl Lease {
    pub async fn failed(&self) {
        failed(self.workload.clone(), self.selected.clone()).await;
    }
}

/// A path ran out of time. That can be the load of the moment, so only the
/// second time within a few minutes counts as a failure. Says whether it did.
async fn too_late(key: &str, m: &Measurement) -> bool {
    let path = (key.to_owned(), m.decoder.clone(), m.encoder.clone());
    let again = {
        let mut state = STATE.lock().unwrap();
        state
            .late
            .retain(|(_, d, e), when| when.elapsed() < cooldown(d, e));
        let again = state.late.remove(&path).is_some();
        if !again {
            state.late.insert(path, Instant::now());
        }
        again
    };
    if again {
        failed(key.to_owned(), m.clone()).await;
    }
    again
}

async fn failed(key: String, selected: Measurement) {
    {
        let mut state = STATE.lock().unwrap();
        if state.failures.len() >= 256
            && let Some(oldest) = state
                .failures
                .iter()
                .min_by_key(|(_, when)| *when)
                .map(|(key, _)| key.clone())
        {
            state.failures.remove(&oldest);
        }
        state.failures.insert(
            (
                key.clone(),
                selected.decoder.clone(),
                selected.encoder.clone(),
            ),
            Instant::now(),
        );
    }
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(host) = host::Snapshot::read() {
            host.failed(&key, &selected);
        }
    })
    .await;
}

fn reserve(key: &str, samples: &[Measurement]) -> Result<(Measurement, Reservation)> {
    let host = host::Snapshot::read();
    if host.as_ref().is_some_and(host::Snapshot::full) {
        bail!("media conversion capacity exhausted");
    }
    let choice = {
        let mut state = STATE.lock().unwrap();
        if let Some(shared) = &host {
            state.choose_loaded(key, samples, Some(shared))
        } else {
            state.choose(key, samples)
        }
    };
    let Some((selected, mut reservation)) = choice else {
        bail!("no working media pipeline");
    };
    reservation.1 = host.and_then(|h| h.claim(&reservation.0));
    Ok((selected, reservation))
}

/// Whether a pipeline for this workload has been measured and works.
pub fn calibrated(key: &str) -> bool {
    let state = STATE.lock().unwrap();
    state
        .samples
        .get(key)
        .is_some_and(|(_, samples, _)| samples.iter().any(|m| m.usable))
}

/// FFmpeg ran on every pipeline and gave nothing. Other errors of [`launch`]
/// say that the server could not try.
pub const NO_PIPELINE_LEFT: &str = "media pipeline retry limit reached";

/// What a path on a graphics card gets at least before another one is tried.
const PATIENCE: Duration = Duration::from_secs(8);

/// The cards that a path uses, each once. Quick Sync and VA-API of one card
/// count apart: the driver of one can fail while the other works.
fn cards(m: &Measurement) -> Vec<String> {
    let mut cards: Vec<_> = [&m.decoder, &m.encoder]
        .into_iter()
        .filter(|id| !matches!(id.as_str(), "cpu" | "none" | "copy"))
        .cloned()
        .collect();
    cards.dedup();
    cards
}

fn rests(key: &str, m: &Measurement) -> bool {
    STATE.lock().unwrap().rests(key, m)
}

/// `patience` is how long a graphics card may take for this work. It gets
/// [`PATIENCE`] in any case.
pub async fn launch<T, F: Future<Output = Option<T>>>(
    key: &str,
    encode: bool,
    hardware_decode: bool,
    patience: Duration,
    build: impl Fn(&Route, bool) -> Command,
    start: impl Fn(Command) -> F,
) -> Result<(T, Measurement, Lease)> {
    let permit = tokio::time::timeout(Duration::from_secs(3), Permit::acquire()).await?;
    let devices = devices().await;
    let mut tried = Vec::new();
    let mut samples = measure(key, encode, hardware_decode, &build, &tried, &devices).await;
    let preference = preference();
    samples.retain(|m| allowed(&preference, &m.decoder, &m.encoder));
    // A real short segment can succeed even when a longer CPU benchmark
    // times out. Retain the CPU as a last resort in that case.
    let cpu = |m: &Measurement| !hardware(m);
    // It is measured last, so it can be missing here.
    if !samples.iter().any(cpu) {
        samples.push(unmeasured_cpu(encode));
    }
    if let Some(fallback) = samples.iter_mut().find(|m| cpu(m) && !m.usable) {
        fallback.usable = true;
        fallback.elapsed_ms = u64::MAX;
    }
    prefer(&preference, &mut samples);
    // Reserve the last attempt for software on multi-adapter systems.
    for retries in 0..3 {
        if retries == 2 {
            for m in &mut samples {
                m.elapsed_ms = if cpu(m) { 1 } else { u64::MAX };
            }
        }
        let available = samples.clone();
        let workload = key.to_owned();
        let (selected, hold) =
            tokio::task::spawn_blocking(move || reserve(&workload, &available)).await??;
        let route = selected.route.as_ref().expect("measured route");
        let attempt = start(build(route, false));
        let mut late = false;
        let output = if !cpu(&selected) && samples.len() > 1 {
            let output = tokio::time::timeout(patience.max(PATIENCE), attempt).await;
            late = output.is_err();
            output.ok().flatten()
        } else {
            attempt.await
        };
        if let Some(output) = output {
            return Ok((
                output,
                selected.clone(),
                Lease {
                    _permit: permit,
                    _hold: hold,
                    workload: key.to_owned(),
                    selected,
                    retries,
                },
            ));
        }
        samples.retain(|m| m.decoder != selected.decoder || m.encoder != selected.encoder);
        tried.push(path(&selected));
        if late {
            too_late(key, &selected).await;
        } else {
            failed(key.to_owned(), selected.clone()).await;
        }
        // The others can be unmeasured, because this one was enough.
        let left = |m: &Measurement| m.usable && hardware(m) && !rests(key, m);
        if retries == 0 && !samples.iter().any(left) {
            let more = measure(key, encode, hardware_decode, &build, &tried, &devices).await;
            samples.extend(more.into_iter().filter(|m| {
                hardware(m)
                    && allowed(&preference, &m.decoder, &m.encoder)
                    && !tried.contains(&path(m))
            }));
        }
    }
    bail!(NO_PIPELINE_LEFT)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The limit of jobs and the busy cards belong to the whole process.
    static WHOLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn candidate(id: &str, ms: u64) -> Measurement {
        Measurement {
            decoder: id.into(),
            encoder: id.into(),
            elapsed_ms: ms,
            usable: true,
            processor_steps: if id == "cpu" { 3 } else { 0 },
            chosen: None,
            route: None,
        }
    }
    #[test]
    fn a_preferred_engine_keeps_software_as_the_fallback() {
        let samples = || {
            vec![
                candidate("cpu", 10),
                candidate("cuda:0", 40),
                candidate("vaapi:128", 20),
            ]
        };
        let choose = |preference: &str, samples: &mut Vec<Measurement>| {
            prefer(preference, samples);
            State::default().choose("hevc", samples).unwrap().0.encoder
        };
        assert_eq!(choose(AUTO, &mut samples()), "cuda:0");
        assert_eq!(choose(SOFTWARE, &mut samples()), "cpu");
        let mut preferred = samples();
        assert_eq!(choose("cuda:0", &mut preferred), "cuda:0");
        assert_eq!(preferred.len(), 2);
        preferred.retain(|m| m.decoder != "cuda:0");
        assert_eq!(choose("cuda:0", &mut preferred), "cpu");
        assert_eq!(choose("amf:0", &mut samples()), "cpu");
    }

    #[tokio::test]
    async fn the_job_limit_applies_to_waiting_jobs() {
        let _whole = WHOLE.lock().await;
        configure(1, AUTO);
        let first = Permit::acquire().await;
        let second = tokio::time::timeout(Duration::from_millis(20), Permit::acquire());
        assert!(second.await.is_err());
        let waiting = tokio::spawn(Permit::acquire());
        configure(2, AUTO);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        drop(first);
        configure(DEFAULT_JOBS, AUTO);
    }

    #[test]
    fn three_cards_share_the_work_while_they_keep_up() {
        let mut state = State::default();
        let routes = [
            candidate("cuda:1", 600),
            candidate("vaapi:129", 400),
            candidate("cuda:0", 1_100),
            candidate("cpu", 300),
        ];
        let (first, _busy) = state.choose("hevc", &routes).unwrap();
        assert_eq!(first.encoder, "cuda:1");
        let (second, _busy) = state.choose("hevc", &routes).unwrap();
        assert_eq!(second.encoder, "cuda:0");
        let (third, _busy) = state.choose("hevc", &routes).unwrap();
        assert_eq!(third.encoder, "cuda:1");
        // One more would leave no room on either of them.
        let (fourth, _busy) = state.choose("hevc", &routes).unwrap();
        assert_eq!(fourth.encoder, "vaapi:129");
        state.failures.insert(
            ("hevc".into(), "vaapi:129".into(), "vaapi:129".into()),
            Instant::now(),
        );
        assert_eq!(state.choose("hevc", &routes).unwrap().0.encoder, "cpu");
    }

    #[test]
    fn the_least_work_for_the_processor_wins_over_speed() {
        let path = |decoder: &str, encoder: &str, steps: u8, ms: u64| Measurement {
            decoder: decoder.into(),
            encoder: encoder.into(),
            processor_steps: steps,
            ..candidate("", ms)
        };
        let choice = |paths: &[Measurement]| {
            let marked = State::default().mark("hevc", paths.to_vec(), AUTO);
            let mut used = marked.into_iter().filter(|m| m.chosen.is_some());
            let first = used.next().unwrap();
            assert!(used.next().is_none());
            (first.decoder, first.encoder, first.chosen.unwrap())
        };
        let is = |decoder: &str, encoder: &str, why| (decoder.to_owned(), encoder.to_owned(), why);
        let cpu = path("cpu", "cpu", 3, 100);
        let vaapi = path("vaapi:128", "vaapi:128", 0, 400);
        // The engines take turns only when they leave the same work.
        let qsv = |steps| path("qsv:128", "qsv:128", steps, 500);
        assert_eq!(
            choice(&[cpu.clone(), vaapi.clone(), qsv(0)]),
            is("qsv:128", "qsv:128", Choice::OnCard)
        );
        assert_eq!(
            choice(&[cpu.clone(), qsv(1), vaapi.clone()]),
            is("vaapi:128", "vaapi:128", Choice::OnCard)
        );
        let mixed = path("cpu", "vaapi:128", 2, 300);
        let better = path("cuda:0", "vaapi:128", 1, 700);
        assert_eq!(
            choice(&[cpu.clone(), mixed.clone(), better]),
            is("cuda:0", "vaapi:128", Choice::LeastProcessor)
        );
        // Too slow for playback: the next one that keeps up, or the fastest.
        let slow = path("vaapi:128", "vaapi:128", 0, 1_900);
        assert_eq!(
            choice(&[slow.clone(), cpu, mixed]),
            is("cpu", "vaapi:128", Choice::LeastProcessor)
        );
        assert_eq!(
            choice(&[slow.clone(), path("cpu", "cpu", 3, 9_000)]),
            is("vaapi:128", "vaapi:128", Choice::Fastest)
        );
        // Nothing keeps up: the card stays unless it takes twice as long.
        assert_eq!(
            choice(&[slow.clone(), path("cpu", "cpu", 3, 1_600)]),
            is("vaapi:128", "vaapi:128", Choice::OnCard)
        );
        let slower = path("vaapi:128", "vaapi:128", 0, 3_300);
        assert_eq!(
            choice(&[slower, path("cpu", "vaapi:128", 2, 1_600)]),
            is("cpu", "vaapi:128", Choice::Fastest)
        );
        assert_eq!(
            choice(&[path("cpu", "cpu", 3, 9_000)]),
            is("cpu", "cpu", Choice::Processor)
        );
    }

    fn device(id: &str, engine: Engine, index: u32) -> Device {
        Device {
            id: id.into(),
            engine,
            index,
            name: id.into(),
            decode: true,
            encode: true,
            opencl: false,
        }
    }

    #[test]
    fn mixed_cards_select_both_adapters_explicitly() {
        let devices = [
            Device::cpu(),
            device("cuda:0", Engine::Nvidia, 0),
            device("cuda:1", Engine::Nvidia, 1),
            device("vaapi:128", Engine::Vaapi, 128),
        ];
        let routes = candidates(&devices, true, true);
        assert_eq!(routes.len(), 16);
        let route = routes
            .iter()
            .find(|r| r.decoder() == "cuda:0" && r.encoder() == "cuda:1")
            .unwrap();
        assert_eq!(route.native_scale(), None);
        let mut cmd = Command::new("ffmpeg");
        route.input(&mut cmd, false);
        route.video(&mut cmd, &mut Vec::new(), false);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy())
            .collect();
        assert!(args.windows(2).any(|p| p == ["-hwaccel_device", "0"]));
        assert!(args.windows(2).any(|p| p == ["-gpu", "1"]));
        let previews = candidates(&devices, false, true);
        assert_eq!(previews.len(), 4);
        assert!(previews.iter().all(|r| r.encode.is_none()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failing_device_retries_and_cools_down() {
        let _whole = WHOLE.lock().await;
        // The cache of the user remembers failures for minutes, also after a test.
        let key = &format!("synthetic-failure/{}", uuid::Uuid::now_v7());
        let routes = [
            Some(device("mock:0", Engine::Nvidia, 0)),
            Some(device("mock:1", Engine::Nvidia, 1)),
            None,
        ];
        let samples = routes
            .into_iter()
            .enumerate()
            .map(|(i, card)| {
                let route = Route {
                    decode: card.clone(),
                    encode: card,
                };
                Measurement {
                    decoder: route.decoder().into(),
                    encoder: route.encoder().into(),
                    elapsed_ms: i as u64 + 1,
                    usable: true,
                    processor_steps: if i == 2 { 3 } else { 0 },
                    chosen: None,
                    route: Some(route),
                }
            })
            .collect();
        STATE
            .lock()
            .unwrap()
            .samples
            .insert(key.clone(), (Instant::now(), samples, true));
        let calls = std::sync::Mutex::new(Vec::new());
        for _ in 0..2 {
            let (body, selected) = run(
                key,
                true,
                true,
                32,
                |route, sample| {
                    assert!(!sample);
                    calls.lock().unwrap().push(route.encoder().to_owned());
                    if route.encoder() == "mock:1" {
                        Command::new("false")
                    } else {
                        let mut cmd = Command::new("printf");
                        cmd.arg(if route.encoder() == "cpu" {
                            "success"
                        } else {
                            "invalid output"
                        });
                        cmd
                    }
                },
                |bytes| bytes == b"success",
            )
            .await
            .unwrap();
            assert_eq!(body, b"success");
            assert_eq!(selected.encoder, "cpu");
        }
        assert_eq!(*calls.lock().unwrap(), ["mock:0", "mock:1", "cpu", "cpu"]);
        assert!(STATE.lock().unwrap().loads.values().all(|n| *n == 0));
    }

    /// Which paths FFmpeg ran for, with samples that end in no time or fail.
    async fn measured(key: &str, cards: u32, broken: &[&str], tried: &[Path]) -> Vec<String> {
        let mut devices = vec![Device::cpu()];
        devices[0].encode = true;
        devices.extend((0..cards).map(|n| device(&format!("mock:{}", n + 10), Engine::Nvidia, n)));
        let build = |route: &Route, _: bool| {
            let path = format!("{}>{}", route.decoder(), route.encoder());
            let mut command = Command::new("sh");
            let program = if broken.contains(&path.as_str()) {
                "false"
            } else {
                "true"
            };
            command.args(["-c", program]);
            command
        };
        let samples = measure(key, true, true, &build, tried, &devices).await;
        samples
            .iter()
            .map(|m| format!("{}>{}", m.decoder, m.encoder))
            .collect()
    }

    /// Other tests can hold the one place for measuring. A film then goes on with
    /// what is known and its next piece measures, so ask again for a while.
    #[cfg(unix)]
    async fn measures(key: &str, cards: u32, broken: &[&str], tried: &[Path], want: &[&str]) {
        let mut found = Vec::new();
        for _ in 0..200 {
            found = measured(key, cards, broken, tried).await;
            if found == want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(found, want);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn measuring_ends_with_the_first_path_that_keeps_up() {
        let _whole = WHOLE.lock().await;
        let key = |name: &str| format!("synthetic-{name}/{}", uuid::Uuid::now_v7());
        let first = "mock:10>mock:10";

        let good = &key("first");
        measures(good, 2, &[], &[], &[first]).await;
        // Held for the next film, and not measured again.
        measures(good, 2, &[], &[], &[first]).await;
        // A path that just failed a real segment leads to the next one.
        let tried = [("mock:10".to_owned(), "mock:10".to_owned())];
        measures(good, 2, &[], &tried, &[first, "mock:11>mock:11"]).await;

        // A path that cannot do it is no reason to stop.
        let bad = &key("broken");
        measures(bad, 2, &[first], &[], &[first, "mock:11>mock:11"]).await;

        // After two failed paths the card is at fault, and its third is not
        // asked. The next film does not ask it either.
        let dead = &key("dead");
        let two = [first, "cpu>mock:10"];
        let left = [first, "cpu>mock:10", "cpu>cpu"];
        measures(dead, 1, &two, &[], &left).await;
        measures(dead, 1, &two, &[], &left).await;

        // Asking again does not make the rest longer, and after it the card has
        // its turn, also with the path that was never asked.
        let paths = |ago: u64| {
            let mut state = STATE.lock().unwrap();
            let then = Instant::now() - Duration::from_secs(ago);
            let own = state.failures.iter_mut().filter(|((w, ..), _)| w == dead);
            own.map(|(_, when)| *when = then).count()
        };
        let third = candidate("mock:10", 1);
        let third = Measurement {
            encoder: "cpu".into(),
            ..third
        };
        assert_eq!(paths(100), 2);
        let before = STATE.lock().unwrap().failures.clone();
        let (samples, processor) = (vec![third.clone(), candidate("cpu", 900)], "cpu");
        for _ in 0..3 {
            let chosen = STATE.lock().unwrap().choose(dead, &samples).unwrap();
            assert_eq!(chosen.0.decoder, processor);
            measures(dead, 1, &two, &[], &left).await;
        }
        let after = STATE.lock().unwrap().failures.clone();
        for (path, when) in before.iter().filter(|((w, ..), _)| w == dead) {
            assert_eq!(after.get(path), Some(when), "{path:?}");
        }
        assert_eq!(after.keys().filter(|(w, ..)| w == dead).count(), 2);
        assert_eq!(paths(181), 2);
        let chosen = STATE.lock().unwrap().choose(dead, &samples).unwrap();
        assert_eq!(chosen.0.decoder, "mock:10");
        drop(chosen);

        // Too much to do on the first card: the second one is measured then.
        let busy = &key("busy");
        measures(busy, 2, &[], &[], &[first]).await;
        let load = workload_resources(busy, &candidate("mock:10", 1));
        for id in &load {
            STATE.lock().unwrap().loads.insert(id.clone(), 1_000_000);
        }
        let both = [first, "mock:11>mock:11"];
        measures(busy, 2, &[], &[], &both).await;
        for id in &load {
            STATE.lock().unwrap().loads.remove(id);
        }
    }

    #[tokio::test]
    async fn a_card_that_ran_out_of_time_once_does_not_rest() {
        let _whole = WHOLE.lock().await;
        let key = &format!("synthetic-late/{}", uuid::Uuid::now_v7());
        let slow = Measurement {
            decoder: "mock:3".into(),
            encoder: "mock:3".into(),
            ..candidate("", 100)
        };
        let resting = || {
            let state = STATE.lock().unwrap();
            let path = (key.clone(), slow.decoder.clone(), slow.encoder.clone());
            state.failures.contains_key(&path)
        };
        assert!(!too_late(key, &slow).await);
        assert!(!resting());
        assert!(too_late(key, &slow).await);
        assert!(resting());
    }

    #[tokio::test]
    async fn a_card_rests_after_two_of_its_paths_failed() {
        let _whole = WHOLE.lock().await;
        let key = &format!("synthetic-card/{}", uuid::Uuid::now_v7());
        let card = || Some(device("mock:2", Engine::Nvidia, 0));
        let samples = [
            (card(), card()),
            (None, card()),
            (card(), None),
            (None, None),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (decode, encode))| {
            let route = Route { decode, encode };
            Measurement {
                decoder: route.decoder().into(),
                encoder: route.encoder().into(),
                elapsed_ms: 100,
                usable: true,
                processor_steps: i as u8,
                chosen: None,
                route: Some(route),
            }
        })
        .collect();
        STATE
            .lock()
            .unwrap()
            .samples
            .insert(key.clone(), (Instant::now(), samples, true));
        let calls = std::sync::Mutex::new(Vec::new());
        for _ in 0..2 {
            let build = |route: &Route, _: bool| {
                let path = format!("{}>{}", route.decoder(), route.encoder());
                let program = if path == "cpu>cpu" { "true" } else { "false" };
                calls.lock().unwrap().push(path);
                Command::new(program)
            };
            let (_, selected) = run(key, true, true, 32, build, <[u8]>::is_empty)
                .await
                .unwrap();
            assert_eq!(selected.encoder, "cpu");
        }
        // The second segment goes straight to the processor.
        assert_eq!(
            *calls.lock().unwrap(),
            ["mock:2>mock:2", "cpu>mock:2", "cpu>cpu", "cpu>cpu"]
        );
        assert_eq!(
            STATE
                .lock()
                .unwrap()
                .loads
                .get("mock:2")
                .copied()
                .unwrap_or(0),
            0
        );
    }
}
