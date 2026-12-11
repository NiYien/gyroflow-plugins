pub mod sampling_policy;
pub use sampling_policy::FragmentSamplingPolicy;

pub mod i18n;
pub mod update_notice;
mod loaded_manager;
pub use loaded_manager::{LoadedContext, LoadedManager, ManagerCache};

use lru::LruCache;
use parking_lot::{ Mutex, RwLock };
use std::sync::{ Arc, atomic::AtomicBool };

pub use gyroflow_core::{ StabilizationManager, keyframes::*, stabilization::*, filesystem, gpu::* };
pub use gyroflow_core;

// re-exports
pub use rfd;
pub use parking_lot;
pub use lru;
pub use serde_json;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub type PluginResult<T> = Result<T, Box<dyn std::error::Error>>;

pub fn has_active_video_motion(stab: &StabilizationManager) -> bool {
    let gyro = stab.gyro.read();
    gyro.optical_correction_applied
        && !gyro.has_motion()
        && !gyro.quaternions.is_empty()
        && gyro.optical_correction.as_ref().is_some_and(|correction| !correction.video_base.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GyroflowLaunchCommand {
    program: String,
    args: Vec<String>,
    hide_window: bool,
}

impl GyroflowLaunchCommand {
    fn spawn(self) -> std::io::Result<std::process::Child> {
        let mut cmd = std::process::Command::new(&self.program);
        #[cfg(target_os = "windows")]
        {
            if self.hide_window {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
            }
        }
        cmd.args(&self.args).spawn()
    }
}

// Snapshot of `StabilizationManager` fields that feed
// `gyroflow_core::stabilization::compute_params::ComputeParams::from_manager`.
// Captured pre- and post-mutation inside `stab_manager()` so the post-import
// recompute can be skipped when no relevant input changed and otherwise select
// smoothing or zoom invalidation from the effective camera-FOV change. Field list derived from a direct
// code audit of `from_manager` (see gyroflow/src/core/stabilization/compute_params.rs).
//
// Raw stretch mirror fields (`input_horizontal_stretch_raw`,
// `input_vertical_stretch_raw`) are included even though they are not directly
// read by `from_manager`. The motivation comes from §10: `apply_anamorphic_decay`
// reads them, and any later change in the raw mirror semantically affects the
// compute output. Both raw and mutating fields are tracked to detect any state
// change. Raw-only stretch changes remain zoom-only. Static lens state records
// the exact scalar FOV bit pattern calculated by gyroflow-core; timestamp-selected
// lens state is classified dynamic and conservatively routes related mutations
// through smoothing.
#[derive(Clone, Debug, PartialEq)]
struct ComputeInputsSnapshot {
    size: (usize, usize),
    output_size: (usize, usize),
    video_rotation: f64,
    adaptive_zoom_window: f64,
    adaptive_zoom_method: i32,
    input_horizontal_stretch: f64,
    input_vertical_stretch: f64,
    input_horizontal_stretch_raw: Option<f64>,
    input_vertical_stretch_raw: Option<f64>,
    lens_params_len: usize,
    lens_positions_len: usize,
    smoothing_camera_fov: SmoothingCameraFovSignature,
    integration_method: usize,
    keyframes_hash: u64,
    smoothing_hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SmoothingCameraFovSignature {
    Static(u64),
    Dynamic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostMutationInvalidation {
    Smoothing,
    Zoom,
}

impl PostMutationInvalidation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Smoothing => "smoothing",
            Self::Zoom => "zoom",
        }
    }
}

fn hash_str(s: &str) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(s.as_bytes());
    h.finish()
}

// Lock-ordering contract: acquires read guards on `params`, `lens`, `gyro`,
// `keyframes`, and `smoothing` in that exact order. Callers MUST NOT hold a
// write guard on any of those locks when invoking, otherwise parking_lot's
// non-reentrant RwLock will deadlock. Callers SHOULD NOT hold any other read
// guard on the same stab manager either (read-read against parking_lot is
// safe today but a concurrent writer between calls can cause writer-starvation
// fairness issues). Current call sites in `stab_manager` satisfy this — the
// pre/post snapshots run in the cache-miss construction block where the
// manager is exclusively owned. Future call sites in render / async paths
// MUST re-audit before adding.
fn snapshot_compute_inputs(stab: &StabilizationManager) -> ComputeInputsSnapshot {
    let (lens_params_len, lens_positions_len) = {
        let gyro = stab.gyro.read();
        let metadata = gyro.file_metadata.read();
        (metadata.lens_params.len(), metadata.lens_positions.len())
    };
    let smoothing_camera_fov = if lens_params_len > 1 || lens_positions_len > 0 {
        SmoothingCameraFovSignature::Dynamic
    } else {
        let mut compute = gyroflow_core::stabilization::ComputeParams::from_manager(stab);
        compute.calculate_camera_fovs();
        SmoothingCameraFovSignature::Static(
            compute.camera_diagonal_fovs.first().copied().unwrap_or_default().to_bits(),
        )
    };
    let p = stab.params.read();
    let lens = stab.lens.read();
    let gyro = stab.gyro.read();
    let kf = stab.keyframes.read();
    let smoothing = stab.smoothing.read();

    let keyframes_hash = serde_json::to_string(&*kf)
        .map(|s| hash_str(&s))
        .unwrap_or(0);
    let smoothing_hash = hash_str(&smoothing.current().get_parameters_json().to_string());

    ComputeInputsSnapshot {
        size: p.size,
        output_size: p.output_size,
        video_rotation: p.video_rotation,
        adaptive_zoom_window: p.adaptive_zoom_window,
        adaptive_zoom_method: p.adaptive_zoom_method,
        input_horizontal_stretch: lens.horizontal_stretch_normalized(),
        input_vertical_stretch: lens.vertical_stretch_normalized(),
        input_horizontal_stretch_raw: lens.input_horizontal_stretch_raw(),
        input_vertical_stretch_raw: lens.input_vertical_stretch_raw(),
        lens_params_len,
        lens_positions_len,
        smoothing_camera_fov,
        integration_method: gyro.integration_method,
        keyframes_hash,
        smoothing_hash,
    }
}

// §11.7: throttle the retry storm seen in gyroflow-openfx.log (~70 attempts in
// 11 s on a wrong path). Resolve calls stab_manager() many times during a
// missing-file state; caching the NotFound result short-circuits the kernel
// open(2) and the surrounding log noise. Cache TTL is 5 s so a user fixing a
// typo still gets a fresh attempt within a few frames after correction. The
// cache keys on the resolved video path (input to filesystem::open_file).
const NOT_FOUND_THROTTLE_MS: u128 = 5_000;
static NOT_FOUND_CACHE: std::sync::OnceLock<Mutex<std::collections::HashMap<String, (std::time::Instant, String)>>> = std::sync::OnceLock::new();

fn not_found_cache() -> &'static Mutex<std::collections::HashMap<String, (std::time::Instant, String)>> {
    NOT_FOUND_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn check_not_found_cache(path: &str) -> Option<String> {
    let cache = not_found_cache().lock();
    cache.get(path).and_then(|(t, msg)| {
        if t.elapsed().as_millis() < NOT_FOUND_THROTTLE_MS {
            Some(msg.clone())
        } else {
            None
        }
    })
}

fn record_not_found(path: &str, msg: String) {
    not_found_cache().lock().insert(path.to_string(), (std::time::Instant::now(), msg));
}

fn clear_not_found(path: &str) {
    not_found_cache().lock().remove(path);
}

impl ComputeInputsSnapshot {
    fn diff(&self, other: &Self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        if self.size != other.size { out.push("size"); }
        if self.output_size != other.output_size { out.push("output_size"); }
        if self.video_rotation != other.video_rotation { out.push("video_rotation"); }
        if self.adaptive_zoom_window != other.adaptive_zoom_window { out.push("adaptive_zoom_window"); }
        if self.adaptive_zoom_method != other.adaptive_zoom_method { out.push("adaptive_zoom_method"); }
        if self.input_horizontal_stretch != other.input_horizontal_stretch { out.push("input_horizontal_stretch"); }
        if self.input_vertical_stretch != other.input_vertical_stretch { out.push("input_vertical_stretch"); }
        if self.input_horizontal_stretch_raw != other.input_horizontal_stretch_raw { out.push("input_horizontal_stretch_raw"); }
        if self.input_vertical_stretch_raw != other.input_vertical_stretch_raw { out.push("input_vertical_stretch_raw"); }
        if self.lens_params_len != other.lens_params_len { out.push("lens_params"); }
        if self.lens_positions_len != other.lens_positions_len { out.push("lens_positions"); }
        if self.smoothing_camera_fov != other.smoothing_camera_fov { out.push("camera_fov"); }
        if self.integration_method != other.integration_method { out.push("integration_method"); }
        if self.keyframes_hash != other.keyframes_hash { out.push("keyframes"); }
        if self.smoothing_hash != other.smoothing_hash { out.push("smoothing"); }
        out
    }
}

fn post_mutation_invalidation(
    pre: &ComputeInputsSnapshot,
    post: &ComputeInputsSnapshot,
) -> Option<PostMutationInvalidation> {
    let diff = pre.diff(post);
    if diff.is_empty() {
        return None;
    }

    let dynamic_lens = matches!(pre.smoothing_camera_fov, SmoothingCameraFovSignature::Dynamic)
        || matches!(post.smoothing_camera_fov, SmoothingCameraFovSignature::Dynamic);
    let dynamic_lens_input_changed = dynamic_lens
        && diff.iter().any(|field| {
            matches!(
                *field,
                "size"
                    | "input_horizontal_stretch"
                    | "input_vertical_stretch"
                    | "lens_params"
                    | "lens_positions"
                    | "camera_fov"
            )
        });
    let smoothing_changed = diff.contains(&"keyframes")
        || diff.contains(&"camera_fov")
        || dynamic_lens_input_changed;

    Some(if smoothing_changed {
        PostMutationInvalidation::Smoothing
    } else {
        PostMutationInvalidation::Zoom
    })
}

#[derive(Debug, Copy, Clone, Hash, PartialEq, PartialOrd, Eq, Ord, serde::Serialize, serde::Deserialize)]
pub enum Params {
    Logo,
    InstanceId,
    ProjectData,
    EmbeddedLensProfile,
    EmbeddedPreset,
    ProjectGroup, ProjectGroupEnd,
    LoadCurrent,
    ProjectPath,
    Browse,
    LoadLens,
    OpenGyroflow,
    ReloadProject,
    OpenRecentProject,
    Status,
    AdjustGroup, AdjustGroupEnd,
    Fov,
    Smoothness,
    ZoomLimit,
    LensCorrectionStrength,
    HorizonLockAmount,
    HorizonLockRoll,
    // PositionX,
    // PositionY,
    AdditionalPitch,
    AdditionalYaw,
    InputRotation,
    Rotation,
    VideoSpeed,
    DisableStretch,
    IntegrationMethod,
    ZoomMode,
    KeyframesGroup, KeyframesGroupEnd,
    UseGyroflowsKeyframes,
    RecalculateKeyframes,
    // openfx-output-adjust-affine: output-stage post-affine UI (OpenFX only).
    OutputAdjustGroup, OutputAdjustGroupEnd,
    OutputZoom,
    OutputRotation,
    OutputOffsetX,
    OutputOffsetY,
    // openfx-output-adjust-flip: post-stab mirror toggles, OpenFX only.
    FlipHorizontal,
    FlipVertical,
    OutputSizeGroup, OutputSizeGroupEnd,
    OutputWidth,
    OutputHeight,
    OutputSizeToTimeline,
    OutputSizeSwap,
    ToggleOverview,
    DontDrawOutside,
    IncludeProjectData,
    StabilizationSpeedRamp,
    InfoGroup, InfoGroupEnd,
    LoadedProject,
    LoadedPreset,
    LoadedLens,
    CreateCamera,
    Interpolation,
    FusionStartFrame,
    // Append new IDs so existing Adobe serialized parameters keep their identity.
    ZoomModeGroup, ZoomModeGroupEnd,
    UseDynamicZoom,
    UseStaticZoom,
    TranslationInitialized,
    TranslationEnabled,
    TranslationAuto,
    TranslationReference,
    TranslationSmoothness,
    TranslationAlongAxis,
    TranslationStatus,
    PluginUpdateNotice,
    OpenPluginUpdater,
}

// ---- Plugin file logger ----
//
// The After Effects entry macro (after-effects crate) registers `win_dbg_logger` as the
// process-global `log` logger at plugin load (PF_Cmd_GLOBAL_SETUP / EntryPointFunc), before any of
// our command/render code runs. Because `log::set_logger` is one-shot, `simplelog::WriteLogger::init`
// in the old `initialize_log` then failed silently: `gyroflow-adobe.log` was created (truncated) but
// never written, and every record went to the debugger only. The Adobe plugin wins the global slot
// from a DLL-load constructor (see `adobe/src/lib.rs`) that calls `ensure_file_logger` BEFORE the
// macro. To stay safe under the Windows loader lock, the constructor only performs cheap atomic
// registration here; the real file open (`data_dir()` -> `SHGetKnownFolderPath`, `File::create`) is
// deferred to the first emitted record, which happens at command/render time, outside loader lock.
// Retained records are also sent to `win_dbg_logger` for DebugView.
const IGNORED_LOG_TARGETS: &[&str] = &["mp4parse", "wgpu", "naga", "akaze", "ureq", "rustls", "ofx"];

struct PluginFileLogger {
    inner: RwLock<Option<Box<dyn log::Log>>>,
    name: std::sync::OnceLock<String>,
    open_attempted: AtomicBool,
}
impl PluginFileLogger {
    const fn new() -> Self {
        Self { inner: RwLock::new(None), name: std::sync::OnceLock::new(), open_attempted: AtomicBool::new(false) }
    }
    fn ensure_inner(&self) {
        use std::sync::atomic::Ordering;
        if self.open_attempted.load(Ordering::Acquire) { return; }
        let mut guard = self.inner.write();
        if self.open_attempted.swap(true, Ordering::AcqRel) { return; }
        let name = self.name.get().map(String::as_str).unwrap_or("plugin");
        let log_config = IGNORED_LOG_TARGETS.iter().copied()
            .fold(simplelog::ConfigBuilder::new(), |mut cfg, x| { cfg.add_filter_ignore_str(x); cfg })
            .build();
        let data_path = gyroflow_core::settings::data_dir().join(format!("gyroflow-{name}.log"));
        let tmp_path  = std::env::temp_dir().join(format!("gyroflow-{name}.log"));
        let file = std::fs::File::create(&data_path).or_else(|_| std::fs::File::create(&tmp_path));
        match file {
            Ok(file) => { *guard = Some(simplelog::WriteLogger::new(log::LevelFilter::Debug, log_config, file)); }
            Err(e)   => { eprintln!("Failed to create plugin log file: {data_path:?} / {tmp_path:?}: {e}"); }
        }
    }
}
impl log::Log for PluginFileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
            || (metadata.level() <= log::Level::Debug
                && !IGNORED_LOG_TARGETS.iter().any(|target| metadata.target().starts_with(*target)))
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) { return; }
        // Filter before debugger formatting, file initialization and the logger lock.
        log::Log::log(&win_dbg_logger::DEBUGGER_LOGGER, record);
        self.ensure_inner();
        let guard = self.inner.read();
        if let Some(inner) = guard.as_deref() { inner.log(record); }
    }
    fn flush(&self) {
        let guard = self.inner.read();
        if let Some(inner) = guard.as_deref() { inner.flush(); }
    }
}
static PLUGIN_FILE_LOGGER: PluginFileLogger = PluginFileLogger::new();

/// Register the plugin file logger as the process-global `log` logger and remember which file to
/// write (`gyroflow-{name}.log`). Cheap and loader-lock-safe: only atomic registration happens here,
/// the file is opened lazily on the first record. Idempotent — safe to call from a DLL-load
/// constructor and again from `initialize_log`. Winning the global slot first makes the host's later
/// `win_dbg_logger` registration a no-op while still tee'ing records to the debugger.
pub fn ensure_file_logger(name: &str) {
    let _ = PLUGIN_FILE_LOGGER.name.set(name.to_string());
    if log::set_logger(&PLUGIN_FILE_LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
}

pub struct GyroflowPluginBase {
    // We should cache managers globally because it's common to have the effect applied to the same clip and cut the clip into multiple pieces
    // We don't want to create a new manager for each piece of the same clip
    // Cache key is specific enough
    pub manager_cache: ManagerCache,

    context_initialized: std::sync::Once,
}
impl Default for GyroflowPluginBase {
    fn default() -> Self {
        Self {
            manager_cache: Mutex::new(LruCache::new(std::num::NonZeroUsize::new(8).unwrap())),
            context_initialized: std::sync::Once::new(),
        }
    }
}

// Image-sequence project-resolution helpers. The gyroflow app folds a numbered
// frame folder (DNG/PNG/JPG/EXR) into one ffmpeg image2 job named after the `%0Nd`
// pattern and writes the project as `{prefix}%0{pad}d.gyroflow`. NLE hosts, however,
// report a concrete first-frame path (`A001_000001.dng`). These helpers reverse the
// app's fold rule so `get_project_path` can find the pattern project.

// Byte-for-byte the app's `IMAGE_SEQUENCE_EXTS` (gyroflow `render_queue.rs`); the app
// does not fold `.jpeg` (only `.jpg`), so neither do we.
fn is_image_sequence_ext(ext: &str) -> bool {
    ["dng", "png", "jpg", "exr"].iter().any(|x| x.eq_ignore_ascii_case(ext))
}

// Split a stem into (prefix, trailing-digit-run); `None` when it does not end in an
// ASCII digit. Mirrors gyroflow `render_queue.rs::split_image_sequence_name` digit
// extraction (digits/prefix only; extension handling lives in the caller).
fn split_trailing_digits(stem: &str) -> Option<(&str, &str)> {
    let digits_start = stem
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, _)| i)?;
    let digits = &stem[digits_start..];
    if digits.is_empty() {
        return None;
    }
    Some((&stem[..digits_start], digits))
}

// Derive the app's pattern project *filename* for an image-sequence clip path, e.g.
// `…/A001_000001.dng` -> `A001_%06d.gyroflow`. `None` for non-sequence extensions or
// names without a trailing frame number. Pure (no filesystem access); the pad width is
// the digit count, so the result is independent of which frame the host reports.
fn image_sequence_project_filename(file_path: &str) -> Option<String> {
    let path = std::path::Path::new(file_path);
    let ext = path.extension().and_then(|e| e.to_str())?;
    if !is_image_sequence_ext(ext) {
        return None;
    }
    let stem = path.file_stem().and_then(|s| s.to_str())?;
    let (prefix, digits) = split_trailing_digits(stem)?;
    Some(format!("{prefix}%0{}d.gyroflow", digits.len()))
}

impl GyroflowPluginBase {
    /// If `disable_stretch` is true, inject a `plugin_disable_stretch` flag into gyroflow JSON data
    /// so that the setting persists when the data is embedded in a preset or project.
    fn maybe_inject_disable_stretch(data: &str, disable_stretch: bool) -> String {
        if !disable_stretch { return data.to_string(); }
        if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(data) {
            json["plugin_disable_stretch"] = serde_json::Value::Bool(true);
            if let Ok(s) = serde_json::to_string(&json) {
                return s;
            }
        }
        data.to_string()
    }

    pub fn initialize_gpu_context(&self) {
        log::info!("GyroflowPluginBase::initialize_gpu_context");
        self.context_initialized.call_once(|| {
            gyroflow_core::gpu::initialize_contexts();
        });
    }
    pub fn deinitialize_gpu_context(&self) {
        log::info!("GyroflowPluginBase::deinitialize_gpu_context");
    }

    pub fn initialize_log(&self, name: &str) {
        self.initialize_log_with_level(name, log::LevelFilter::Debug);
    }

    pub fn initialize_log_with_level(&self, name: &str, level: log::LevelFilter) {
        // Install the file logger (idempotent; usually already done by the DLL-load constructor on
        // the Adobe plugin, but the only init point on the OpenFX / frei0r plugins which have no
        // competing global logger).
        ensure_file_logger(name);
        log::set_max_level(level);
        // (Re-)install the panic logger. Done here, at command/render time, rather than in the
        // constructor, so it runs AFTER the host entry macro sets its own panic hook and therefore
        // wins — preserving the prior behavior of routing panics to the log file.
        static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
        PANIC_HOOK.call_once(log_panics::init);
    }

    pub fn get_center_rect(width: usize, height: usize, org_ratio: f64) -> (usize, usize, usize, usize) {
        // If aspect ratio is different
        let new_ratio = width as f64 / height as f64;
        if (new_ratio - org_ratio).abs() > 0.1 {
            // Get center rect of original aspect ratio
            let rect = if new_ratio > org_ratio {
                ((height as f64 * org_ratio).round() as usize, height)
            } else {
                (width, (width as f64 / org_ratio).round() as usize)
            };
            (
                (width - rect.0) / 2, // x
                (height - rect.1) / 2, // y
                rect.0, // width
                rect.1 // height
            )
        } else {
            (0, 0, width, height)
        }
    }

    pub fn get_project_path(file_path: &str) -> Option<String> {
        // Candidate 1: exact same-stem project (`clip.mp4` -> `clip.gyroflow`).
        let mut project_path = std::path::Path::new(file_path).with_extension("gyroflow");
        if !project_path.exists() {
            // Candidate 2: image-sequence pattern project. Reverse the app's fold rule so a
            // DNG/PNG/JPG/EXR sequence reported by its first frame (`A001_000001.dng`) resolves
            // to the app's pattern-named project (`A001_%06d.gyroflow`). Tried before the prefix
            // scan below, which structurally cannot reach a `%0Nd` name.
            if let Some(pattern_name) = image_sequence_project_filename(file_path) {
                let candidate = match project_path.parent() {
                    Some(parent) => parent.join(&pattern_name),
                    None => std::path::PathBuf::from(&pattern_name),
                };
                if candidate.exists() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
            // Candidate 3: first project path that begins with the file name
            if let Some(parent) = project_path.parent() {
                if let Ok(paths) = std::fs::read_dir(parent) {
                    if let Some(fname) = project_path.with_extension("").file_name().map(|x| x.to_string_lossy().to_string()) {
                        for path in paths {
                            if let Ok(path) = path {
                                let path_fname = path.file_name().to_string_lossy().to_string();
                                if path_fname.starts_with(&fname) && path_fname.ends_with(".gyroflow") {
                                    project_path = path.path();
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        if project_path.exists() {
            Some(project_path.to_string_lossy().to_string())
        } else {
            None
        }
    }

    pub fn get_gyroflow_location() -> Option<String> {
        match gyroflow_core::settings::try_get("exeLocation") {
            Some(serde_json::Value::String(v)) if !v.is_empty() => {
                Some(v)
            },
            _ => {
                if cfg!(target_os = "macos") && std::path::Path::new("/Applications/GyroflowNiYien.app").exists() {
                    Some("/Applications/GyroflowNiYien.app".into())
                } else if cfg!(target_os = "macos") && std::path::Path::new("/Applications/Gyroflow.app/Contents/MacOS/gyroflow").exists() {
                    Some("/Applications/Gyroflow.app".into())
                } else {
                    None
                }
            }
        }
    }

    fn gyroflow_launch_command(location: &str, project_path: Option<&str>, target_os: &str) -> Option<GyroflowLaunchCommand> {
        if location.is_empty() {
            return None;
        }

        let project = project_path.unwrap_or_default();
        let (program, args, hide_window) = if !project.is_empty() {
            if target_os == "macos" {
                // Keep this as a file argument so LaunchServices delivers an open-file event to a running app.
                ("open", vec!["-a", location, project], false)
            } else if target_os == "windows" && location.starts_with("shell:") {
                ("cmd.exe", vec!["/c", "start", "", location, "--open", project], true)
            } else {
                (location, vec!["--open", project], false)
            }
        } else {
            if target_os == "macos" {
                ("open", vec!["-a", location], false)
            } else if target_os == "windows" && location.starts_with("shell:") {
                ("cmd.exe", vec!["/c", "start", "", location], true)
            } else {
                (location, Vec::new(), false)
            }
        };

        Some(GyroflowLaunchCommand {
            program: program.to_string(),
            args: args.into_iter().map(ToString::to_string).collect(),
            hide_window,
        })
    }

    pub fn open_gyroflow(project_path: Option<&str>) {
        if let Some(v) = Self::get_gyroflow_location() {
            if let Some(command) = Self::gyroflow_launch_command(&v, project_path, std::env::consts::OS) {
                if let Err(e) = command.spawn() {
                    rfd::MessageDialog::new()
                        .set_description(crate::i18n::tf("dialog.unable_start_gyroflow", &[("error", &format!("{e:?}"))]))
                        .show();
                }
            }
        } else {
            rfd::MessageDialog::new()
                .set_description(t!("dialog.gyroflow_not_found"))
                .show();
        }
    }

    pub fn get_param_definitions() -> Vec<ParameterType> {
        update_notice::available();
        [
            ParameterType::HiddenString { id: "InstanceId" },
            ParameterType::HiddenString { id: "ProjectPath" },
            ParameterType::HiddenString { id: "ProjectData" },
            ParameterType::HiddenString { id: "EmbeddedLensProfile" },
            ParameterType::HiddenString { id: "EmbeddedPreset" },
            ParameterType::Group { id: "ProjectGroup", label: t!("group.project"), opened: true, hidden: false, parameters: vec![
                ParameterType::Text    { id: "Status",            label: t!("label.status"),            hint: t!("hint.status"),                  hidden: false },
                ParameterType::Text    { id: "LoadedProject",     label: t!("label.loaded_project"),    hint: t!("hint.loaded_project"),          hidden: false },
                ParameterType::Button  { id: "LoadCurrent",       label: t!("label.load_current"),      hint: t!("hint.load_current"),            hidden: false },
                ParameterType::Button  { id: "Browse",            label: t!("label.browse"),            hint: t!("hint.browse"),                  hidden: false },
                ParameterType::Button  { id: "LoadLens",          label: t!("label.load_lens"),         hint: t!("hint.load_lens"),               hidden: true },
                ParameterType::Button  { id: "OpenGyroflow",      label: t!("label.open_gyroflow"),     hint: t!("hint.open_gyroflow"),           hidden: false },
                ParameterType::Button  { id: "ReloadProject",     label: t!("label.reload_project"),    hint: t!("hint.reload_project"),          hidden: true },
                ParameterType::Button  { id: "OpenRecentProject", label: t!("label.open_recent_project"), hint: t!("hint.open_recent_project"),   hidden: true },
            ] },
            ParameterType::Group { id: "AdjustGroup", label: t!("group.adjust"), opened: true, hidden: false, parameters: vec![
                ParameterType::Slider   { id: "Smoothness",             label: t!("label.smoothness"),               hint: t!("hint.smoothness"),                   min: 1.0,    max: 300.0, default: 15.0,    hidden: false },
                ParameterType::Slider   { id: "ZoomLimit",              label: t!("label.zoom_limit"),               hint: t!("hint.zoom_limit"),                   min: 51.0,   max: 300.0, default: 130.0,   hidden: true },
                ParameterType::Slider   { id: "LensCorrectionStrength", label: t!("label.lens_correction_strength"), hint: t!("hint.lens_correction_strength"),     min: 0.0,    max: 100.0, default: 100.0,   hidden: false },
                ParameterType::Slider   { id: "HorizonLockAmount",      label: t!("label.horizon_lock_amount"),      hint: t!("hint.horizon_lock_amount"),          min: 0.0,    max: 100.0, default: 0.0,     hidden: false },
                ParameterType::Slider   { id: "HorizonLockRoll",        label: t!("label.horizon_lock_roll"),        hint: t!("hint.horizon_lock_roll"),            min: -100.0, max: 100.0, default: 0.0,     hidden: true },
                ParameterType::Slider   { id: "AdditionalPitch",        label: t!("label.additional_pitch"),         hint: t!("hint.additional_pitch"),             min: -180.0, max: 180.0, default: 0.0,     hidden: true },
                ParameterType::Slider   { id: "AdditionalYaw",          label: t!("label.additional_yaw"),           hint: t!("hint.additional_yaw"),               min: -180.0, max: 180.0, default: 0.0,     hidden: true },
                ParameterType::Slider   { id: "Rotation",               label: t!("label.rotation"),                 hint: t!("hint.rotation"),                     min: -360.0, max: 360.0, default: 0.0,     hidden: true },
                // The rotation the host applied to the clip before it reached the effect (e.g. DaVinci Resolve
                // "Clip Attributes -> Rotate"). A 4-choice dropdown mirroring Resolve's options; the index maps
                // to degrees via `input_rotation_{deg_from_index,index_from_deg}`. Defaulted from the loaded
                // project's video_rotation in `stab_manager`.
                ParameterType::Select   { id: "InputRotation",          label: t!("label.input_rotation"),           hint: t!("hint.input_rotation"),
                    options: vec![ "0°", "90° left", "90° right", "180°" ],
                    default: "0°", hidden: false },
                ParameterType::Slider   { id: "Fov",                    label: t!("label.fov"),                      hint: t!("hint.fov"),                          min: 0.1,    max: 3.0,   default: 1.0,     hidden: true },
                ParameterType::Slider   { id: "VideoSpeed",             label: t!("label.video_speed"),              hint: t!("hint.video_speed"),                  min: 0.0001, max: 1000.0, default: 100.0,  hidden: true },
                ParameterType::Checkbox { id: "DisableStretch",         label: t!("label.disable_stretch"),          hint: t!("hint.disable_stretch"),              default: false, hidden: true },
                ParameterType::Select   { id: "IntegrationMethod",      label: t!("label.integration_method"),       hint: t!("hint.integration_method"),
                    options: vec![
                        t!("option.integration_none"),
                        t!("option.integration_complementary"),
                        "VQF",
                        t!("option.integration_simple_gyro"),
                        t!("option.integration_simple_gyro_accel"),
                        "Mahony",
                        "Madgwick",
                    ],
                    default: "VQF", hidden: true },
                ParameterType::Select   { id: "ZoomMode",               label: t!("label.zoom_mode"),                hint: t!("hint.zoom_mode"),
                    options: vec![
                        t!("option.zoom_mode_none"),
                        t!("option.zoom_mode_dynamic"),
                        t!("option.zoom_mode_static"),
                    ],
                    default: t!("option.zoom_mode_dynamic"), hidden: true },
                ParameterType::Checkbox { id: "ToggleOverview",         label: t!("label.toggle_overview"),          hint: t!("hint.toggle_overview"),              default: false, hidden: false },
            ] },
            ParameterType::Group { id: "KeyframesGroup", label: t!("group.keyframes"), opened: false, hidden: true, parameters: vec![
                ParameterType::Checkbox { id: "UseGyroflowsKeyframes",   label: t!("label.use_gyroflows_keyframes"),   hint: t!("hint.use_gyroflows_keyframes"),   default: false, hidden: true },
                ParameterType::Checkbox { id: "StabilizationSpeedRamp",  label: t!("label.stabilization_speed_ramp"),  hint: t!("hint.stabilization_speed_ramp"),  default: true,  hidden: true },
                ParameterType::Button   { id: "RecalculateKeyframes",    label: t!("label.recalculate_keyframes"),     hint: t!("hint.recalculate_keyframes"),       hidden: true },
                ParameterType::Button   { id: "CreateCamera",            label: t!("label.create_camera"),             hint: t!("hint.create_camera"),               hidden: true },
            ] },
            // openfx-output-adjust-affine: collapsed by default, identity defaults.
            // OpenFX render path reads these; Adobe/frei0r ignore them.
            // openfx-output-adjust-flip (2026-05-22): zoom range tightened from [0.5, 2.0]
            // to [1.0, 4.0] to sidestep the sample-out-of-bounds jitter that exposed itself
            // when zoom < 1.0. Two Boolean flip toggles added after the four sliders.
            ParameterType::Group { id: "OutputAdjustGroup", label: t!("group.output_adjust"), opened: false, hidden: false, parameters: vec![
                ParameterType::Slider  { id: "OutputZoom",     label: t!("label.output_zoom"),     hint: t!("hint.output_zoom"),     min:  1.0, max:  4.0, default: 1.0, hidden: false },
                ParameterType::Slider  { id: "OutputRotation", label: t!("label.output_rotation"), hint: t!("hint.output_rotation"), min: -10.0, max: 10.0, default: 0.0, hidden: false },
                ParameterType::Slider  { id: "OutputOffsetX",  label: t!("label.output_offset_x"), hint: t!("hint.output_offset_x"), min: -50.0, max: 50.0, default: 0.0, hidden: false },
                ParameterType::Slider  { id: "OutputOffsetY",  label: t!("label.output_offset_y"), hint: t!("hint.output_offset_y"), min: -50.0, max: 50.0, default: 0.0, hidden: false },
                ParameterType::Checkbox { id: "FlipHorizontal", label: t!("label.flip_horizontal"), hint: t!("hint.flip_horizontal"), default: false, hidden: false },
                ParameterType::Checkbox { id: "FlipVertical",   label: t!("label.flip_vertical"),   hint: t!("hint.flip_vertical"),   default: false, hidden: false },
            ] },
            ParameterType::Group { id: "OutputSizeGroup", label: t!("group.output_size"), opened: false, hidden: true, parameters: vec![
                ParameterType::Slider   { id: "OutputWidth",          label: t!("label.output_width"),           hint: t!("hint.output_width"),           min: 1.0, max: 16384.0, default: 3840.0, hidden: true },
                ParameterType::Slider   { id: "OutputHeight",         label: t!("label.output_height"),          hint: t!("hint.output_height"),          min: 1.0, max: 16384.0, default: 2160.0, hidden: true },
                ParameterType::Button   { id: "OutputSizeToTimeline", label: t!("label.output_size_to_timeline"), hint: t!("hint.output_size_to_timeline"), hidden: true },
                ParameterType::Button   { id: "OutputSizeSwap",       label: t!("label.output_size_swap"),       hint: t!("hint.output_size_swap"),       hidden: true },
                ParameterType::Select   { id: "Interpolation",        label: t!("label.interpolation"),          hint: t!("hint.interpolation"),
                    options: vec!["Lanczos4", "RobidouxSharp", "Bilinear", "Bicubic", "Robidoux", "Mitchell", "CatmullRom"], default: "Lanczos4", hidden: true },
            ] },
            ParameterType::Checkbox { id: "DontDrawOutside",      label: t!("label.dont_draw_outside"),   hint: t!("hint.dont_draw_outside"),     default: false, hidden: true },
            ParameterType::Checkbox { id: "IncludeProjectData",   label: t!("label.include_project_data"),hint: t!("hint.include_project_data"),  default: false, hidden: true },
            ParameterType::Group { id: "InfoGroup", label: t!("group.info"), opened: true, hidden: true, parameters: vec![
                ParameterType::Text { id: "LoadedPreset",  label: t!("label.loaded_preset"),  hint: t!("hint.loaded_preset"),  hidden: true },
                ParameterType::Text { id: "LoadedLens",   label: t!("label.loaded_lens"),    hint: t!("hint.loaded_lens"),     hidden: true },
            ] },
            // Keep the old dropdown's values for saved projects. Explicit actions
            // offer only the supported new choices without remapping old indices.
            ParameterType::Group { id: "ZoomModeGroup", label: t!("label.zoom_mode"), opened: true, hidden: false, parameters: vec![
                ParameterType::Button { id: "UseDynamicZoom", label: t!("option.zoom_mode_dynamic"), hint: t!("hint.zoom_mode"), hidden: false },
                ParameterType::Button { id: "UseStaticZoom", label: t!("option.zoom_mode_static"), hint: t!("hint.zoom_mode"), hidden: false },
            ] },
        ].into_iter().chain(translation::definitions()).chain([
            ParameterType::Text { id: "PluginUpdateNotice", label: t!("update.available"), hint: "", hidden: true },
            ParameterType::Button { id: "OpenPluginUpdater", label: t!("update.open_app"), hint: "", hidden: true },
        ]).collect()
    }
}

pub mod translation;

pub enum ParameterType {
    HiddenString { id: &'static str },
    TextBox      { id: &'static str, label: &'static str, hint: &'static str, hidden: bool },
    Text         { id: &'static str, label: &'static str, hint: &'static str, hidden: bool },
    Slider       { id: &'static str, label: &'static str, hint: &'static str, min: f64, max: f64, default: f64, hidden: bool },
    Checkbox     { id: &'static str, label: &'static str, hint: &'static str, default: bool, hidden: bool },
    Button       { id: &'static str, label: &'static str, hint: &'static str, hidden: bool },
    Group        { id: &'static str, label: &'static str, opened: bool, parameters: Vec<ParameterType>, hidden: bool },
    Select       { id: &'static str, label: &'static str, hint: &'static str, options: Vec<&'static str>, default: &'static str, hidden: bool },
}

#[derive(Debug, Clone)]
pub enum TimeType {
    Frame(f64),
    Milliseconds(f64),
    Microseconds(i64),
    FrameOrMicrosecond((Option<f64>, Option<i64>))
}
pub trait GyroflowPluginParams {
    fn set_visible(&mut self, _param: Params, _visible: bool) -> PluginResult<()> { Ok(()) }
    fn set_enabled(&mut self, param: Params, enabled: bool) -> PluginResult<()>;
    fn set_label(&mut self, param: Params, label: &str) -> PluginResult<()>;
    fn set_hint(&mut self, param: Params, hint: &str) -> PluginResult<()>;

    fn set_f64(&mut self, param: Params, value: f64) -> PluginResult<()>;
    fn get_f64(&self, param: Params) -> PluginResult<f64>;
    fn get_f64_at_time(&self, param: Params, time: TimeType) -> PluginResult<f64>;
    fn set_bool(&mut self, param: Params, value: bool) -> PluginResult<()>;
    fn get_bool(&self, param: Params) -> PluginResult<bool>;
    fn get_bool_at_time(&self, param: Params, time: TimeType) -> PluginResult<bool>;
    fn set_string(&mut self, param: Params, value: &str) -> PluginResult<()>;
    fn get_string(&self, param: Params) -> PluginResult<String>;
    fn set_i32(&mut self, param: Params, value: i32) -> PluginResult<()>;
    fn get_i32(&self, param: Params) -> PluginResult<i32>;

    fn is_keyframed(&self, param: Params) -> bool;
    fn get_keyframes(&self, param: Params) -> Vec<(TimeType, f64)>;
    fn clear_keyframes(&mut self, param: Params) -> PluginResult<()>;
    fn set_f64_at_time(&mut self, param: Params, time: TimeType, value: f64) -> PluginResult<()>;
}

#[derive(Default, Clone)]
pub struct KeyframableParams {
    pub use_gyroflows_keyframes: bool,
    pub cached_keyframes: KeyframeManager
}

fn changed_host_keyframes(stab: &StabilizationManager, host: &KeyframableParams) -> Vec<KeyframeType> {
    let params = stab.params.read();
    let project = stab.keyframes.read();
    let smoothing = stab.smoothing.read();
    let horizon = &smoothing.horizon_lock;
    let defaults = [
        (KeyframeType::Fov, params.fov),
        (KeyframeType::MaxZoom, params.max_zoom.unwrap_or(0.0)),
        (KeyframeType::SmoothingParamSmoothness, smoothing.current().get_parameter("smoothness")),
        (KeyframeType::LensCorrectionStrength, params.lens_correction_amount),
        (KeyframeType::LockHorizonAmount, if horizon.lock_enabled { horizon.horizonlockpercent } else { 0.0 }),
        (KeyframeType::LockHorizonRoll, if horizon.lock_enabled { horizon.horizonroll } else { 0.0 }),
        (KeyframeType::VideoSpeed, params.video_speed),
        (KeyframeType::VideoRotation, params.video_rotation),
        (KeyframeType::AdditionalRotationX, params.additional_rotation.0),
        (KeyframeType::AdditionalRotationY, params.additional_rotation.1),
    ];
    defaults.into_iter().filter_map(|(typ, default)| {
        if host.use_gyroflows_keyframes && project.is_keyframed_internally(&typ) {
            return None;
        }
        let host_keys = host.cached_keyframes.get_keyframes(&typ).filter(|keys| !keys.is_empty())?;
        let project_keys = project.get_keyframes(&typ).filter(|keys| !keys.is_empty());
        let first_value = host_keys.first_key_value().unwrap().1.value;
        let equivalent = if host_keys.values().all(|key| key.value == first_value) {
            // A constant host value is equivalent to an unkeyframed project default.
            project_keys.map_or(default == first_value, |keys| keys.values().all(|key| key.value == first_value))
        } else {
            // Ignore random keyframe IDs, but preserve timestamps, values and easing.
            // The project's time scale applies before the host provider is called.
            host.cached_keyframes.timestamp_scale.unwrap_or(1.0) == 1.0
                && project_keys.is_some_and(|keys| keys.len() == host_keys.len() && keys.iter().zip(host_keys).all(|((pt, p), (ht, h))| {
                    pt == ht && p.value == h.value && p.easing == h.easing
                }))
        };
        (!equivalent).then_some(typ)
    }).collect()
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GyroflowPluginBaseInstance {
    #[serde(skip)]
    pub keyframable_params: Arc<RwLock<KeyframableParams>>,

    #[serde(skip)]
    pub managers: LruCache<String, Arc<StabilizationManager>>,

    pub reload_values_from_project: bool,

    pub original_video_size: (usize, usize),
    pub original_output_size: (usize, usize),
    pub timeline_size: (usize, usize),
    pub num_frames: usize,
    pub fps: f64,
    pub has_motion: bool,
    pub ever_changed: bool,
    pub cache_keyframes_every_frame: bool,
    pub framebuffer_inverted: bool,
    pub anamorphic_adjust_size: bool,
    pub always_set_input_rotation: bool,
    pub auto_disable_stretch: bool,

    pub opencl_disabled: bool,

    // Gate for the load-time InputRotation step in `stab_manager` (openfx-restore-rotation-order).
    // Only the OpenFX plugin enables this (per call, Edit/Color pages only); Adobe and frei0r
    // never set it, keeping their load path byte-identical to before the step existed.
    // Not persisted: the owning wrapper re-decides it on every `stab_manager` call.
    #[serde(skip)]
    pub apply_input_rotation_on_load: bool,

    // Gate for the load-time host-placement neutralization step in `stab_manager`
    // (adobe-output-geometry-recompute-once). Only the Adobe Premiere path enables this, per call,
    // when the clip aspect differs from the sequence aspect (the host's Motion owns orientation);
    // OpenFX / frei0r / AE never set it, keeping their load path byte-identical. Not persisted:
    // re-decided on every `stab_manager` call from the captured sequence_size / source_size.
    #[serde(skip)]
    pub host_owns_orientation: bool,

    // The project's rotation as imported (`stab.params.video_rotation` right after import,
    // before any mutation or runtime InputRotation override touches it). Re-captured on every
    // cache-miss rebuild; single source of truth for "InputRotation = 0°" semantics. Not
    // persisted by design — it must always be re-derived from the project itself (spec:
    // "Original project rotation survives restore").
    #[serde(skip)]
    pub original_project_rotation: Option<f64>,

    // plugins-host-timeline-trim: the project's trim envelope as imported
    // (seconds within the master media), captured by `clear_imported_project_trim`
    // right before the window is cleared. Re-captured on every cache-miss
    // rebuild; not persisted — always re-derived from the project itself.
    // Consumed by the OFX render path as the initial stabilization window when
    // the host reports no sub-range (untrimmed timeline item): the app-side trim
    // then drives the window directly, and the out-of-window render guard keeps
    // the black-border invariant if the host renders beyond it.
    #[serde(skip)]
    pub original_project_trim_ranges: Vec<(f64, f64)>,

    // Raw container rotation metadata (tkhd-style degrees, NOT normalized for display) of the
    // source video, captured during the cache-miss build in `stab_manager` (bare-video branch:
    // `load_video_file` metadata; .gyroflow branch: the `always_set_input_rotation` probe).
    // `None` when the source file is unreadable (e.g. cross-platform project paths) or the
    // probe was skipped. Consumed by the Premiere render path to detect host media pre-rotation
    // (adobe-media-rotation-compensation). Reset at every cache-miss build entry so a stale
    // value never leaks across project switches. Not persisted: re-derived from the source.
    #[serde(skip)]
    pub container_media_rotation: Option<i32>,

    // Gate for the rotated-anamorphic-full-frame step in `stab_manager`
    // (adobe-rotated-anamorphic-full-frame). Only the Adobe Premiere render path
    // sets this (per call, before `stab_manager`), mirroring `host_owns_orientation`;
    // OpenFX / frei0r / AE never set it, keeping their load path byte-identical.
    // This is only host eligibility — the per-project conditions (container
    // rotation 90/270 + lens raw stretch ≠ 1) are evaluated inside `stab_manager`.
    // Not persisted: re-decided on every render call.
    #[serde(skip)]
    pub premiere_rotated_anamorphic: bool,
}
impl Clone for GyroflowPluginBaseInstance {
    fn clone(&self) -> Self {
        Self {
            managers:                       self.managers.clone(),
            original_output_size:           self.original_output_size,
            original_video_size:            self.original_video_size,
            timeline_size:                  self.timeline_size,
            num_frames:                     self.num_frames,
            fps:                            self.fps,
            has_motion:                     self.has_motion,
            reload_values_from_project:     self.reload_values_from_project,
            ever_changed:                   self.ever_changed,
            opencl_disabled:                self.opencl_disabled,
            cache_keyframes_every_frame:    self.cache_keyframes_every_frame,
            framebuffer_inverted:           self.framebuffer_inverted,
            anamorphic_adjust_size:         self.anamorphic_adjust_size,
            always_set_input_rotation:      self.always_set_input_rotation,
            auto_disable_stretch:           self.auto_disable_stretch,
            apply_input_rotation_on_load:   self.apply_input_rotation_on_load,
            host_owns_orientation:          self.host_owns_orientation,
            original_project_rotation:      self.original_project_rotation,
            original_project_trim_ranges:   self.original_project_trim_ranges.clone(),
            container_media_rotation:       self.container_media_rotation,
            premiere_rotated_anamorphic:    self.premiere_rotated_anamorphic,
            keyframable_params:             Arc::new(RwLock::new(self.keyframable_params.read().clone())),
        }
    }
}
impl Default for GyroflowPluginBaseInstance {
    fn default() -> Self {
        Self {
            managers:                       LruCache::new(std::num::NonZeroUsize::new(20).unwrap()),
            original_output_size:           (0, 0),
            original_video_size:            (0, 0),
            timeline_size:                  (0, 0),
            num_frames:                     0,
            fps:                            0.0,
            has_motion:                     false,
            reload_values_from_project:     true,
            ever_changed:                   false,
            opencl_disabled:                false,
            cache_keyframes_every_frame:    true,
            framebuffer_inverted:           false,
            anamorphic_adjust_size:         true,
            always_set_input_rotation:      false,
            auto_disable_stretch:           true,
            apply_input_rotation_on_load:   false,
            host_owns_orientation:          false,
            original_project_rotation:      None,
            original_project_trim_ranges:   Vec::new(),
            container_media_rotation:       None,
            premiere_rotated_anamorphic:    false,
            keyframable_params: Arc::new(RwLock::new(KeyframableParams {
                use_gyroflows_keyframes:  false, // TODO param_set.parameter::<Bool>("UseGyroflowsKeyframes")?.get_value()?,
                cached_keyframes:         KeyframeManager::default()
            })),
        }
    }
}

/// Map ZoomMode dropdown index to gyroflow_core's `adaptive_zoom_window`:
///   0 = No zoom    -> 0.0
///   1 = Dynamic    -> 4.0   (gyroflow default, smoothing window in seconds)
///   2 = Static     -> -1.0  (sentinel for static crop in core)
pub fn zoom_window_from_mode_index(idx: i32) -> f64 {
    match idx {
        0 => 0.0,
        2 => -1.0,
        _ => 4.0,
    }
}
/// Inverse mapping: derive the dropdown index from a project's `adaptive_zoom_window`.
pub fn mode_index_from_zoom_window(window: f64) -> i32 {
    if window <= -0.9 { 2 }
    else if window < 0.0001 { 0 }
    else { 1 }
}

/// Visible actions never write the legacy no-zoom value.
pub fn zoom_mode_from_action(param: Params) -> Option<i32> {
    match param {
        Params::UseDynamicZoom => Some(1),
        Params::UseStaticZoom => Some(2),
        _ => None,
    }
}

/// `InputRotation` is a 4-choice dropdown matching DaVinci Resolve's Clip-Attributes "Rotate" options:
///   0 = 0°        -> 0
///   1 = 90° left  -> 90
///   2 = 90° right -> -90  (== 270°)
///   3 = 180°      -> 180
pub fn input_rotation_deg_from_index(index: i32) -> f64 {
    match index {
        1 => 90.0,
        2 => -90.0,
        3 => 180.0,
        _ => 0.0,
    }
}
/// Inverse mapping: derive the dropdown index from a rotation in degrees (accepts 0/90/180/270 and
/// their negatives; anything that isn't a quarter turn falls back to 0°).
pub fn input_rotation_index_from_deg(deg: f64) -> i32 {
    match (((deg % 360.0) + 360.0) % 360.0).round() as i64 {
        90 => 1,
        270 => 2,
        180 => 3,
        _ => 0,
    }
}

// ------------------------------------------------------------------------------------------------
// InputRotation runtime-override geometry (openfx-restore-rotation-order).
// Hoisted from openfx/src/gyroflow.rs so the gated load-time rotation step in `stab_manager`
// and the OpenFX render-path override share one implementation (no logic fork). These are pure
// functions plus one in-place stab mutation; invalidation/recompute policy stays with the caller
// (the load path relies on the §11.4 snapshot diff, the OpenFX live-edit path invalidates
// zooming/undistortion explicitly).
// ------------------------------------------------------------------------------------------------

/// Normalize an arbitrary rotation in degrees to a quarter-turn bucket in `[0, 360)`.
pub fn normalized_quarter_turn_deg(deg: f64) -> i32 {
    let rounded = deg.round() as i32;
    ((rounded % 360) + 360) % 360
}

/// `true` when the rotation swaps width/height (90° or 270°).
pub fn is_sideways_rotation(deg: f64) -> bool {
    matches!(normalized_quarter_turn_deg(deg), 90 | 270)
}

/// Resolve the effective `video_rotation` implied by the `InputRotation` dropdown against the
/// project's original rotation. Returns `None` when the target already matches the stab's
/// current rotation (idempotence early-out), `Some(target)` when a change must be applied.
pub fn input_rotation_target_rotation(
    project_rotation: f64,
    current_video_rotation: f64,
    input_rotation_index: i32,
) -> Option<f64> {
    let input_rotation = input_rotation_deg_from_index(input_rotation_index);
    let target_rotation = if normalized_quarter_turn_deg(input_rotation) == 0 {
        project_rotation
    } else {
        input_rotation
    };

    if normalized_quarter_turn_deg(target_rotation) == normalized_quarter_turn_deg(current_video_rotation) {
        None
    } else {
        Some(target_rotation)
    }
}

/// Transpose the requested output size when the target rotation changes sideways parity
/// relative to the project rotation.
pub fn input_rotation_output_size(project_rotation: f64, target_rotation: f64, output_width: usize, output_height: usize) -> (usize, usize) {
    if is_sideways_rotation(project_rotation) != is_sideways_rotation(target_rotation) {
        (output_height, output_width)
    } else {
        (output_width, output_height)
    }
}

/// Apply the InputRotation-implied `video_rotation` + `output_size` transpose to a stab manager
/// in place. Returns the effective rotation when a change was applied, `None` when the target
/// already matches (no mutation). Performs NO invalidation or recompute — callers decide:
/// the load-time step lets the post-mutation snapshot diff fire the single recompute, while the
/// OpenFX render/live-edit wrapper invalidates zooming/undistortion itself.
/// Note the order: `video_rotation` is written first so `set_output_size`'s aspect constraint
/// (`constrained_output_size` in gyroflow-core) sees the rotated input orientation.
pub fn apply_input_rotation_to_stab(
    project_rotation: f64,
    input_rotation_index: i32,
    output_size: (usize, usize),
    stab: &StabilizationManager,
) -> Option<f64> {
    let current_video_rotation = stab.params.read().video_rotation;
    let target_rotation = input_rotation_target_rotation(project_rotation, current_video_rotation, input_rotation_index)?;
    {
        let mut stab_params = stab.params.write();
        stab_params.video_rotation = target_rotation;
    }
    let output_size = input_rotation_output_size(project_rotation, target_rotation, output_size.0, output_size.1);
    stab.set_output_size(output_size.0, output_size.1);

    Some(target_rotation)
}

/// Diagnostic kill-switch for the Premiere media pre-rotation compensation
/// (adobe-media-rotation-compensation). `GYROFLOW_ADOBE_MEDIA_ROTATION=0|off|false` restores the
/// pre-change render behavior (no inference, original neutralization condition). Read once.
pub fn adobe_media_rotation_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        match std::env::var("GYROFLOW_ADOBE_MEDIA_ROTATION") {
            Ok(v) => {
                let v = v.trim().to_ascii_lowercase();
                let off = v == "0" || v == "off" || v == "false";
                if off { log::info!("Adobe media-rotation compensation disabled via GYROFLOW_ADOBE_MEDIA_ROTATION"); }
                !off
            }
            Err(_) => true,
        }
    })
}

/// Diagnostic kill-switch for the Premiere rotated-anamorphic-full-frame step
/// (adobe-rotated-anamorphic-full-frame). `GYROFLOW_ADOBE_ANAMORPHIC_FULL_FRAME=0|off|false`
/// restores the pre-change behavior (anamorphic rotated clips keep the cropped framing).
/// Read once.
pub fn adobe_anamorphic_full_frame_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        match std::env::var("GYROFLOW_ADOBE_ANAMORPHIC_FULL_FRAME") {
            Ok(v) => {
                let v = v.trim().to_ascii_lowercase();
                let off = v == "0" || v == "off" || v == "false";
                if off { log::info!("Adobe rotated-anamorphic-full-frame disabled via GYROFLOW_ADOBE_ANAMORPHIC_FULL_FRAME"); }
                !off
            }
            Err(_) => true,
        }
    })
}

/// Gating predicate for the rotated-anamorphic-full-frame step
/// (adobe-rotated-anamorphic-full-frame): all three must hold —
/// the host is eligible (only the Premiere render path sets it), the source
/// container carries a quarter-turn rotation (Premiere's media pipeline
/// pre-rotates the buffer), and the lens has a real anamorphic squeeze
/// (raw stretch mirrors, which survive `disable_lens_stretch`).
/// Landscape anamorphic clips (rotation 0/None) and non-anamorphic rotated
/// clips (stretch 1) stay on the unchanged path.
pub fn should_render_rotated_anamorphic_full_frame(
    host_eligible: bool,
    container_rotation: Option<i32>,
    h_stretch_raw: f64,
    v_stretch_raw: f64,
) -> bool {
    if !host_eligible {
        return false;
    }
    let quarter_turn = container_rotation.map_or(false, |r| {
        let n = r.rem_euclid(360);
        n == 90 || n == 270
    });
    if !quarter_turn {
        return false;
    }
    let has_stretch = (h_stretch_raw > 0.01 && (h_stretch_raw - 1.0).abs() > 1e-6)
        || (v_stretch_raw > 0.01 && (v_stretch_raw - 1.0).abs() > 1e-6);
    has_stretch
}

/// Infer whether the host (Premiere) pre-rotated the input buffer according to the source
/// container's rotation metadata, and return the display rotation (degrees, same convention as
/// `video_rotation` / OFX InputRotation) to feed the kernel-level input rotation
/// (`BufferDescription.rotation`). `None` = do not compensate (buffer arrives un-rotated).
///
/// Signals (design D1/D5/D7 of adobe-media-rotation-compensation):
/// - `container_raw_rotation` — raw container degrees captured at build time; `Some(0)` means
///   "no metadata" (host never pre-rotates), `None` means "source unreadable" (degraded mode).
/// - buffer-vs-source aspect transposition (tolerance-based, proxy-resolution safe) confirms an
///   actual 90/270 pre-rotation; squarish sources give no signal and fall back to trusting the
///   metadata (modern Premiere always applies it). 180 has no size signal either — trusted.
/// - Degraded mode (`None`): only the transposition signal + a sideways project `video_rotation`.
pub fn infer_host_media_prerotation(
    container_raw_rotation: Option<i32>,
    video_size: (usize, usize),
    video_rotation: f64,
    in_size: (usize, usize),
) -> Option<f32> {
    if video_size.0 == 0 || video_size.1 == 0 || in_size.0 == 0 || in_size.1 == 0 {
        return None;
    }

    let src_aspect = video_size.0 as f64 / video_size.1 as f64;
    let transposed_aspect = video_size.1 as f64 / video_size.0 as f64;
    let in_aspect = in_size.0 as f64 / in_size.1 as f64;
    // Squarish sources: transposed and source aspect are indistinguishable within tolerance.
    let squarish = (src_aspect - transposed_aspect).abs() / src_aspect.max(transposed_aspect) < 0.02;
    let rel = |a: f64, b: f64| (a - b).abs() / b.max(1e-9);
    let matches_transposed = !squarish
        && rel(in_aspect, transposed_aspect) < 0.05
        && rel(in_aspect, transposed_aspect) < rel(in_aspect, src_aspect);

    // Sign convention, calibrated on device (design D8, C6505 2026-07-02): Premiere needs the
    // RAW direction — i.e. the inverse of the display rotation ((360 - display) % 360) — unlike
    // the OFX/Resolve path which feeds the display-side InputRotation degrees directly. Feeding
    // the display direction produced frames flipped by exactly 180° with otherwise correct
    // geometry (90<->270 swap keeps the transposed size mapping but reverses content direction).
    // Working hypothesis: Premiere's vertically-flipped GPU framebuffer reverses rotation
    // handedness in the kernel's input-rotation mapping.
    let flip = |display: i32| -> f32 { ((360 - display.rem_euclid(360)) % 360) as f32 };

    match container_raw_rotation {
        Some(raw) if raw.rem_euclid(360) == 0 => None,
        Some(raw) => {
            // Same normalize convention as the InputRotation default derivation above.
            let display = (360 - raw.rem_euclid(360)) % 360;
            match display {
                90 | 270 => {
                    if matches_transposed || squarish { Some(flip(display)) } else { None }
                }
                180 => Some(180.0),
                // Non-quarter-turn containers are unexpected — do not guess.
                _ => None,
            }
        }
        None => {
            // Source unreadable at build time: the only signal left is the buffer transposition;
            // trust the project rotation when it is sideways (app derives it from the same
            // container metadata by default).
            let vr = (video_rotation.round() as i32).rem_euclid(360);
            if matches_transposed && (vr == 90 || vr == 270) { Some(flip(vr)) } else { None }
        }
    }
}

impl GyroflowPluginBaseInstance {
    fn adopt_loaded_context(&mut self, context: &LoadedContext) {
        self.original_video_size = context.original_video_size;
        self.original_output_size = context.original_output_size;
        self.original_project_rotation = context.original_project_rotation;
        self.original_project_trim_ranges.clone_from(&context.original_project_trim_ranges);
        self.container_media_rotation = context.container_media_rotation;
        self.num_frames = context.num_frames;
        self.fps = context.fps;
        self.has_motion = context.has_motion;
    }

    fn publish_loaded_names(&self, context: &LoadedContext, params: &mut dyn GyroflowPluginParams) -> PluginResult<()> {
        for (param, value) in [
            (Params::LoadedProject, context.loaded_project.as_str()),
            (Params::LoadedLens, context.loaded_lens.as_str()),
            (Params::LoadedPreset, context.loaded_preset.as_deref().unwrap_or_default()),
        ] {
            if params.get_string(param).ok().as_deref() != Some(value) {
                params.set_string(param, value)?;
            }
        }
        Ok(())
    }

    pub fn update_loaded_state(&mut self, params: &mut dyn GyroflowPluginParams, loaded: bool) {
        let _ = params.set_enabled(Params::Fov, loaded);
        let _ = params.set_enabled(Params::Smoothness, loaded);
        let _ = params.set_enabled(Params::ZoomLimit, loaded);
        let _ = params.set_enabled(Params::LensCorrectionStrength, loaded);
        let _ = params.set_enabled(Params::HorizonLockAmount, loaded);
        let _ = params.set_enabled(Params::HorizonLockRoll, loaded);
        //let _ = params.set_enabled(Params::PositionX, loaded);
        //let _ = params.set_enabled(Params::PositionY, loaded);
        let _ = params.set_enabled(Params::AdditionalPitch, loaded);
        let _ = params.set_enabled(Params::AdditionalYaw, loaded);
        let _ = params.set_enabled(Params::Rotation, loaded);
        let _ = params.set_enabled(Params::VideoSpeed, loaded);
        let _ = params.set_enabled(Params::DisableStretch, loaded);
        let _ = params.set_enabled(Params::IntegrationMethod, loaded);
        let _ = params.set_enabled(Params::ZoomMode, loaded);
        self.update_zoom_actions(params, loaded);
        let _ = params.set_enabled(Params::ToggleOverview, loaded);
        let _ = params.set_enabled(Params::ReloadProject, loaded);
        let _ = params.set_enabled(Params::OutputWidth, loaded);
        let _ = params.set_enabled(Params::OutputHeight, loaded);
        let _ = params.set_enabled(Params::OutputSizeToTimeline, loaded);
        let _ = params.set_enabled(Params::OutputSizeSwap, loaded);
        let _ = params.set_string(Params::Status, if loaded { t!("status.ok") } else { t!("status.project_not_loaded") });
        let _ = params.set_label(Params::OpenGyroflow, if loaded { t!("label.open_gyroflow_loaded") } else { t!("label.open_gyroflow") });
    }

    fn update_zoom_actions(&self, params: &mut dyn GyroflowPluginParams, loaded: bool) {
        let mode = params.get_i32(Params::ZoomMode).unwrap_or(1);
        let _ = params.set_enabled(Params::UseDynamicZoom, loaded && mode != 1);
        let _ = params.set_enabled(Params::UseStaticZoom, loaded && mode != 2);
    }

    pub fn initialize_instance_id(&mut self, instance_id: &mut String) {
        if instance_id.is_empty() {
            self.ever_changed = true;
            self.reload_values_from_project = true;
            *instance_id = format!("{}", fastrand::u64(..));
        }
    }

    pub fn set_keyframe_provider(&self, stab: &StabilizationManager) {
        let kparams = self.keyframable_params.clone();
        stab.keyframes.write().set_custom_provider(move |kf, typ, timestamp_ms| -> Option<f64> {
            let params = kparams.read();
            if params.use_gyroflows_keyframes && kf.is_keyframed_internally(typ) { return None; }
            params.cached_keyframes.value_at_video_timestamp(typ, timestamp_ms)
        });
    }
    pub fn cache_keyframes(&mut self, params: &dyn GyroflowPluginParams, use_gyroflows_keyframes: bool, num_frames: usize, fps: f64) {
        let mut mgr = KeyframeManager::new();
        macro_rules! cache_key {
            ($typ:expr, $param:expr, $scale:expr) => {
                if params.is_keyframed($param) {
                    if self.cache_keyframes_every_frame { // Query every frame
                        for t in 0..num_frames {
                            let time = t as f64;
                            let timestamp_us = ((time / fps * 1_000_000.0)).round() as i64;

                            if let Ok(v) = params.get_f64_at_time($param, TimeType::FrameOrMicrosecond((Some(time), Some(timestamp_us)))) {
                                mgr.set(&$typ, timestamp_us, v / $scale);
                            }
                        }
                    } else {
                        // Cache only the keyframes at their timestamps
                        for (t, v) in params.get_keyframes($param) {
                            let timestamp_us = match t {
                                TimeType::FrameOrMicrosecond((Some(f), None)) |
                                TimeType::Frame(f) => ((f / fps * 1_000_000.0)).round() as i64,
                                TimeType::Milliseconds(ms) => (ms * 1_000.0).round() as i64,
                                TimeType::Microseconds(us) => us,
                                TimeType::FrameOrMicrosecond((_,    Some(timestamp_us))) => timestamp_us,
                                TimeType::FrameOrMicrosecond((None, None)) => unreachable!(),
                            };

                            mgr.set(&$typ, timestamp_us, v / $scale);
                        }
                    }
                } else {
                    if let Ok(v) = params.get_f64($param) {
                        mgr.set(&$typ, 0, v / $scale);
                    }
                }
            };
        }
        cache_key!(KeyframeType::Fov,                       Params::Fov,                    1.0);
        cache_key!(KeyframeType::MaxZoom,                   Params::ZoomLimit,              1.0);
        cache_key!(KeyframeType::SmoothingParamSmoothness,  Params::Smoothness,             100.0);
        cache_key!(KeyframeType::LensCorrectionStrength,    Params::LensCorrectionStrength, 100.0);
        cache_key!(KeyframeType::LockHorizonAmount,         Params::HorizonLockAmount,      1.0);
        cache_key!(KeyframeType::LockHorizonRoll,           Params::HorizonLockRoll,        1.0);
        cache_key!(KeyframeType::VideoSpeed,                Params::VideoSpeed,             100.0);
        cache_key!(KeyframeType::VideoRotation,             Params::Rotation,               1.0);
        //cache_key!(KeyframeType::ZoomingCenterX,            Params::PositionX,              100.0);
        //cache_key!(KeyframeType::ZoomingCenterY,            Params::PositionY,              100.0);
        cache_key!(KeyframeType::AdditionalRotationX,       Params::AdditionalYaw,          1.0);
        cache_key!(KeyframeType::AdditionalRotationY,       Params::AdditionalPitch,        1.0);

        let mut kparams = self.keyframable_params.write();
        kparams.use_gyroflows_keyframes = use_gyroflows_keyframes;
        kparams.cached_keyframes = mgr;
    }

    fn maybe_auto_disable_stretch_for_lens(
        &self,
        params: &mut dyn GyroflowPluginParams,
        disable_stretch: &mut bool,
        input_horizontal_stretch: f64,
        input_vertical_stretch: f64,
    ) -> PluginResult<()> {
        if !self.auto_disable_stretch || *disable_stretch {
            return Ok(());
        }

        let lens_has_stretch =
            (input_horizontal_stretch > 0.01 && (input_horizontal_stretch - 1.0).abs() > 1e-6)
            || (input_vertical_stretch > 0.01 && (input_vertical_stretch - 1.0).abs() > 1e-6);
        if lens_has_stretch {
            params.set_bool(Params::DisableStretch, true)?;
            *disable_stretch = true;
        }
        Ok(())
    }

    fn maybe_auto_disable_stretch_from_embedded_data(
        &self,
        params: &mut dyn GyroflowPluginParams,
        disable_stretch: &mut bool,
    ) -> PluginResult<()> {
        if !self.auto_disable_stretch || *disable_stretch {
            return Ok(());
        }

        for param_id in [Params::EmbeddedLensProfile, Params::EmbeddedPreset, Params::ProjectData] {
            if let Ok(d) = params.get_string(param_id) {
                if !d.is_empty() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&d) {
                        if v.get("plugin_disable_stretch").and_then(|v| v.as_bool()).unwrap_or(false) {
                            *disable_stretch = true;
                            let _ = params.set_bool(Params::DisableStretch, true);
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn maybe_disable_lens_stretch_on_load(
        &self,
        _params: &mut dyn GyroflowPluginParams,
        disable_stretch: &mut bool,
        stab: &StabilizationManager,
    ) -> PluginResult<bool> {
        if !*disable_stretch {
            return Ok(false);
        }
        // The core records the host's coordinate scale independently of the
        // optical lens. Every timestamp-selected calibration uses the same
        // conversion, so metadata sample counts must not change this decision.
        stab.disable_lens_stretch(self.anamorphic_adjust_size);
        let lens = stab.lens.read();
        log::debug!(target: "stab.load",
            "input stretch applied: host={:?} residual=({:.6},{:.6}) adjust_size={}",
            lens.applied_input_stretch(), lens.horizontal_stretch_normalized(),
            lens.vertical_stretch_normalized(), self.anamorphic_adjust_size);
        Ok(true)
    }

    // Gated load-time InputRotation step (openfx-restore-rotation-order D1). Called from the
    // cache-miss mutation block in `stab_manager`. Returns the effective rotation when a
    // rotation + output-size transpose was applied to the stab, `None` when the step is
    // disabled (flag unset — Adobe/frei0r/Fusion), no project rotation was captured yet, or
    // the InputRotation target already matches the stab's current rotation (no mutation).
    // Reads the same param inputs as the OpenFX render-path override
    // (`InputRotation` + `OutputWidth`/`OutputHeight`), so that override's
    // target-== -current early-out makes it a no-op on freshly rebuilt stabs.
    pub fn maybe_apply_input_rotation_on_load(&self, params: &dyn GyroflowPluginParams, stab: &StabilizationManager) -> Option<f64> {
        if !self.apply_input_rotation_on_load {
            return None;
        }
        let project_rotation = self.original_project_rotation?;
        let input_rotation_index = params.get_i32(Params::InputRotation).ok()?;
        let output_size = (
            params.get_f64(Params::OutputWidth).ok()? as usize,
            params.get_f64(Params::OutputHeight).ok()? as usize,
        );
        apply_input_rotation_to_stab(project_rotation, input_rotation_index, output_size, stab)
    }

    pub fn stab_manager(&mut self, params: &mut dyn GyroflowPluginParams, manager_cache: &ManagerCache, out_size: (usize, usize), open_gyroflow_if_no_data: bool) -> PluginResult<Arc<StabilizationManager>> {
        let mut disable_stretch = params.get_bool(Params::DisableStretch)?;

        let instance_id = params.get_string(Params::InstanceId)?;
        let path = params.get_string(Params::ProjectPath)?;
        if path.is_empty() {
            translation::update_ui(params, None);
            self.update_loaded_state(params, false);
            return Err("Path is empty".into());
        }

        if self.timeline_size == (0, 0) {
            self.timeline_size = out_size;
        }

        let key = format!("{path}{disable_stretch}{instance_id}");
        // A render worker may still hold the previous manager after clear_stab.
        // An explicit reload must read the project instead of reusing that manager.
        let cloned = if self.reload_values_from_project { None }
            else { manager_cache.lock().get(&key).cloned() };
        let stab = if let Some(loaded) = cloned {
            let stab = loaded.manager;
            self.adopt_loaded_context(&loaded.context);
            // The same key may now refer to a replacement published by an explicit reload.
            if self.managers.peek(&key).map_or(true, |cached| !Arc::ptr_eq(cached, &stab)) {
                let use_gyroflows_keyframes = params.get_bool(Params::UseGyroflowsKeyframes).unwrap_or_default();
                self.cache_keyframes(params, use_gyroflows_keyframes, self.num_frames, self.fps.max(1.0));
                self.managers.put(key.to_owned(), stab.clone());
                self.update_loaded_state(params, loaded.context.loaded);
            }
            self.publish_loaded_names(&loaded.context, params)?;
            self.set_keyframe_provider(&stab);
            translation::load(params, &stab, false)?;
            if translation::apply(params, &stab)? { stab.recompute_blocking(); }
            translation::update_ui(params, Some(&stab));
            stab
        } else {
            log::info!("new stab manager for key: {key}");
            // Re-derived below from the source of this build; must not leak across project switches.
            self.container_media_rotation = None;
            self.original_project_trim_ranges.clear();
            let mut stab = StabilizationManager::default();
            {
                // Find first lens profile database with loaded profiles
                let lock = manager_cache.lock();
                for (_, v) in lock.iter() {
                    if v.manager.lens_profile_db.read().loaded {
                        stab.lens_profile_db = v.manager.lens_profile_db.clone();
                        break;
                    }
                }
            }
            {
                let mut stab = stab.stabilization.write();
                stab.share_wgpu_instances = true;
                stab.interpolation = match params.get_i32(Params::Interpolation) {
                    Ok(1) => gyroflow_core::stabilization::Interpolation::RobidouxSharp,
                    Ok(2) => gyroflow_core::stabilization::Interpolation::Bilinear,
                    Ok(3) => gyroflow_core::stabilization::Interpolation::Bicubic,
                    Ok(4) => gyroflow_core::stabilization::Interpolation::Robidoux,
                    Ok(5) => gyroflow_core::stabilization::Interpolation::Mitchell,
                    Ok(6) => gyroflow_core::stabilization::Interpolation::CatmullRom,
                    _     => gyroflow_core::stabilization::Interpolation::Lanczos4,
                };
                log::info!("Interpolation: {:?}", stab.interpolation);
            }

            let is_video = !path.ends_with(".gyroflow");
            if is_video {
                // §11.7: short-circuit the retry storm before invoking open_file.
                if let Some(cached_msg) = check_not_found_cache(&path) {
                    return Err(format!("open_file (cached NotFound, retry throttled): {cached_msg}").into());
                }
                let url = filesystem::path_to_url(&path);
                let mut file = match filesystem::open_file(&url, false, false) {
                    Ok(f) => {
                        clear_not_found(&path);
                        f
                    }
                    Err(e) => {
                        let is_not_found = matches!(
                            &e,
                            gyroflow_core::filesystem::FilesystemError::IOError(io)
                                if io.kind() == std::io::ErrorKind::NotFound,
                        );
                        if is_not_found {
                            record_not_found(&path, format!("{e}"));
                        }
                        return Err(e.into());
                    }
                };
                let filesize = file.size;
                match stab.load_video_file(file.get_file(), filesize, &url, None, true) {
                    Ok(md) => {
                        self.container_media_rotation = Some(md.rotation);
                        if out_size != (0, 0) {
                            stab.params.write().output_size = out_size; // Default to timeline output size
                        }
                        if let Some(preset_out_size) = stab.input_file.read().preset_output_size {
                            stab.params.write().output_size = preset_out_size;
                        }

                        if let Ok(d) = params.get_string(Params::EmbeddedLensProfile) {
                            if !d.is_empty() {
                                if let Err(e) = stab.load_lens_profile(&d) {
                                    rfd::MessageDialog::new()
                                        .set_description(crate::i18n::tf("dialog.failed_load_lens", &[("error", &format!("{e:?}"))]))
                                        .show();
                                }
                            }
                        }
                        if let Ok(d) = params.get_string(Params::EmbeddedPreset) {
                            if !d.is_empty() {
                                let mut is_preset = false;
                                if let Err(e) = stab.import_gyroflow_data(d.as_bytes(), true, None, |_|(), Arc::new(AtomicBool::new(false)), &mut is_preset, true) {
                                    rfd::MessageDialog::new()
                                        .set_description(crate::i18n::tf("dialog.failed_load_preset", &[("error", &format!("{e:?}"))]))
                                        .show();
                                } else {
                                    self.original_project_trim_ranges = clear_imported_project_trim(&stab);
                                }
                            }
                        }
                        if params.get_bool(Params::IncludeProjectData)? {
                            if let Ok(data) = stab.export_gyroflow_data(gyroflow_core::GyroflowProjectType::WithGyroData, "{}", None) {
                                let data = GyroflowPluginBase::maybe_inject_disable_stretch(&data, disable_stretch);
                                params.set_string(Params::ProjectData, &data)?;
                            }
                        }
                        if md.rotation != 0 && self.reload_values_from_project {
                            let r = ((360 - md.rotation) % 360) as f64;
                            params.set_i32(Params::InputRotation, input_rotation_index_from_deg(r))?;
                            stab.params.write().video_rotation = r;
                        }
                        if !stab.gyro.read().file_metadata.read().has_accurate_timestamps && open_gyroflow_if_no_data {
                            GyroflowPluginBase::open_gyroflow(params.get_string(Params::ProjectPath).ok().as_deref());
                        }
                    },
                    Err(e) => {
                        let embedded_data = params.get_string(Params::ProjectData)?;
                        if !embedded_data.is_empty() {
                            let mut is_preset = false;
                            stab.import_gyroflow_data(embedded_data.as_bytes(), true, None, |_|(), Arc::new(AtomicBool::new(false)), &mut is_preset, true).map_err(|e| {
                                self.update_loaded_state(params, false);
                                format!("load_gyro_data error: {e}")
                            })?;
                            self.original_project_trim_ranges = clear_imported_project_trim(&stab);
                        } else {
                            log::error!("An error occured: {e:?}");
                            self.update_loaded_state(params, false);
                            params.set_string(Params::Status, t!("status.failed_load_info"))?;
                            params.set_hint(Params::Status, &crate::i18n::tf("status.error_loading", &[("path", &path), ("error", &format!("{e:?}"))]))?;
                            if open_gyroflow_if_no_data {
                                GyroflowPluginBase::open_gyroflow(params.get_string(Params::ProjectPath).ok().as_deref());
                            }
                            return Err(e.into());
                        }
                    }
                }
            } else {
                // §11.7 extension: throttle the rebuild storm for failing .gyroflow builds too.
                // Without this, any build failure below re-runs the full import (gyro integration
                // + fov compute, hundreds of ms) on every host render request.
                if let Some(cached_msg) = check_not_found_cache(&path) {
                    self.update_loaded_state(params, false);
                    return Err(format!("gyroflow project load (cached failure, retry throttled): {cached_msg}").into());
                }
                let project_data = {
                    if params.get_bool(Params::IncludeProjectData)? && !params.get_string(Params::ProjectData)?.is_empty() {
                        params.get_string(Params::ProjectData)?
                    } else {
                        match std::fs::read_to_string(&path) {
                            Ok(data) => {
                                if params.get_bool(Params::IncludeProjectData)? {
                                    params.set_string(Params::ProjectData, &data)?;
                                } else {
                                    params.set_string(Params::ProjectData, "")?;
                                }
                                data
                            }
                            Err(e) => {
                                // Previously a silent fallback to "" that failed later inside
                                // import_gyroflow_data with a misleading error. Fail here with the
                                // real cause and record it for the throttle.
                                let msg = format!("cannot read project file: {e}");
                                record_not_found(&path, msg.clone());
                                self.update_loaded_state(params, false);
                                return Err(msg.into());
                            }
                        }
                    }
                };
                let mut is_preset = false;
                stab.import_gyroflow_data(project_data.as_bytes(), true, Some(&filesystem::path_to_url(&path)), |_|(), Arc::new(AtomicBool::new(false)), &mut is_preset, true).map_err(|e| {
                    let msg = format!("load_gyro_data error: {e}");
                    record_not_found(&path, msg.clone());
                    self.update_loaded_state(params, false);
                    msg
                })?;
                self.original_project_trim_ranges = clear_imported_project_trim(&stab);

                if self.always_set_input_rotation {
                    // Container-rotation probe. The source video is NOT required here — frames come
                    // from the host and the project already carries video_rotation — so a missing
                    // file (e.g. a cross-platform project path like /Volumes/... on Windows) must
                    // degrade to warn + skip. Bailing out with `?` would keep the manager out of the
                    // cache and turn every host render request into a full rebuild, freezing the
                    // host (adobe-media-rotation-compensation).
                    let url = stab.input_file.read().url.clone();
                    match filesystem::open_file(&url, false, false) {
                        Ok(mut file) => {
                            let filesize = file.size;
                            match gyroflow_core::util::get_video_metadata(file.get_file(), filesize, &url) {
                                Ok(video_md) => {
                                    self.container_media_rotation = Some(video_md.rotation);
                                    if video_md.rotation != 0 && self.reload_values_from_project {
                                        let r = ((360 - video_md.rotation) % 360) as f64;
                                        params.set_i32(Params::InputRotation, input_rotation_index_from_deg(r))?;
                                        stab.params.write().video_rotation = r;
                                    }
                                }
                                Err(e) => {
                                    log::warn!("Container rotation probe: get_video_metadata failed for {url}: {e:?}; skipping (project video_rotation stays in effect)");
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("Container rotation probe: cannot open source video {url} ({e}); skipping (project video_rotation stays in effect)");
                        }
                    }
                }
            }

            translation::load(params, &stab, self.reload_values_from_project)?;
            let loaded = {
                stab.params.write().calculate_ramped_timestamps(&stab.keyframes.read(), false, true);
                let gf_params = stab.params.read();
                self.original_video_size = gf_params.size;
                self.original_output_size = gf_params.output_size;
                // Capture the project's rotation as imported, before the mutation block below or
                // any runtime InputRotation override can touch it. Re-captured on every cache-miss
                // rebuild — never read back from a parameter the override writes (design D2).
                self.original_project_rotation = Some(gf_params.video_rotation);
                self.num_frames = gf_params.frame_count;
                self.fps = gf_params.fps;
                let loaded = gf_params.duration_ms > 0.0;
                if loaded && self.reload_values_from_project {
                    self.reload_values_from_project = false;
                    let smooth = stab.smoothing.read();
                    let smoothness = smooth.current().get_parameter("smoothness");
                    params.set_f64(Params::Fov,                    gf_params.fov)?;
                    params.set_f64(Params::Smoothness,             smoothness * 100.0)?;
                    params.set_f64(Params::ZoomLimit,              gf_params.max_zoom.unwrap_or(0.0))?;
                    params.set_f64(Params::LensCorrectionStrength, (gf_params.lens_correction_amount * 100.0).min(100.0))?;
                    params.set_f64(Params::HorizonLockAmount,      if smooth.horizon_lock.lock_enabled { smooth.horizon_lock.horizonlockpercent } else { 0.0 })?;
                    params.set_f64(Params::HorizonLockRoll,        if smooth.horizon_lock.lock_enabled { smooth.horizon_lock.horizonroll } else { 0.0 })?;
                    params.set_f64(Params::VideoSpeed,             gf_params.video_speed * 100.0)?;
                    //params.set_f64(Params::PositionX,              gf_params.adaptive_zoom_center_offset.0 * 100.0)?;
                    //params.set_f64(Params::PositionY,              gf_params.adaptive_zoom_center_offset.1 * 100.0)?;
                    params.set_f64(Params::AdditionalYaw,          gf_params.additional_rotation.0)?;
                    params.set_f64(Params::AdditionalPitch,        gf_params.additional_rotation.1)?;
                    params.set_f64(Params::Rotation,               gf_params.video_rotation)?;
                    // Default the host-applied clip rotation to the project's video_rotation. The host (e.g.
                    // Resolve Clip Attributes) derives its rotation from the same container metadata Gyroflow
                    // derived video_rotation from, so for clips with rotation metadata this matches. Gated by
                    // reload_values_from_project (first load / reload / new lens), so a user-set value is not
                    // clobbered on subsequent renders. The bare-video path above already sets it to the same
                    // (360 - md.rotation) % 360 value, so this is idempotent there. Stored as a dropdown index.
                    params.set_i32(Params::InputRotation,          input_rotation_index_from_deg(gf_params.video_rotation))?;
                    params.set_i32(Params::IntegrationMethod,      stab.gyro.read().integration_method as i32)?;
                    params.set_i32(Params::ZoomMode,               mode_index_from_zoom_window(gf_params.adaptive_zoom_window))?;

                    params.set_f64(Params::OutputWidth,            self.original_output_size.0 as f64)?;
                    params.set_f64(Params::OutputHeight,           self.original_output_size.1 as f64)?;

                    params.set_i32(Params::Interpolation, match stab.stabilization.read().interpolation {
                        gyroflow_core::stabilization::Interpolation::Lanczos4      => 0,
                        gyroflow_core::stabilization::Interpolation::RobidouxSharp => 1,
                        gyroflow_core::stabilization::Interpolation::Bilinear      => 2,
                        gyroflow_core::stabilization::Interpolation::Bicubic       => 3,
                        gyroflow_core::stabilization::Interpolation::Robidoux      => 4,
                        gyroflow_core::stabilization::Interpolation::Mitchell      => 5,
                        gyroflow_core::stabilization::Interpolation::CatmullRom    => 6,
                    })?;

                    let keyframes = stab.keyframes.read();
                    let all_keys = keyframes.get_all_keys();
                    params.set_bool(Params::UseGyroflowsKeyframes, !all_keys.is_empty())?;

                    // Auto-enable DisableStretch if the loaded lens has anamorphic stretch != 1.
                    // Gated by reload_values_from_project (true only on first load / project reload / new lens),
                    // so the user can manually un-check afterwards without it being re-applied each frame.
                    let (xs, ys) = {
                        let lens = stab.lens.read();
                        (lens.horizontal_stretch_normalized(), lens.vertical_stretch_normalized())
                    };
                    self.maybe_auto_disable_stretch_for_lens(params, &mut disable_stretch, xs, ys)?;

                    for k in all_keys {
                        if let Some(keys) = keyframes.get_keyframes(k) {
                            if !keys.is_empty() {
                                macro_rules! set_keys {
                                    ($name:expr, $scale:expr) => {
                                        params.clear_keyframes($name)?;
                                        for (ts, v) in keys {
                                            let ts = if k == &KeyframeType::VideoSpeed { gf_params.get_source_timestamp_at_ramped_timestamp(*ts) } else { *ts };
                                            let time = (((ts as f64 / 1000.0) * gf_params.fps) / 1000.0).round();
                                            params.set_f64_at_time($name, TimeType::FrameOrMicrosecond((Some(time), Some(ts))), v.value * $scale)?;
                                        }
                                    };
                                }
                                match k {
                                    KeyframeType::Fov                      => { set_keys!(Params::Fov,                    1.0); },
                                    KeyframeType::SmoothingParamSmoothness => { set_keys!(Params::Smoothness,             100.0); },
                                    KeyframeType::MaxZoom                  => { set_keys!(Params::ZoomLimit,              1.0); },
                                    KeyframeType::LensCorrectionStrength   => { set_keys!(Params::LensCorrectionStrength, 100.0); },
                                    KeyframeType::LockHorizonAmount        => { set_keys!(Params::HorizonLockAmount,      1.0); },
                                    KeyframeType::LockHorizonRoll          => { set_keys!(Params::HorizonLockRoll,        1.0); },
                                    KeyframeType::VideoSpeed               => { set_keys!(Params::VideoSpeed,             100.0); },
                                    KeyframeType::VideoRotation            => { set_keys!(Params::Rotation,               1.0); },
                                    //KeyframeType::ZoomingCenterX           => { set_keys!(Params::PositionX,              100.0); },
                                    //KeyframeType::ZoomingCenterY           => { set_keys!(Params::PositionY,              100.0); },
                                    KeyframeType::AdditionalRotationX      => { set_keys!(Params::AdditionalYaw,          1.0); },
                                    KeyframeType::AdditionalRotationY      => { set_keys!(Params::AdditionalPitch,        1.0); },
                                    _ => { }
                                }
                            }
                        }
                    }
                }
                let use_gyroflows_keyframes = params.get_bool(Params::UseGyroflowsKeyframes).unwrap_or_default();
                self.cache_keyframes(params, use_gyroflows_keyframes, self.num_frames, self.fps.max(1.0));
                let has_file_motion = stab.gyro.read().has_motion();
                self.has_motion = has_file_motion || has_active_video_motion(&stab);
                loaded
            };

            // Preserve the imported context before host geometry and trim adaptation mutate the manager.
            let loaded_context = Arc::new(LoadedContext::from_import(self, &stab, &path, loaded));
            self.adopt_loaded_context(&loaded_context);
            self.publish_loaded_names(&loaded_context, params)?;
            self.update_loaded_state(params, loaded_context.loaded);

            // §11.3: snapshot compute-params inputs immediately after import #1
            // and before the OFX-side mutation block. Captured here (vs inside
            // the `let loaded = { ... }` scope) so the read locks acquired by
            // snapshot_compute_inputs do not nest with the gf_params guard held
            // inside that block.
            let pre_snapshot = snapshot_compute_inputs(&stab);
            // The serialized snapshot excludes custom_provider. Compare its effective
            // host overrides against the project that import already computed.
            let host_keyframe_changes = changed_host_keyframes(&stab, &self.keyframable_params.read());

            // adobe-rotated-anamorphic-full-frame: Premiere renders rotated anamorphic
            // sources as a squeezed full frame. Keep the DESKTOP pipeline intact —
            // lens stretch stays active (isotropic camera matrix, self-consistent
            // add-back everywhere) and the project's desqueezed output_size is
            // preserved below — and let the kernel's per-axis output-rect mapping
            // squeeze the desqueezed frame into the fixed source-geometry buffer.
            // Disabling the stretch here instead would leave the camera matrix
            // anisotropic in un-rotated buffer axes; after the quarter-turn rotation
            // the output projection puts that anisotropy on the wrong axis (framing
            // collapses by 1/stretch²) and the kernel's add-back reconstruction
            // diverges from the fov model (floating letterbox bars) — see the
            // change's design.md D6. Landscape anamorphic, non-anamorphic and
            // non-Premiere paths resolve to `false` → byte-identical behavior.
            let rotated_anamorphic_full_frame = adobe_anamorphic_full_frame_enabled() && {
                let lens = stab.lens.read();
                let h_raw = lens.input_horizontal_stretch_raw().unwrap_or(lens.input_horizontal_stretch);
                let v_raw = lens.input_vertical_stretch_raw().unwrap_or(lens.input_vertical_stretch);
                should_render_rotated_anamorphic_full_frame(
                    self.premiere_rotated_anamorphic,
                    self.container_media_rotation,
                    h_raw,
                    v_raw,
                )
            };
            if rotated_anamorphic_full_frame && disable_stretch {
                // A stale DisableStretch (auto-set by the lens check above, by a
                // pre-change build persisted in pending params, or by the PAR probe)
                // would re-create the mismatched-anisotropy state — force the stretch
                // back on and keep the stored param consistent. The cache-key
                // recompute below picks up the flip.
                disable_stretch = false;
                let _ = params.set_bool(Params::DisableStretch, false);
                log::info!(target: "stab.load", "[adobe-geom] rotated anamorphic full frame: stale DisableStretch cleared");
            }

            // Check if loaded preset/project/lens data contains the plugin_disable_stretch flag
            if !rotated_anamorphic_full_frame {
                self.maybe_auto_disable_stretch_from_embedded_data(params, &mut disable_stretch)?;
            }

            self.maybe_disable_lens_stretch_on_load(params, &mut disable_stretch, &stab)?;

            stab.set_fov_overview(params.get_bool(Params::ToggleOverview)?);

            {
                let mut params = stab.params.write();
                params.framebuffer_inverted = self.framebuffer_inverted;
            }

            stab.init_size();
            stab.set_output_size(params.get_f64(Params::OutputWidth)? as _, params.get_f64(Params::OutputHeight)? as _);

            // Load-time InputRotation step (openfx-restore-rotation-order D1): apply the
            // InputRotation-implied video_rotation + output_size transpose before the §11.4
            // post-mutation snapshot, so the first recompute after a rebuild never observes the
            // hybrid "rotated content + untransposed output_size" state (which made the core
            // Max-Zoom limiter misclassify every frame on host restore). Must run after the
            // `set_output_size(OutputWidth/Height)` call above — that call would otherwise
            // overwrite the transposed size with the persisted landscape params — and before the
            // ZoomMode bucket-preserve step below. Gated by an instance flag that only the OpenFX
            // plugin enables (Edit/Color pages); Adobe/frei0r never set it (flag defaults false),
            // keeping their load path byte-identical. When InputRotation already matches the
            // project rotation (fresh drop, landscape clips) this is a no-op and the
            // skip-recompute fast path is preserved.
            if let Some(effective_rotation) = self.maybe_apply_input_rotation_on_load(&*params, &stab) {
                log::info!(target: "stab.load", "load-time input rotation applied: effective_rotation={} output_size={:?}", effective_rotation, stab.params.read().output_size);
            }

            // Load-time host-placement neutralization (adobe-output-geometry-recompute-once):
            // when the clip aspect differs from the sequence aspect, the host's Motion owns all
            // orientation, so neutralize any rotation baked into the .gyroflow and output at the
            // source/clip geometry — making a rotated-project clip behave like a rotation-free one.
            // This was previously done on every rendered frame in premiere.rs, gated by an
            // `output_size != render_buffer` check that is unsatisfiable at host proxy resolution
            // (constrained_output_size scales the proxy request back up to the native frame), so a
            // full recompute fired per frame. Doing it here, once, in the cache-miss build lets the
            // §11.4 post-mutation snapshot fire the single recompute; steady-state frames are cache
            // hits with no geometry work. Gated by a flag only the Adobe Premiere path sets (per
            // call, on aspect mismatch); OpenFX / frei0r / AE leave it false → byte-unchanged.
            //
            // Order matches the proven per-frame recipe: zero Params::Rotation + rebuild the
            // keyframe cache (so the cached VideoRotation@t=0 read by frame_transform becomes 0),
            // then zero core video_rotation BEFORE re-setting output_size so constrained_output_size
            // does not transpose the source bounds back into a portrait letterbox. get_f64(Output
            // Width/Height) already returns source_size on mismatch (parameters.rs), which
            // constrained_output_size scales up to the stable native landscape frame.
            // adobe-media-rotation-compensation D3: when the container carries rotation metadata,
            // Premiere's media pipeline (not Motion) owns orientation and pre-rotates the buffer
            // before the effect — neutralizing here would zero video_rotation and force the source
            // geometry onto an already-rotated buffer. Yield to the kernel-level compensation in
            // the render path instead. Metadata-free sources keep the original condition verbatim.
            let host_prerotates_media = adobe_media_rotation_enabled()
                && self.container_media_rotation.map_or(false, |r| r.rem_euclid(360) != 0);
            if self.host_owns_orientation && !host_prerotates_media {
                let _ = params.set_f64(Params::Rotation, 0.0);
                let ugk = params.get_bool(Params::UseGyroflowsKeyframes).unwrap_or_default();
                self.cache_keyframes(params, ugk, self.num_frames, self.fps.max(1.0));
                stab.params.write().video_rotation = 0.0;
                stab.set_output_size(params.get_f64(Params::OutputWidth)? as _, params.get_f64(Params::OutputHeight)? as _);
                log::info!(target: "stab.load", "[adobe-geom] host-placement neutralization at load: output_size={:?}", stab.params.read().output_size);
            } else if self.host_owns_orientation {
                log::info!(target: "stab.load", "[adobe-geom] neutralization suppressed: host pre-rotates media (container rotation={:?})", self.container_media_rotation);
            }

            // adobe-rotated-anamorphic-full-frame: the OutputWidth/Height getter derives
            // from sequence/source geometry and can never return the project's desqueezed
            // output size — restore it (captured right after import) so the fov trajectory
            // and framing stay identical to the desktop app. The kernel then maps this
            // logical output onto the full output rect per axis, squeezing the desqueezed
            // frame into the source-geometry buffer; the user desqueezes in the host
            // (Motion Scale Width × squeeze). Runs after the neutralization block so no
            // later set_output_size can clobber it (neutralization is suppressed for
            // pre-rotated media anyway — this ordering is defensive).
            if rotated_anamorphic_full_frame && self.original_output_size.0 > 0 && self.original_output_size.1 > 0 {
                stab.set_output_size(self.original_output_size.0, self.original_output_size.1);
                log::info!(target: "stab.load", "[adobe-geom] rotated anamorphic full frame: stretch kept, output_size restored to {:?} (container_rotation={:?})", stab.params.read().output_size, self.container_media_rotation);
            }

            self.set_keyframe_provider(&stab);

            if let Ok(im) = params.get_i32(Params::IntegrationMethod) {
                let mut gyro = stab.gyro.write();
                let im = im as usize;
                // apply_transforms reintegrates the full raw_imu — seconds on
                // long recorder sessions — so only pay it when the method
                // actually changes vs. what the imported project integrated with.
                if gyro.integration_method != im {
                    gyro.integration_method = im;
                    gyro.apply_transforms();
                }
            }

            if let Ok(zm) = params.get_i32(Params::ZoomMode) {
                // ZoomMode is a 3-value OFX dropdown but adaptive_zoom_window
                // is a continuous f64 in the project file. The naive
                // `params.write() = zoom_window_from_mode_index(zm)` lossy
                // round-trip clobbers any project value that doesn't land
                // exactly on {0.0, -1.0, 4.0} — e.g. a desktop-saved
                // smoothing window of 2.0 gets quietly forced to 4.0 on
                // every OFX load, producing fovs that disagree with the
                // desktop app's preview and re-firing the §11 snapshot diff
                // (see optimize-stab-load-pipeline design.md §29).
                // Only overwrite when the user's OFX choice changes the
                // bucket; within the same bucket preserve the project's
                // exact value.
                let current = stab.params.read().adaptive_zoom_window;
                if mode_index_from_zoom_window(current) != zm {
                    stab.params.write().adaptive_zoom_window = zoom_window_from_mode_index(zm);
                }
            }

            // §11.4 + §11.5: skip the redundant second recompute when nothing
            // relevant changed since import #1; otherwise route through smoothing
            // only when the effective camera FOV can change, or zoom for proven
            // geometry-only mutations. The skip target is the
            // 25-iter / ~85 s Max-Zoom limiter rerun observed in
            // gyroflow-openfx.log for a non-anamorphic Canon MXF where import
            // #1 reported `any above limit: false` but the post-mutation
            // recompute disagreed. Diff list goes to `stab.load` so a future
            // log shows which mutation actually triggers the rerun.
            let translation_changed = translation::apply(params, &stab)?;
            let post_snapshot = snapshot_compute_inputs(&stab);
            // A video without a preset can have integrated gyro but no initial smoothing pass.
            let needs_first_pass = is_video && {
                let gyro = stab.gyro.read();
                !gyro.quaternions.is_empty() && gyro.smoothed_quaternions.is_empty()
            };
            let invalidation = if host_keyframe_changes.is_empty() && !needs_first_pass {
                post_mutation_invalidation(&pre_snapshot, &post_snapshot)
            } else {
                Some(PostMutationInvalidation::Smoothing)
            };
            if let Some(invalidation) = invalidation {
                let mut diff = pre_snapshot.diff(&post_snapshot);
                if needs_first_pass { diff.push("initial_smoothing"); }
                if !host_keyframe_changes.is_empty() { diff.push("host_keyframes"); }
                log::info!(target: "stab.load", "post-mutation recompute fired, diff={diff:?} invalidation={} host_keyframes={host_keyframe_changes:?}", invalidation.as_str());
                match invalidation {
                    PostMutationInvalidation::Smoothing => stab.invalidate_smoothing(),
                    PostMutationInvalidation::Zoom => stab.invalidate_zooming(),
                }
                stab.recompute_blocking();
            } else {
                if translation_changed {
                    stab.recompute_blocking();
                } else {
                    log::info!(target: "stab.load", "post-mutation recompute skipped, no input change");
                }
            }
            translation::update_ui(params, Some(&stab));
            let inverse = !(params.get_bool(Params::UseGyroflowsKeyframes)? && stab.keyframes.read().is_keyframed_internally(&KeyframeType::VideoSpeed));
            stab.params.write().calculate_ramped_timestamps(&stab.keyframes.read(), inverse, inverse);

            let stab = Arc::new(stab);
            // Recompute cache key in case disable_stretch was auto-flipped (lens-stretch detection
            // above or plugin_disable_stretch JSON flag). Caching under the original false-key
            // would otherwise pin the disabled stab manager (lens permanently stretched=1.0) under
            // the disable=false key, making toggling DisableStretch off look identical to on.
            let key = format!("{path}{disable_stretch}{instance_id}");
            // Successful build — clear any throttle record so a fixed project reloads immediately.
            clear_not_found(&path);
            // Insert to static global cache
            manager_cache.lock().put(key.to_owned(), LoadedManager { manager: stab.clone(), context: loaded_context });
            // Cache it in this instance as well
            self.managers.put(key.to_owned(), stab.clone());

            stab
        };

        Ok(stab)
    }

    pub fn clear_stab(&mut self, manager_cache: &ManagerCache) {
        let local_keys = self.managers.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
        self.managers.clear();

        // If there are no more local references, delete it from global cache
        let mut lock = manager_cache.lock();
        for key in local_keys {
            if let Some(v) = lock.get(&key) {
                if Arc::strong_count(&v.manager) == 1 {
                    lock.pop(&key);
                }
            }
        }
    }

    pub fn disable_opencl(&mut self) {
        if !self.opencl_disabled {
            unsafe { std::env::set_var("NO_OPENCL", "1") };
            self.opencl_disabled = true;
        }
    }

    pub fn set_status(&mut self, params: &mut dyn GyroflowPluginParams, status: &str, hint: &str, ok: bool) {
        if params.get_string(Params::Status).unwrap_or_default() != status {
            let _ = params.set_string(Params::Status, status);
            let _ = params.set_hint(Params::Status, hint);
            if ok {
                self.update_loaded_state(params, ok);
            }
        }
    }

    pub fn browse(current_path: &str) -> String {
        let mut d = rfd::FileDialog::new()
            .add_filter("Project and video files", &["mp4", "mov", "mxf", "braw", "r3d", "insv", "gyroflow"]);
        if !current_path.is_empty() {
            if let Some(path) = std::path::Path::new(current_path).parent() {
                d = d.set_directory(path);
            }
        }
        if let Some(d) = d.pick_file() {
            d.display().to_string()
        } else {
            String::new()
        }
    }

    pub fn param_changed(&mut self, params: &mut dyn GyroflowPluginParams, manager_cache: &ManagerCache, param: Params, user_edited: bool) -> Result<(), Box<dyn std::error::Error>> {
        let param = if user_edited {
            if let Some(mode) = zoom_mode_from_action(param) {
                params.set_i32(Params::ZoomMode, mode)?;
                Params::ZoomMode
            } else { param }
        } else { param };
        if param == Params::ZoomMode {
            self.update_zoom_actions(params, self.has_motion);
        }
        if param == Params::Browse {
            let new_path = Self::browse(&params.get_string(Params::ProjectPath)?);
            if !new_path.is_empty() {
                params.set_string(Params::ProjectPath, &new_path)?;
                self.reload_values_from_project = true;
                self.clear_stab(manager_cache);
                translation::update_ui(params, None);
            }
        }
        if param == Params::LoadLens {
            let lens_directory = gyroflow_core::settings::data_dir().join("lens_profiles");
            log::info!("lens directory: {lens_directory:?}");

            let mut d = rfd::FileDialog::new().add_filter("Lens profiles and presets", &["json", "gyroflow"]);
            d = d.set_directory(lens_directory);
            if let Some(d) = d.pick_file() {
                let d = d.display().to_string();
                if !d.is_empty() {
                    if let Ok(contents) = std::fs::read_to_string(&d) {
                        if d.ends_with(".json") {
                            params.set_string(Params::EmbeddedLensProfile, &contents)?;
                        } else {
                            params.set_string(Params::EmbeddedPreset, &contents)?;
                        }
                        self.reload_values_from_project = true;
                    }
                    self.clear_stab(&manager_cache);
                }
            }
        }
        if param == Params::OpenGyroflow {
            GyroflowPluginBase::open_gyroflow(params.get_string(Params::ProjectPath).ok().as_deref());
        }
        if param == Params::OpenPluginUpdater {
            GyroflowPluginBase::open_gyroflow(None);
        }
        if param == Params::OpenRecentProject {
            let last_project = gyroflow_core::settings::get_str("lastProject", "");
            if !last_project.is_empty() {
                params.set_string(Params::ProjectPath, &last_project)?;
                self.reload_values_from_project = true;
                self.clear_stab(&manager_cache);
                translation::update_ui(params, None);
            }
        }
        if param == Params::ProjectPath || param == Params::ReloadProject || param == Params::LoadCurrent || param == Params::DontDrawOutside {
            if (param == Params::ProjectPath && user_edited) || param == Params::ReloadProject || param == Params::LoadCurrent {
                self.reload_values_from_project = true;
            }
            self.clear_stab(&manager_cache);
            if matches!(param, Params::ProjectPath | Params::LoadCurrent) {
                translation::update_ui(params, None);
            }
        }
        if param == Params::IncludeProjectData {
            let path = params.get_string(Params::ProjectPath)?;
            let ds = params.get_bool(Params::DisableStretch).unwrap_or(false);
            if params.get_bool(Params::IncludeProjectData).unwrap_or_default() {
                if path.ends_with(".gyroflow") {
                    if let Ok(data) = std::fs::read_to_string(&path) {
                        if StabilizationManager::project_has_motion_data(data.as_bytes()) {
                            let data = GyroflowPluginBase::maybe_inject_disable_stretch(&data, ds);
                            params.set_string(Params::ProjectData, &data)?;
                        } else {
                            if let Some((_, stab)) = self.managers.peek_lru() {
                                if let Ok(data) = stab.export_gyroflow_data(gyroflow_core::GyroflowProjectType::WithGyroData, "{}", None) {
                                    let data = GyroflowPluginBase::maybe_inject_disable_stretch(&data, ds);
                                    params.set_string(Params::ProjectData, &data)?;
                                }
                            }
                        }
                    } else {
                        params.set_string(Params::ProjectData, "")?;
                    }
                } else {
                    if let Some((_, stab)) = self.managers.peek_lru() {
                        if let Ok(data) = stab.export_gyroflow_data(gyroflow_core::GyroflowProjectType::WithGyroData, "{}", None) {
                            let data = GyroflowPluginBase::maybe_inject_disable_stretch(&data, ds);
                            params.set_string(Params::ProjectData, &data)?;
                        }
                    }
                }
            } else {
                params.set_string(Params::ProjectData, &"")?;
            }
        }
        if user_edited {
            if param == Params::OutputWidth || param == Params::OutputHeight || param == Params::OutputSizeSwap || param == Params::OutputSizeToTimeline {
                if param == Params::OutputSizeSwap {
                    let (w, h) = (params.get_f64(Params::OutputWidth)?, params.get_f64(Params::OutputHeight)? as _);
                    params.set_f64(Params::OutputWidth, h)?;
                    params.set_f64(Params::OutputHeight, w)?;
                }
                if param == Params::OutputSizeToTimeline {
                    params.set_f64(Params::OutputWidth, self.timeline_size.0 as f64)?;
                    params.set_f64(Params::OutputHeight, self.timeline_size.1 as f64)?;
                }
                for (_, v) in self.managers.iter_mut() {
                    v.set_output_size(params.get_f64(Params::OutputWidth)? as _, params.get_f64(Params::OutputHeight)? as _);
                    v.invalidate_blocking_zooming();
                }
            }
            match param {
                Params::Fov | Params::Smoothness | Params::ZoomLimit | Params::LensCorrectionStrength |
                Params::HorizonLockAmount | Params::HorizonLockRoll |
                //Params::PositionX | Params::PositionY |
                Params::AdditionalPitch | Params::AdditionalYaw |
                Params::Rotation | Params::InputRotation | Params::VideoSpeed | Params::IntegrationMethod | Params::ZoomMode |
                Params::UseGyroflowsKeyframes | Params::RecalculateKeyframes |
                Params::TranslationEnabled | Params::TranslationAuto | Params::TranslationReference |
                Params::TranslationSmoothness | Params::TranslationAlongAxis => {

                    if !self.ever_changed {
                        // Invalidating a shared manager does not remove this project's measured translation.
                        if let Some((_, stab)) = self.managers.peek_lru() {
                            translation::update_ui(params, Some(stab));
                        }
                        self.ever_changed = true;
                        params.set_string(Params::InstanceId, &format!("{}", fastrand::u64(..)))?;
                        self.clear_stab(manager_cache);
                    }
                    let use_gyroflows_keyframes = params.get_bool(Params::UseGyroflowsKeyframes).unwrap_or_default();
                    self.cache_keyframes(params, use_gyroflows_keyframes, self.num_frames, self.fps.max(1.0));
                    for (_, v) in self.managers.iter_mut() {
                        if translation::is_setting(param) {
                            translation::apply(params, v)?;
                            v.invalidate_blocking_zooming();
                        }
                        match param {
                            Params::IntegrationMethod => {
                                if let Ok(im) = params.get_i32(Params::IntegrationMethod) {
                                    let mut gyro = v.gyro.write();
                                    gyro.integration_method = im as usize;
                                    gyro.apply_transforms();
                                }
                                v.invalidate_blocking_smoothing();
                                v.invalidate_blocking_zooming();
                            }
                            Params::ZoomMode => {
                                if let Ok(zm) = params.get_i32(Params::ZoomMode) {
                                    v.params.write().adaptive_zoom_window = zoom_window_from_mode_index(zm);
                                }
                                v.invalidate_blocking_zooming();
                            }
                            Params::Smoothness | Params::ZoomLimit | Params::HorizonLockAmount | Params::HorizonLockRoll |
                            Params::AdditionalPitch | Params::AdditionalYaw | Params::RecalculateKeyframes => {
                                v.invalidate_blocking_smoothing();
                                v.invalidate_blocking_zooming();
                            },
                            //Params::PositionX | Params::PositionY |
                            Params::LensCorrectionStrength | Params::Rotation => {
                                v.invalidate_blocking_zooming();
                            },
                            _ => { }
                        }
                        v.invalidate_blocking_undistortion();
                        match param {
                            Params::VideoSpeed | Params::UseGyroflowsKeyframes | Params::RecalculateKeyframes => {
                                let inverse = !(use_gyroflows_keyframes && v.keyframes.read().is_keyframed_internally(&KeyframeType::VideoSpeed));
                                v.params.write().calculate_ramped_timestamps(&v.keyframes.read(), inverse, inverse);
                            },
                            _ => { }
                        }
                    }
                },
                _ => { }
            }
            if param == Params::ToggleOverview {
                let on = params.get_bool(Params::ToggleOverview)?;
                for (_, v) in self.managers.iter_mut() {
                    v.set_fov_overview(on);
                    v.invalidate_blocking_undistortion();
                }
            }
            if param == Params::Interpolation {
                self.managers.clear();
                manager_cache.lock().clear();
            }
            if let Some((_, stab)) = self.managers.peek_lru() {
                translation::update_ui(params, Some(stab));
            }
        }

        Ok(())
    }
}

pub fn hash_string(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

// --- plugins-ignore-project-trim ---
// In an NLE the host timeline governs which part of the clip is rendered; a trim
// imported from a `.gyroflow` project must not leak into the stabilization state:
// adaptive zoom substitutes max_fov for every out-of-trim frame (core
// fov_iterative "range fix") while rotation + lens correction still warp those
// frames, which renders as irregular black borders. `trim_range_only` smoothing
// is trim-dependent too. Every `import_gyroflow_data` call site in `stab_manager`
// must call this right after a successful import.

/// Returns true when `GYROFLOW_PLUGIN_KEEP_PROJECT_TRIM` requests the old
/// (trim-honoring) behavior. Accepts `1|true|yes|on`, case-insensitive.
fn keep_project_trim_requested(env_value: Option<&str>) -> bool {
    match env_value {
        Some(v) => {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes" || v == "on"
        }
        None => false,
    }
}

/// Clears trim ranges that `import_gyroflow_data` restored from the project.
/// Returns the cleared ranges in master-media seconds (sorted, invalid pairs
/// dropped; empty = nothing was cleared) so the caller can keep them as the
/// initial host-trim window (`original_project_trim_ranges`) — the app-side
/// trim then drives the window when the host reports no sub-range of its own.
/// Multi-range projects are returned in full: since out-of-window passthrough,
/// frames in the holes between ranges render as the untouched source instead
/// of the max-fov substitute, so honoring holes is safe (the old envelope
/// collapse existed only because of the black-border mechanism).
/// When a non-empty trim is cleared, the fov curve computed during the blocking
/// import is already poisoned by the trim, so this triggers the same explicit
/// invalidate + blocking recompute pair the post-mutation path uses.
pub fn clear_imported_project_trim(stab: &StabilizationManager) -> Vec<(f64, f64)> {
    clear_imported_project_trim_impl(
        stab,
        std::env::var("GYROFLOW_PLUGIN_KEEP_PROJECT_TRIM").ok().as_deref(),
    )
}

fn clear_imported_project_trim_impl(stab: &StabilizationManager, keep_env: Option<&str>) -> Vec<(f64, f64)> {
    let ranges_s = {
        let params = stab.params.read();
        if params.trim_ranges.is_empty() || !(params.duration_ms > 0.0) {
            Vec::new()
        } else {
            let mut v: Vec<(f64, f64)> = params.trim_ranges.iter()
                .filter(|r| r.1 > r.0)
                .map(|r| (r.0 * params.duration_ms / 1000.0, r.1 * params.duration_ms / 1000.0))
                .collect();
            v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            v
        }
    };
    let ranges = stab.params.read().trim_ranges.len();
    if ranges == 0 {
        return Vec::new();
    }
    if keep_project_trim_requested(keep_env) {
        log::info!("GYROFLOW_PLUGIN_KEEP_PROJECT_TRIM set — keeping {ranges} project trim range(s)");
        return Vec::new();
    }
    stab.set_trim_ranges(Vec::new());
    log::info!("cleared {ranges} project trim range(s) on import — NLE host timeline governs the render range");
    stab.invalidate_smoothing();
    stab.recompute_blocking();
    ranges_s
}

// --- plugins-host-timeline-trim ---
// The stabilization window (adaptive zoom + trim_range_only smoothing) follows
// the host timeline clip's actual in/out bounds: AE layer in/out, Premiere clip
// bounds (Media_InPoint/OutPoint + Media_ContentStart), Resolve item source
// bounds via fuscript. The window can only ever originate from the host — the
// project's export trim stays cleared by `clear_imported_project_trim` above.
// Every acquisition failure degrades to "no window" (whole clip, pre-change
// behavior); a window can never be smaller than the range the host renders
// thanks to `widen_host_trim_for_render`.

/// Pure gate for the host-derived trim feature. On by default;
/// `GYROFLOW_PLUGIN_HOST_TRIM` set to `0|off|false|no` (case-insensitive)
/// disables it. An active `GYROFLOW_PLUGIN_KEEP_PROJECT_TRIM` forces it off
/// regardless — that diagnostic env must reproduce the pre-July
/// (project-trim-honoring) behavior end-to-end, and a host-derived overwrite
/// of the deliberately-kept project trim would defeat it.
fn host_timeline_trim_enabled_impl(host_env: Option<&str>, keep_env: Option<&str>) -> bool {
    if keep_project_trim_requested(keep_env) {
        return false;
    }
    match host_env {
        Some(v) => {
            let v = v.trim().to_ascii_lowercase();
            !matches!(v.as_str(), "0" | "off" | "false" | "no")
        }
        None => true,
    }
}

pub fn host_timeline_trim_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = host_timeline_trim_enabled_impl(
            std::env::var("GYROFLOW_PLUGIN_HOST_TRIM").ok().as_deref(),
            std::env::var("GYROFLOW_PLUGIN_KEEP_PROJECT_TRIM").ok().as_deref(),
        );
        log::info!("host timeline trim resolved: enabled={enabled}");
        enabled
    })
}

/// Applies a host-derived stabilization window (seconds within the master
/// media; one or more ranges — a multi-range project trim is applied in full,
/// matching the app's own zoom/smoothing semantics) to the manager. Mirrors
/// the diff-check the AE path has always used: a no-op unless the ranges
/// actually changed at ms granularity, so calling this on every render is
/// free. An empty slice leaves the manager untouched (host bounds unknown —
/// whole-clip window, pre-change behavior). Returns true when the window
/// changed and smoothing was invalidated (the blocking recompute then runs
/// inside the next `process_pixels`).
pub fn apply_host_timeline_trim(stab: &StabilizationManager, ranges_s: &[(f64, f64)]) -> bool {
    if !host_timeline_trim_enabled() {
        return false;
    }
    if ranges_s.is_empty() {
        return false;
    }
    let duration_ms = stab.params.read().duration_ms;
    if !(duration_ms > 0.0) {
        return false;
    }
    let mut norm: Vec<(f64, f64)> = ranges_s.iter()
        .map(|&(a_s, b_s)| (((a_s * 1000.0) / duration_ms).clamp(0.0, 1.0), ((b_s * 1000.0) / duration_ms).clamp(0.0, 1.0)))
        .filter(|&(a, b)| b > a)
        .collect();
    if norm.is_empty() {
        return false;
    }
    norm.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal));
    let old = stab.trim_ranges();
    let old_effective: &[(f64, f64)] = if old.is_empty() { &[(0.0, 1.0)] } else { &old };
    let to_ms = |r: &[(f64, f64)]| -> Vec<(i64, i64)> {
        r.iter().map(|&(a, b)| ((a * duration_ms).round() as i64, (b * duration_ms).round() as i64)).collect()
    };
    if to_ms(old_effective) == to_ms(&norm) {
        return false;
    }
    log::info!("host timeline trim changed: {:?}ms -> {:?}ms", to_ms(old_effective), to_ms(&norm));
    stab.set_trim_ranges(norm);
    stab.invalidate_blocking_smoothing();
    true
}

/// Out-of-window render guard: a source timestamp outside the current
/// non-empty window means the window is stale (e.g. the user re-trimmed the
/// clip on the host timeline without reloading). Widen the window to include
/// the timestamp and invalidate smoothing BEFORE the frame renders — a frame
/// must never render while excluded from the stabilization window (that is
/// exactly the black-border mechanism `plugins-ignore-project-trim` removed).
/// The window can only grow, so the failure direction is always "less trim
/// effect", never black borders. Returns true when it widened.
pub fn widen_host_trim_for_render(stab: &StabilizationManager, timestamp_us: i64) -> bool {
    // Same gate as apply: with host trim disabled (or KEEP_PROJECT_TRIM active)
    // no window originates from the host, and a deliberately-kept project trim
    // must keep its pre-July behavior byte-equivalently — "healing" it here
    // would defeat that diagnostic.
    if !host_timeline_trim_enabled() {
        return false;
    }
    let (duration_ms, fps) = {
        let params = stab.params.read();
        (params.duration_ms, params.fps)
    };
    if !(duration_ms > 0.0) {
        return false;
    }
    let ranges = stab.trim_ranges();
    if ranges.is_empty() {
        return false;
    }
    let t = (timestamp_us as f64 / 1000.0) / duration_ms;
    // Half-frame slack: timestamps are frame-rounded while the window came from
    // host time values, so exact boundary frames must not count as "outside".
    let slack = if fps > 0.0 { (500.0 / fps) / duration_ms } else { 0.0 };
    if ranges.iter().any(|&(a, b)| t >= a - slack && t <= b + slack) {
        return false;
    }
    if ranges.len() > 1 {
        // Multi-range window: a stabilized render outside every range only
        // happens on the exceptional fallback path (the passthrough copy was
        // unavailable). Collapse to the whole clip — the invariant (a frame is
        // never stabilized while excluded) outweighs zoom tightness here, and
        // per-range edge-extension is undefined for holes.
        log::warn!(
            "host trim widened: render at {:.1}ms fell outside all {} ranges — collapsing the window to the whole clip",
            timestamp_us as f64 / 1000.0, ranges.len()
        );
        stab.set_trim_ranges(vec![(0.0, 1.0)]);
        stab.invalidate_blocking_smoothing();
        return true;
    }
    let (a, b) = ranges[0];
    // Extend to the CLIP EDGE in the violated direction, not just to the
    // timestamp: sequential playback past the window end would otherwise land
    // one frame outside on every frame — one blocking recompute per frame, a
    // slideshow. Edge-extension caps the cost at one recompute per direction.
    let new_a = if t < a - slack { 0.0 } else { a };
    let new_b = if t > b + slack { 1.0 } else { b };
    log::warn!(
        "host trim widened: render at {:.1}ms fell outside the window [{:.1}, {:.1}]ms — widening to [{:.1}, {:.1}]ms",
        timestamp_us as f64 / 1000.0, a * duration_ms, b * duration_ms, new_a * duration_ms, new_b * duration_ms
    );
    stab.set_trim_ranges(vec![(new_a, new_b)]);
    stab.invalidate_blocking_smoothing();
    true
}

/// Parses the per-node persisted host-trim field (`"<start_s>:<end_s>"`,
/// seconds). Empty or malformed input yields `None`.
pub fn parse_host_trim_field(s: &str) -> Option<(f64, f64)> {
    let mut it = s.trim().split(':');
    let a = it.next()?.parse::<f64>().ok()?;
    let b = it.next()?.parse::<f64>().ok()?;
    if it.next().is_some() || !(b > a) || !a.is_finite() || !b.is_finite() || a < 0.0 {
        return None;
    }
    Some((a, b))
}

impl std::str::FromStr for Params {
    type Err = serde_json::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(&format!("\"{}\"", s))
    }
}
impl ToString for Params {
    fn to_string(&self) -> String {
        format!("{:?}", self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    mod project_compat;

    // --- imported project trim isolation (plugins-ignore-project-trim) ---

    // Minimal project JSON restoring a trim via the (deprecated) normalized
    // `trim_ranges` field — it needs no duration to round-trip, which keeps the
    // fixture free of video metadata.
    fn import_minimal_project(trim: Option<&str>) -> StabilizationManager {
        let stab = StabilizationManager::default();
        let trim_field = trim.map(|t| format!("\"trim_ranges\": {t},")).unwrap_or_default();
        let json = format!("{{ \"version\": 2, \"videofile\": \"\", {trim_field} \"stabilization\": {{}} }}");
        let mut is_preset = false;
        stab.import_gyroflow_data(json.as_bytes(), true, None, |_| (), Arc::new(AtomicBool::new(false)), &mut is_preset, true)
            .expect("minimal project import");
        stab
    }

    #[test]
    fn imported_trim_is_cleared_and_counted() {
        let stab = import_minimal_project(Some("[[0.2, 0.5]]"));
        assert_eq!(stab.params.read().trim_ranges, vec![(0.2, 0.5)], "import must restore the trim first");
        // The minimal fixture carries no video metadata (duration 0), so the
        // cleared window cannot be expressed in seconds — no fallback ranges.
        assert!(clear_imported_project_trim_impl(&stab, None).is_empty());
        assert!(stab.params.read().trim_ranges.is_empty());
    }

    // plugins-host-timeline-trim: the cleared trim's envelope (seconds) is
    // returned so the caller can keep it as the project-trim fallback window.
    #[test]
    fn cleared_trim_ranges_are_returned_in_seconds() {
        let stab = import_minimal_project(Some("[[0.4, 0.5], [0.2, 0.3]]"));
        stab.params.write().duration_ms = 10_000.0;
        let ranges = clear_imported_project_trim_impl(&stab, None);
        // Full multi-range list, sorted — NOT the envelope (holes are honored
        // since out-of-window passthrough removed the black-border mechanism).
        assert_eq!(ranges.len(), 2, "{ranges:?}");
        assert!((ranges[0].0 - 2.0).abs() < 1e-9 && (ranges[0].1 - 3.0).abs() < 1e-9, "{ranges:?}");
        assert!((ranges[1].0 - 4.0).abs() < 1e-9 && (ranges[1].1 - 5.0).abs() < 1e-9, "{ranges:?}");
        assert!(stab.params.read().trim_ranges.is_empty(), "the window itself is still cleared");
    }

    #[test]
    fn project_without_trim_is_a_noop() {
        let stab = import_minimal_project(None);
        assert!(stab.params.read().trim_ranges.is_empty());
        assert!(clear_imported_project_trim_impl(&stab, None).is_empty());
    }

    #[test]
    fn keep_env_retains_trim() {
        let stab = import_minimal_project(Some("[[0.2, 0.5]]"));
        assert!(clear_imported_project_trim_impl(&stab, Some("1")).is_empty());
        assert_eq!(stab.params.read().trim_ranges, vec![(0.2, 0.5)]);
        // Gate parsing: accepted spellings vs. everything else.
        for v in ["1", "true", "TRUE", "yes", "on", " On "] {
            assert!(keep_project_trim_requested(Some(v)), "{v:?} must enable the gate");
        }
        for v in ["0", "off", "false", "", "no"] {
            assert!(!keep_project_trim_requested(Some(v)), "{v:?} must not enable the gate");
        }
        assert!(!keep_project_trim_requested(None));
    }

    // --- host timeline trim (plugins-host-timeline-trim) ---

    fn stab_with_duration(ms: f64) -> StabilizationManager {
        let stab = StabilizationManager::default();
        {
            let mut params = stab.params.write();
            params.duration_ms = ms;
            params.fps = 25.0;
        }
        stab
    }

    #[test]
    fn host_trim_gate_parsing_and_keep_precedence() {
        assert!(host_timeline_trim_enabled_impl(None, None));
        for v in ["0", "off", "FALSE", " no "] {
            assert!(!host_timeline_trim_enabled_impl(Some(v), None), "{v:?} must disable the gate");
        }
        for v in ["1", "on", "yes", "anything"] {
            assert!(host_timeline_trim_enabled_impl(Some(v), None), "{v:?} must keep the gate enabled");
        }
        // An active KEEP_PROJECT_TRIM wins regardless of the host-trim env: the
        // diagnostic escape hatch must reproduce pre-July behavior end-to-end.
        assert!(!host_timeline_trim_enabled_impl(None, Some("1")));
        assert!(!host_timeline_trim_enabled_impl(Some("1"), Some("yes")));
        // An inactive keep-gate does not disable anything.
        assert!(host_timeline_trim_enabled_impl(Some("1"), Some("0")));
    }

    #[test]
    fn apply_host_trim_sets_normalized_window_once() {
        let stab = stab_with_duration(10_000.0);
        assert!(apply_host_timeline_trim(&stab, &[(2.0, 5.0)]));
        assert_eq!(stab.params.read().trim_ranges, vec![(0.2, 0.5)]);
        // Unchanged range: per-render calls are free.
        assert!(!apply_host_timeline_trim(&stab, &[(2.0, 5.0)]));
        // Unknown bounds leave the window untouched (not a reset).
        assert!(!apply_host_timeline_trim(&stab, &[]));
        assert_eq!(stab.params.read().trim_ranges, vec![(0.2, 0.5)]);
        // Degenerate input is rejected.
        assert!(!apply_host_timeline_trim(&stab, &[(5.0, 2.0)]));
    }

    #[test]
    fn apply_host_trim_applies_multi_range_in_full() {
        let stab = stab_with_duration(10_000.0);
        // Unsorted input is sorted; holes are preserved (NOT enveloped).
        assert!(apply_host_timeline_trim(&stab, &[(6.0, 8.0), (2.0, 3.0)]));
        assert_eq!(stab.params.read().trim_ranges, vec![(0.2, 0.3), (0.6, 0.8)]);
        // Same list again: free.
        assert!(!apply_host_timeline_trim(&stab, &[(2.0, 3.0), (6.0, 8.0)]));
    }

    #[test]
    fn apply_host_trim_full_range_clears_the_window() {
        let stab = stab_with_duration(10_000.0);
        assert!(apply_host_timeline_trim(&stab, &[(2.0, 5.0)]));
        // AE/Premiere pass the full clip when the host reports no bounds — core
        // normalizes (0.0, 1.0) to an empty range (whole-clip window).
        assert!(apply_host_timeline_trim(&stab, &[(0.0, 10.0)]));
        assert!(stab.params.read().trim_ranges.is_empty());
    }

    #[test]
    fn widen_guard_extends_a_stale_window() {
        let stab = stab_with_duration(10_000.0);
        assert!(apply_host_timeline_trim(&stab, &[(2.0, 5.0)]));
        // In-window and boundary (half-frame slack @25fps = 20ms) timestamps: no-op.
        assert!(!widen_host_trim_for_render(&stab, 3_000_000));
        assert!(!widen_host_trim_for_render(&stab, 5_010_000));
        // Outside: the window extends to the CLIP EDGE in the violated
        // direction (one recompute per direction, no per-frame storm during
        // sequential playback past the boundary), and never shrinks.
        assert!(widen_host_trim_for_render(&stab, 8_000_000));
        let r = stab.params.read().trim_ranges.clone();
        assert_eq!(r.len(), 1);
        assert!((r[0].0 - 0.2).abs() < 1e-9, "start must not move: {r:?}");
        assert!((r[0].1 - 1.0).abs() < 1e-9, "end must extend to the clip edge: {r:?}");
        // A later frame in the already-extended direction is a no-op.
        assert!(!widen_host_trim_for_render(&stab, 9_000_000));
        // Whole-clip window (empty ranges): nothing to widen.
        let stab2 = stab_with_duration(10_000.0);
        assert!(!widen_host_trim_for_render(&stab2, 8_000_000));
    }

    #[test]
    fn widen_guard_multi_range_collapses_to_whole_clip() {
        let stab = stab_with_duration(10_000.0);
        assert!(apply_host_timeline_trim(&stab, &[(2.0, 3.0), (6.0, 8.0)]));
        // Inside either range (or its slack): no-op.
        assert!(!widen_host_trim_for_render(&stab, 2_500_000));
        assert!(!widen_host_trim_for_render(&stab, 7_000_000));
        assert!(!widen_host_trim_for_render(&stab, 3_010_000));
        // In a hole (only reachable when the passthrough copy failed): the
        // whole-clip collapse keeps the never-stabilize-excluded invariant.
        // Core normalizes the (0,1) full range to empty (= whole-clip window),
        // which also makes any further widen call a no-op.
        assert!(widen_host_trim_for_render(&stab, 4_500_000));
        assert!(stab.params.read().trim_ranges.is_empty());
        assert!(!widen_host_trim_for_render(&stab, 4_500_000));
    }

    #[test]
    fn host_trim_field_round_trip() {
        assert_eq!(parse_host_trim_field("2.000000:5.000000"), Some((2.0, 5.0)));
        assert_eq!(parse_host_trim_field(" 0:1.5 "), Some((0.0, 1.5)));
        for bad in ["", "x", "5:2", "2:2", "-1:5", "1:2:3", "nan:5"] {
            assert_eq!(parse_host_trim_field(bad), None, "{bad:?} must not parse");
        }
    }

    // --- host media pre-rotation inference (adobe-media-rotation-compensation) ---

    // FX3 portrait case (A004): raw=90 container (display 270), host hands a transposed buffer
    // -> compensate in the RAW direction (design D8 sign calibration): (360-270)%360 = 90.
    #[test]
    fn prerotation_metadata_90_transposed_buffer_compensates() {
        assert_eq!(infer_host_media_prerotation(Some(90), (3840, 2160), 270.0, (2160, 3840)), Some(90.0));
    }

    // Proxy resolution: quarter-res buffer keeps the transposed aspect -> same verdict.
    #[test]
    fn prerotation_proxy_buffer_keeps_verdict() {
        assert_eq!(infer_host_media_prerotation(Some(90), (3840, 2160), 270.0, (540, 960)), Some(90.0));
    }

    // No rotation metadata: the host never pre-rotates -> never compensate, regardless of buffer.
    #[test]
    fn prerotation_no_metadata_never_compensates() {
        assert_eq!(infer_host_media_prerotation(Some(0), (3840, 2160), 0.0, (3840, 2160)), None);
        assert_eq!(infer_host_media_prerotation(Some(0), (3840, 2160), 270.0, (2160, 3840)), None);
    }

    // Metadata present but the buffer arrives at source aspect (host did not pre-rotate):
    // fall back to the pre-change behavior (pipeline rotates via video_rotation).
    #[test]
    fn prerotation_metadata_but_unrotated_buffer_no_compensation() {
        assert_eq!(infer_host_media_prerotation(Some(90), (3840, 2160), 270.0, (3840, 2160)), None);
        assert_eq!(infer_host_media_prerotation(Some(90), (3840, 2160), 270.0, (1920, 1080)), None);
    }

    // Degraded mode (source unreadable, container rotation unknown): transposed buffer + sideways
    // project rotation -> compensate with the raw-direction inverse of video_rotation
    // (C6505 device calibration: vr=90 project rendered 180°-flipped until fed 270).
    #[test]
    fn prerotation_degraded_mode_uses_parity_and_project_rotation() {
        assert_eq!(infer_host_media_prerotation(None, (3840, 2160), 270.0, (2160, 3840)), Some(90.0));
        assert_eq!(infer_host_media_prerotation(None, (3840, 2160), 90.0, (1080, 1920)), Some(270.0));
        assert_eq!(infer_host_media_prerotation(None, (3840, 2160), 0.0, (2160, 3840)), None);
        assert_eq!(infer_host_media_prerotation(None, (3840, 2160), 180.0, (2160, 3840)), None);
        assert_eq!(infer_host_media_prerotation(None, (3840, 2160), 270.0, (3840, 2160)), None);
    }

    // Squarish source: no transposition signal -> trust the metadata (D7).
    #[test]
    fn prerotation_squarish_source_trusts_metadata() {
        assert_eq!(infer_host_media_prerotation(Some(90), (2160, 2160), 270.0, (2160, 2160)), Some(90.0));
        assert_eq!(infer_host_media_prerotation(None, (2160, 2160), 270.0, (2160, 2160)), None);
    }

    // 180: no size signal either way -> trust the metadata (D7).
    #[test]
    fn prerotation_180_trusts_metadata() {
        assert_eq!(infer_host_media_prerotation(Some(180), (3840, 2160), 180.0, (3840, 2160)), Some(180.0));
    }

    // Degenerate sizes must not divide by zero or guess.
    #[test]
    fn prerotation_degenerate_sizes_are_none() {
        assert_eq!(infer_host_media_prerotation(Some(90), (0, 0), 270.0, (2160, 3840)), None);
        assert_eq!(infer_host_media_prerotation(Some(90), (3840, 2160), 270.0, (0, 0)), None);
    }

    // --- .gyroflow build-failure throttle (adobe-media-rotation-compensation, §11.7 extension) ---

    // record -> hit within TTL; clear -> miss. Unique keys keep parallel tests independent
    // (NOT_FOUND_CACHE is process-global).
    #[test]
    fn gyroflow_failure_throttle_records_and_clears() {
        let path = "Z:\\__nonexistent__\\throttle_test_a.gyroflow";
        assert_eq!(check_not_found_cache(path), None);
        record_not_found(path, "cannot read project file: boom".into());
        assert_eq!(check_not_found_cache(path).as_deref(), Some("cannot read project file: boom"));
        clear_not_found(path);
        assert_eq!(check_not_found_cache(path), None);
    }

    // A successful rebuild for one path must not clear another path's record.
    #[test]
    fn gyroflow_failure_throttle_is_per_path() {
        let bad = "Z:\\__nonexistent__\\throttle_test_b_bad.gyroflow";
        let good = "Z:\\__nonexistent__\\throttle_test_b_good.gyroflow";
        record_not_found(bad, "broken".into());
        clear_not_found(good);
        assert_eq!(check_not_found_cache(bad).as_deref(), Some("broken"));
        clear_not_found(bad);
    }

    // --- image-sequence project resolution (plugin-image-sequence-project-match) ---

    // Unique temp dir without a tempfile dev-dependency.
    fn seq_tmp() -> std::path::PathBuf {
        use std::sync::atomic::{ AtomicU64, Ordering };
        static N: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "gfp_seqtest_{}_{}_{}",
            std::process::id(),
            nanos,
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn touch(p: &std::path::Path) { std::fs::write(p, b"{}").unwrap(); }
    fn proj_for(dir: &std::path::Path, frame: &str) -> Option<String> {
        GyroflowPluginBase::get_project_path(&dir.join(frame).to_string_lossy())
    }
    fn expect_file(dir: &std::path::Path, name: &str) -> String {
        dir.join(name).to_string_lossy().to_string()
    }

    // Pure derivation (no filesystem): split_trailing_digits.
    #[test]
    fn split_trailing_digits_extracts_prefix_and_run() {
        assert_eq!(split_trailing_digits("A001_000001"), Some(("A001_", "000001")));
        assert_eq!(split_trailing_digits("000123"), Some(("", "000123")));
        assert_eq!(split_trailing_digits("clip"), None);
        assert_eq!(split_trailing_digits("A001_"), None);
    }

    // Pure derivation (no filesystem): image_sequence_project_filename + ext gate.
    #[test]
    fn pattern_filename_derivation_and_ext_gate() {
        // Pad width follows the digit count, not the frame value (D4).
        assert_eq!(image_sequence_project_filename("x/A001_000137.dng").as_deref(), Some("A001_%06d.gyroflow"));
        // All-digit name → empty prefix.
        assert_eq!(image_sequence_project_filename("x/000123.DNG").as_deref(), Some("%06d.gyroflow"));
        // Case-insensitive extension.
        assert_eq!(image_sequence_project_filename("x/frame_12.JPG").as_deref(), Some("frame_%02d.gyroflow"));
        // `.jpeg` is NOT in the app's fold set → no candidate.
        assert_eq!(image_sequence_project_filename("x/frame_12.jpeg"), None);
        // Ordinary video extension → no candidate.
        assert_eq!(image_sequence_project_filename("x/shot_0001.mp4"), None);
        // No trailing digits → no candidate.
        assert_eq!(image_sequence_project_filename("x/clip.dng"), None);
        // A stem ending in digits is folded even when short — matches the app's split rule
        // (`A001` -> prefix `A`, 3 digits), so a real `A001…A005` run would pattern to `A%03d`.
        assert_eq!(image_sequence_project_filename("x/A001.dng").as_deref(), Some("A%03d.gyroflow"));
    }

    // 3.1 First-frame DNG resolves to the pattern project.
    #[test]
    fn first_frame_dng_resolves_pattern_project() {
        let dir = seq_tmp();
        touch(&dir.join("A001_%06d.gyroflow"));
        assert_eq!(proj_for(&dir, "A001_000001.dng"), Some(expect_file(&dir, "A001_%06d.gyroflow")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.2 Exact same-stem project wins over the pattern project.
    #[test]
    fn exact_stem_wins_over_pattern() {
        let dir = seq_tmp();
        touch(&dir.join("A001_000001.gyroflow"));
        touch(&dir.join("A001_%06d.gyroflow"));
        assert_eq!(proj_for(&dir, "A001_000001.dng"), Some(expect_file(&dir, "A001_000001.gyroflow")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.3 A non-first frame resolves to the same pattern project.
    #[test]
    fn non_first_frame_resolves_same_pattern() {
        let dir = seq_tmp();
        touch(&dir.join("A001_%06d.gyroflow"));
        assert_eq!(proj_for(&dir, "A001_000137.dng"), Some(expect_file(&dir, "A001_%06d.gyroflow")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.4 All-digit stem.
    #[test]
    fn all_digit_stem_resolves_pattern() {
        let dir = seq_tmp();
        touch(&dir.join("%06d.gyroflow"));
        assert_eq!(proj_for(&dir, "000123.dng"), Some(expect_file(&dir, "%06d.gyroflow")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.5 Ordinary single-file video resolves to its same-stem project (unchanged).
    #[test]
    fn ordinary_video_resolves_same_stem() {
        let dir = seq_tmp();
        touch(&dir.join("clip.gyroflow"));
        assert_eq!(proj_for(&dir, "clip.mp4"), Some(expect_file(&dir, "clip.gyroflow")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.6 Digit-suffixed non-sequence video is not reverse-derived: a stray
    // `shot_%04d.gyroflow` must NOT be matched for a `.mp4` clip.
    #[test]
    fn digit_suffixed_mp4_not_reverse_derived() {
        let dir = seq_tmp();
        touch(&dir.join("shot_%04d.gyroflow"));
        assert_eq!(proj_for(&dir, "shot_0001.mp4"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.7 Existing starts_with fallback preserved (append-suffix legacy name).
    #[test]
    fn starts_with_fallback_preserved() {
        let dir = seq_tmp();
        touch(&dir.join("clip_stabilized.gyroflow"));
        assert_eq!(proj_for(&dir, "clip.mp4"), Some(expect_file(&dir, "clip_stabilized.gyroflow")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3.8 No candidate exists → None.
    #[test]
    fn no_candidate_returns_none() {
        let dir = seq_tmp();
        assert_eq!(proj_for(&dir, "A001_000001.dng"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default, Clone)]
    struct TestParams {
        strings: BTreeMap<Params, String>,
        bools: BTreeMap<Params, bool>,
        f64s: BTreeMap<Params, f64>,
        i32s: BTreeMap<Params, i32>,
        visible: BTreeMap<Params, bool>,
        enabled: BTreeMap<Params, bool>,
        value_writes: Vec<Params>,
        enabled_writes: Vec<Params>,
        label_writes: Vec<Params>,
    }

    impl GyroflowPluginParams for TestParams {
        fn set_visible(&mut self, param: Params, visible: bool) -> PluginResult<()> { self.visible.insert(param, visible); Ok(()) }
        fn set_enabled(&mut self, param: Params, enabled: bool) -> PluginResult<()> { self.enabled.insert(param, enabled); self.enabled_writes.push(param); Ok(()) }
        fn set_label(&mut self, param: Params, _label: &str) -> PluginResult<()> { self.label_writes.push(param); Ok(()) }
        fn set_hint(&mut self, _param: Params, _hint: &str) -> PluginResult<()> { Ok(()) }

        fn set_f64(&mut self, param: Params, value: f64) -> PluginResult<()> {
            self.value_writes.push(param);
            self.f64s.insert(param, value);
            Ok(())
        }
        fn get_f64(&self, param: Params) -> PluginResult<f64> {
            Ok(*self.f64s.get(&param).unwrap_or(&0.0))
        }
        fn get_f64_at_time(&self, param: Params, _time: TimeType) -> PluginResult<f64> {
            self.get_f64(param)
        }
        fn set_bool(&mut self, param: Params, value: bool) -> PluginResult<()> {
            self.value_writes.push(param);
            self.bools.insert(param, value);
            Ok(())
        }
        fn get_bool(&self, param: Params) -> PluginResult<bool> {
            Ok(*self.bools.get(&param).unwrap_or(&false))
        }
        fn get_bool_at_time(&self, param: Params, _time: TimeType) -> PluginResult<bool> {
            self.get_bool(param)
        }
        fn set_string(&mut self, param: Params, value: &str) -> PluginResult<()> {
            self.value_writes.push(param);
            self.strings.insert(param, value.to_owned());
            Ok(())
        }
        fn get_string(&self, param: Params) -> PluginResult<String> {
            Ok(self.strings.get(&param).cloned().unwrap_or_default())
        }
        fn set_i32(&mut self, param: Params, value: i32) -> PluginResult<()> {
            self.value_writes.push(param);
            self.i32s.insert(param, value);
            Ok(())
        }
        fn get_i32(&self, param: Params) -> PluginResult<i32> {
            Ok(*self.i32s.get(&param).unwrap_or(&0))
        }

        fn is_keyframed(&self, _param: Params) -> bool { false }
        fn get_keyframes(&self, _param: Params) -> Vec<(TimeType, f64)> { Vec::new() }
        fn clear_keyframes(&mut self, _param: Params) -> PluginResult<()> { Ok(()) }
        fn set_f64_at_time(&mut self, param: Params, _time: TimeType, value: f64) -> PluginResult<()> {
            self.set_f64(param, value)
        }
    }

    fn cache_with_instance_manager(instance: &mut GyroflowPluginBaseInstance) -> ManagerCache {
        let cache = Mutex::new(LruCache::new(std::num::NonZeroUsize::new(1).unwrap()));
        let stab = Arc::new(StabilizationManager::default());
        instance.managers.put("cached".to_owned(), stab.clone());
        cache.lock().put("cached".to_owned(), LoadedManager::from_unadapted_test_manager(stab));
        cache
    }

    #[test]
    fn fresh_instance_initialization_enables_project_value_reload() {
        let mut instance = GyroflowPluginBaseInstance {
            reload_values_from_project: false,
            ever_changed: false,
            ..Default::default()
        };
        let mut instance_id = String::new();

        instance.initialize_instance_id(&mut instance_id);

        assert!(!instance_id.is_empty());
        assert!(instance.ever_changed);
        assert!(instance.reload_values_from_project);
    }

    fn translation_control_fixture() -> StabilizationManager {
        let manager = StabilizationManager::default();
        manager.set_translation_stabilization_enabled(true);
        manager.set_translation_reference(0.7);
        manager.set_translation_smoothness(2.5);
        manager.set_translation_along_axis(false);
        manager.gyro.write().optical_translation = Some(gyroflow_core::gyro_source::OpticalTranslation::new(
            Vec::new(), manager.optical_ui.read().translation_settings));
        manager
    }

    fn assert_translation_switch_only(params: &TestParams) {
        assert!(params.visible[&Params::TranslationEnabled]);
        assert!(translation::CONTROLS[1..].iter().all(|p| !params.visible[p]));
    }

    #[test]
    fn translation_controls_require_results_and_hide_after_project_switch() {
        let without = StabilizationManager::default();
        without.set_translation_stabilization_enabled(true);
        let mut params = TestParams::default();
        translation::load(&mut params, &without, true).unwrap();
        assert!(!params.get_bool(Params::TranslationInitialized).unwrap());
        assert!(!translation::apply(&params, &without).unwrap());
        let with = translation_control_fixture();
        translation::load(&mut params, &with, true).unwrap();
        translation::update_ui(&mut params, Some(&with));
        assert_translation_switch_only(&params);
        translation::update_ui(&mut params, Some(&without));
        assert!(translation::CONTROLS.iter().all(|p| !params.visible[p]));
    }

    #[test]
    fn ignored_sdk_logs_skip_formatting_and_file_initialization() {
        use log::Log as _;
        struct NotFormatted;
        impl std::fmt::Display for NotFormatted {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                panic!("ignored diagnostic record was formatted");
            }
        }
        let logger = PluginFileLogger::new();
        for target in ["ofx::property", "wgpu_core::command", "naga::valid"] {
            let metadata = log::Metadata::builder().target(target).level(log::Level::Debug).build();
            assert!(!logger.enabled(&metadata));
            logger.log(&log::Record::builder().target(target).level(log::Level::Debug)
                .args(format_args!("{}", NotFormatted)).build());
        }
        assert!(!logger.open_attempted.load(std::sync::atomic::Ordering::Acquire));
        assert!(logger.inner.read().is_none());
        assert!(logger.enabled(&log::Metadata::builder().target("gyroflow_ofx::gyroflow").level(log::Level::Warn).build()));
        assert!(logger.enabled(&log::Metadata::builder().target("ofx::property").level(log::Level::Warn).build()));
    }

    #[test]
    fn smoothness_edits_invalidate_without_overwriting_sync_status() {
        use std::sync::atomic::Ordering::SeqCst;
        let manager = Arc::new(StabilizationManager::default());
        let mut instance = GyroflowPluginBaseInstance { ever_changed: true, num_frames: 60, fps: 30.0, ..Default::default() };
        instance.managers.put("local".into(), manager.clone());
        let cache = Mutex::new(LruCache::new(std::num::NonZeroUsize::new(8).unwrap()));
        let mut params = TestParams::default();
        params.strings.insert(Params::Status, "not synchronized".into());
        params.f64s.insert(Params::Smoothness, 35.8);
        instance.param_changed(&mut params, &cache, Params::Smoothness, true).unwrap();
        assert_eq!(params.get_string(Params::Status).unwrap(), "not synchronized");
        assert!(!params.value_writes.contains(&Params::Status));
        assert!(manager.smoothing_invalidated.load(SeqCst));
        assert!(manager.zooming_invalidated.load(SeqCst));
        assert!(manager.undistortion_invalidated.load(SeqCst));
        let cached = instance.keyframable_params.read();
        let value = cached.cached_keyframes.value_at_video_timestamp(&KeyframeType::SmoothingParamSmoothness, 0.0).unwrap();
        assert!((value - 0.358).abs() < 1e-12);
    }

    #[test]
    fn translation_controls_first_edit_preserves_visibility_without_mutating_shared_manager() {
        let shared = Arc::new(translation_control_fixture());
        let before = *shared.optical_ui.read();
        let mut instance = GyroflowPluginBaseInstance { reload_values_from_project: false, ..Default::default() };
        let cache = Mutex::new(LruCache::new(std::num::NonZeroUsize::new(8).unwrap()));
        instance.managers.put("shared".into(), shared.clone());
        cache.lock().put("shared".into(), LoadedManager::from_unadapted_test_manager(shared.clone()));
        let mut params = TestParams::default();
        params.set_string(Params::ProjectPath, "translation.gyroflow").unwrap();
        params.set_string(Params::InstanceId, "shared").unwrap();
        translation::load(&mut params, &shared, true).unwrap();
        translation::update_ui(&mut params, Some(&shared));

        params.set_bool(Params::TranslationEnabled, false).unwrap();
        instance.param_changed(&mut params, &cache, Params::TranslationEnabled, true).unwrap();

        assert!(instance.ever_changed && instance.managers.is_empty());
        assert_translation_switch_only(&params);
        assert!(params.enabled[&Params::TranslationEnabled]);
        assert!(translation::CONTROLS[1..].iter().all(|p| !params.enabled[p]));
        assert_eq!(params.get_string(Params::TranslationStatus).unwrap(), t!("status.translation_disabled"));
        assert_eq!(*shared.optical_ui.read(), before);

        instance.param_changed(&mut params, &cache, Params::ProjectData, true).unwrap();
        assert_translation_switch_only(&params);
        assert!(translation::CONTROLS[1..].iter().all(|p| !params.enabled[p]));

        params.set_string(Params::ProjectPath, "").unwrap();
        instance.param_changed(&mut params, &cache, Params::ProjectPath, true).unwrap();
        assert!(translation::CONTROLS.iter().all(|p| !params.visible[p]));
        assert!(instance.stab_manager(&mut params, &cache, (0, 0), false).is_err());
        assert!(translation::CONTROLS.iter().all(|p| !params.visible[p]));
    }

    #[test]
    fn translation_controls_restore_overrides_until_explicit_reload() {
        let manager = translation_control_fixture();
        let mut params = TestParams::default();
        translation::load(&mut params, &manager, false).unwrap();
        assert_eq!(params.get_f64(Params::TranslationReference).unwrap(), 70.0);
        assert_eq!(params.get_f64(Params::TranslationSmoothness).unwrap(), 2.5);
        assert!(!params.get_bool(Params::TranslationAlongAxis).unwrap());
        params.set_bool(Params::TranslationEnabled, false).unwrap();
        params.set_f64(Params::TranslationReference, 120.0).unwrap();
        let restored = translation_control_fixture();
        translation::load(&mut params, &restored, false).unwrap();
        assert!(translation::apply(&params, &restored).unwrap());
        assert!(!restored.optical_ui.read().translation_enabled);
        assert_eq!(restored.optical_ui.read().translation_settings.reference, 1.2);
        assert!(restored.gyro.read().optical_translation.is_some());
        assert!(!translation::apply(&params, &restored).unwrap());
        translation::load(&mut params, &manager, true).unwrap();
        assert!(params.get_bool(Params::TranslationEnabled).unwrap());
        assert_eq!(params.get_f64(Params::TranslationReference).unwrap(), 70.0);
    }

    #[test]
    fn translation_controls_auto_preserves_manual_values_and_disables_them() {
        let manager = translation_control_fixture();
        let mut params = TestParams::default();
        translation::load(&mut params, &manager, true).unwrap();
        params.set_bool(Params::TranslationAuto, true).unwrap();
        translation::apply(&params, &manager).unwrap();
        translation::update_ui(&mut params, Some(&manager));
        assert_eq!(params.get_string(Params::TranslationStatus).unwrap(), t!("status.translation_stale"));
        assert!(!params.enabled[&Params::TranslationReference]);
        assert!(!params.enabled[&Params::TranslationSmoothness]);
        assert_eq!(manager.optical_ui.read().translation_settings.reference, 0.7);
        assert_eq!(manager.optical_ui.read().translation_settings.smoothness_s, 2.5);
        params.set_bool(Params::TranslationAuto, false).unwrap();
        translation::apply(&params, &manager).unwrap();
        translation::update_ui(&mut params, Some(&manager));
        assert!(params.enabled[&Params::TranslationReference]);
        params.set_bool(Params::TranslationEnabled, false).unwrap();
        translation::apply(&params, &manager).unwrap();
        translation::update_ui(&mut params, Some(&manager));
        assert!(params.enabled[&Params::TranslationEnabled]);
        assert!(!params.enabled[&Params::TranslationAuto]);
        assert_eq!(params.get_string(Params::TranslationStatus).unwrap(), t!("status.translation_disabled"));
    }

    #[test]
    fn translation_controls_reject_invalid_values_before_mutating() {
        let manager = translation_control_fixture();
        let before = *manager.optical_ui.read();
        let mut params = TestParams::default();
        translation::load(&mut params, &manager, true).unwrap();
        params.set_bool(Params::TranslationEnabled, false).unwrap();
        params.set_f64(Params::TranslationSmoothness, f64::NAN).unwrap();
        assert!(translation::apply(&params, &manager).is_err());
        assert_eq!(*manager.optical_ui.read(), before);
    }

    #[test]
    #[ignore = "requires an explicitly supplied project with translation analysis"]
    fn translation_controls_real_project_load_edit_and_reopen() {
        use gyroflow_core::stabilization::{ComputeParams, FrameTransform};
        let project = std::env::var("GYROFLOW_PLUGIN_TRANSLATION_PROJECT").unwrap();
        let mut params = TestParams::default();
        params.set_string(Params::ProjectPath, &project).unwrap();
        params.set_string(Params::InstanceId, "translation-test").unwrap();
        let cache = Mutex::new(LruCache::new(std::num::NonZeroUsize::new(8).unwrap()));
        let mut instance = GyroflowPluginBaseInstance::default();
        let stab = instance.stab_manager(&mut params, &cache, (0, 0), false).unwrap();
        assert!(stab.gyro.read().optical_translation.as_ref().unwrap().is_active());
        let project_translation_settings = *stab.optical_ui.read();
        let frame = (stab.params.read().frame_count / 2).min(300);
        let timestamp = gyroflow_core::timestamp_at_frame(frame as i32, stab.params.read().fps);
        let original = FrameTransform::at_timestamp(&ComputeParams::from_manager(&stab), timestamp, frame).matrices;
        assert!(!instance.ever_changed);
        params.set_bool(Params::TranslationEnabled, false).unwrap();
        instance.param_changed(&mut params, &cache, Params::TranslationEnabled, true).unwrap();
        assert!(instance.managers.is_empty());
        assert_translation_switch_only(&params);
        assert!(params.enabled[&Params::TranslationEnabled]);
        assert!(translation::CONTROLS[1..].iter().all(|p| !params.enabled[p]));
        assert_eq!(params.get_string(Params::TranslationStatus).unwrap(), t!("status.translation_disabled"));
        assert_eq!(*stab.optical_ui.read(), project_translation_settings);
        instance.param_changed(&mut params, &cache, Params::ProjectData, true).unwrap();
        assert_translation_switch_only(&params);
        assert!(translation::CONTROLS[1..].iter().all(|p| !params.enabled[p]));
        let disabled = instance.stab_manager(&mut params, &cache, (0, 0), false).unwrap();
        disabled.recompute_blocking();
        assert!(!params.get_bool(Params::TranslationEnabled).unwrap());
        assert_translation_switch_only(&params);
        assert!(translation::CONTROLS[1..].iter().all(|p| !params.enabled[p]));
        assert!(!disabled.gyro.read().optical_translation.as_ref().unwrap().is_active());
        let off = FrameTransform::at_timestamp(&ComputeParams::from_manager(&disabled), timestamp, frame).matrices;
        assert_ne!(original, off);
        let mut reopened = GyroflowPluginBaseInstance { reload_values_from_project: false, ..Default::default() };
        reopened.stab_manager(&mut params, &Mutex::new(LruCache::new(std::num::NonZeroUsize::new(8).unwrap())), (0, 0), false).unwrap();
        assert!(!params.get_bool(Params::TranslationEnabled).unwrap());
        params.set_bool(Params::TranslationEnabled, true).unwrap();
        params.set_bool(Params::TranslationAuto, false).unwrap();
        params.set_f64(Params::TranslationReference, 140.0).unwrap();
        params.set_f64(Params::TranslationSmoothness, 0.5).unwrap();
        reopened.param_changed(&mut params, &cache, Params::TranslationReference, true).unwrap();
        let edited = reopened.stab_manager(&mut params, &cache, (0, 0), false).unwrap();
        edited.recompute_blocking();
        assert!(edited.gyro.read().optical_translation.as_ref().unwrap().is_active());
        assert_eq!(edited.optical_ui.read().translation_settings.reference, 1.4);
        let edited_matrices = FrameTransform::at_timestamp(&ComputeParams::from_manager(&edited), timestamp, frame).matrices;
        assert_ne!(edited_matrices, off);
        assert_ne!(edited_matrices, original);
        instance.param_changed(&mut params, &cache, Params::ReloadProject, true).unwrap();
        let reloaded = instance.stab_manager(&mut params, &cache, (0, 0), false).unwrap();
        assert!(reloaded.gyro.read().optical_translation.as_ref().unwrap().is_active());
        assert_eq!(*reloaded.optical_ui.read(), project_translation_settings);
        let restored = FrameTransform::at_timestamp(&ComputeParams::from_manager(&reloaded), timestamp, frame).matrices;
        assert!(original == restored, "explicit reload must restore the original render matrices");
    }

    #[test]
    fn copied_instance_initialization_preserves_reload_policy() {
        let mut instance = GyroflowPluginBaseInstance {
            reload_values_from_project: false,
            ever_changed: false,
            ..Default::default()
        };
        let mut instance_id = "copied-instance".to_owned();

        instance.initialize_instance_id(&mut instance_id);

        assert_eq!(instance_id, "copied-instance");
        assert!(!instance.ever_changed);
        assert!(!instance.reload_values_from_project);
    }

    #[test]
    fn host_project_path_change_clears_cache_without_reloading_project_values() {
        let mut instance = GyroflowPluginBaseInstance {
            reload_values_from_project: false,
            ..Default::default()
        };
        let cache = cache_with_instance_manager(&mut instance);
        let mut params = TestParams::default();

        instance.param_changed(&mut params, &cache, Params::ProjectPath, false).unwrap();

        assert!(!instance.reload_values_from_project);
        assert!(instance.managers.iter().next().is_none());
        assert!(cache.lock().iter().next().is_none());
    }

    #[test]
    fn user_project_path_change_reloads_project_values() {
        let mut instance = GyroflowPluginBaseInstance {
            reload_values_from_project: false,
            ..Default::default()
        };
        let cache = Mutex::new(LruCache::new(std::num::NonZeroUsize::new(1).unwrap()));
        let mut params = TestParams::default();

        instance.param_changed(&mut params, &cache, Params::ProjectPath, true).unwrap();

        assert!(instance.reload_values_from_project);
    }

    #[test]
    fn explicit_reload_actions_reload_project_values() {
        for param in [Params::ReloadProject, Params::LoadCurrent] {
            let mut instance = GyroflowPluginBaseInstance {
                reload_values_from_project: false,
                ..Default::default()
            };
            let cache = Mutex::new(LruCache::new(std::num::NonZeroUsize::new(1).unwrap()));
            let mut params = TestParams::default();

            instance.param_changed(&mut params, &cache, param, false).unwrap();

            assert!(instance.reload_values_from_project);
        }
    }

    #[test]
    fn open_recent_project_reloads_project_values_and_clears_cache() {
        let data_dir = std::env::temp_dir().join(format!("gyroflow-plugin-test-{}", fastrand::u64(..)));
        unsafe {
            std::env::set_var("GYROFLOW_DATA_DIR", data_dir);
        }
        let recent_project = "C:/projects/recent.gyroflow";
        gyroflow_core::settings::set("lastProject", recent_project.into());

        let mut instance = GyroflowPluginBaseInstance {
            reload_values_from_project: false,
            ..Default::default()
        };
        let cache = cache_with_instance_manager(&mut instance);
        let mut params = TestParams::default();

        instance.param_changed(&mut params, &cache, Params::OpenRecentProject, false).unwrap();

        assert_eq!(params.get_string(Params::ProjectPath).unwrap(), recent_project);
        assert!(instance.reload_values_from_project);
        assert!(instance.managers.iter().next().is_none());
        assert!(cache.lock().iter().next().is_none());
    }

    #[test]
    fn automatic_lens_stretch_disable_respects_instance_policy() {
        let instance = GyroflowPluginBaseInstance {
            auto_disable_stretch: false,
            ..Default::default()
        };
        let mut params = TestParams::default();
        let mut disable_stretch = false;

        instance.maybe_auto_disable_stretch_for_lens(&mut params, &mut disable_stretch, 1.33, 1.0).unwrap();

        assert!(!disable_stretch);
        assert!(!params.get_bool(Params::DisableStretch).unwrap());
    }

    #[test]
    fn automatic_lens_stretch_disable_remains_enabled_by_default() {
        let instance = GyroflowPluginBaseInstance::default();
        let mut params = TestParams::default();
        let mut disable_stretch = false;

        instance.maybe_auto_disable_stretch_for_lens(&mut params, &mut disable_stretch, 1.33, 1.0).unwrap();

        assert!(disable_stretch);
        assert!(params.get_bool(Params::DisableStretch).unwrap());
    }

    #[test]
    fn embedded_disable_stretch_flag_respects_instance_policy() {
        let instance = GyroflowPluginBaseInstance {
            auto_disable_stretch: false,
            ..Default::default()
        };
        let mut params = TestParams::default();
        params.set_string(Params::ProjectData, r#"{"plugin_disable_stretch":true}"#).unwrap();
        let mut disable_stretch = false;

        instance.maybe_auto_disable_stretch_from_embedded_data(&mut params, &mut disable_stretch).unwrap();

        assert!(!disable_stretch);
        assert!(!params.get_bool(Params::DisableStretch).unwrap());
    }

    #[test]
    fn embedded_disable_stretch_flag_remains_enabled_by_default() {
        let instance = GyroflowPluginBaseInstance::default();
        let mut params = TestParams::default();
        params.set_string(Params::ProjectData, r#"{"plugin_disable_stretch":true}"#).unwrap();
        let mut disable_stretch = false;

        instance.maybe_auto_disable_stretch_from_embedded_data(&mut params, &mut disable_stretch).unwrap();

        assert!(disable_stretch);
        assert!(params.get_bool(Params::DisableStretch).unwrap());
    }

    #[test]
    fn deserialized_legacy_instance_keeps_auto_disable_stretch_enabled() {
        let instance: GyroflowPluginBaseInstance = serde_json::from_str("{}").unwrap();

        assert!(instance.auto_disable_stretch);
    }

    #[test]
    fn macos_project_open_uses_file_open_event() {
        let command = GyroflowPluginBase::gyroflow_launch_command(
            "/Applications/GyroflowNiYien.app",
            Some("/Users/jhe/project.gyroflow"),
            "macos",
        ).unwrap();

        assert_eq!(command.program, "open");
        assert_eq!(command.args, vec![
            "-a",
            "/Applications/GyroflowNiYien.app",
            "/Users/jhe/project.gyroflow",
        ]);
        assert!(!command.args.iter().any(|arg| arg == "--args" || arg == "--open"));
    }

    #[test]
    fn macos_without_project_activates_app() {
        let command = GyroflowPluginBase::gyroflow_launch_command(
            "/Applications/GyroflowNiYien.app",
            None,
            "macos",
        ).unwrap();

        assert_eq!(command.program, "open");
        assert_eq!(command.args, vec!["-a", "/Applications/GyroflowNiYien.app"]);
    }

    include!("host_keyframes_tests.rs");
    include!("loaded_context_tests.rs");

    // Equal-state fast path: an un-mutated manager must not request either
    // smoothing or zoom invalidation.
    #[test]
    fn snapshot_of_unchanged_manager_is_equal() {
        let stab = StabilizationManager::default();
        let pre = snapshot_compute_inputs(&stab);
        let post = snapshot_compute_inputs(&stab);
        assert_eq!(pre, post);
        assert!(pre.diff(&post).is_empty());
        assert_eq!(post_mutation_invalidation(&pre, &post), None);
    }

    #[test]
    fn zoom_actions_preserve_legacy_until_explicit_selection() {
        let mut instance = GyroflowPluginBaseInstance { ever_changed: true, has_motion: true, ..Default::default() };
        let cache = cache_with_instance_manager(&mut instance);
        let stab = instance.managers.peek_lru().unwrap().1.clone();
        let mut params = TestParams::default();
        params.set_i32(Params::ZoomMode, 0).unwrap();
        stab.params.write().adaptive_zoom_window = 0.0;

        instance.update_loaded_state(&mut params, true);
        instance.param_changed(&mut params, &cache, Params::UseDynamicZoom, false).unwrap();
        assert_eq!(params.get_i32(Params::ZoomMode).unwrap(), 0);
        assert_eq!(stab.params.read().adaptive_zoom_window, 0.0);

        instance.param_changed(&mut params, &cache, Params::UseDynamicZoom, true).unwrap();
        assert_eq!(params.get_i32(Params::ZoomMode).unwrap(), 1);
        assert_eq!(stab.params.read().adaptive_zoom_window, 4.0);
        instance.param_changed(&mut params, &cache, Params::UseStaticZoom, true).unwrap();
        assert_eq!(params.get_i32(Params::ZoomMode).unwrap(), 2);
        assert_eq!(stab.params.read().adaptive_zoom_window, -1.0);
    }

    #[test]
    fn zoom_definitions_keep_old_storage_and_append_new_choices() {
        fn find(defs: &[ParameterType], key: &str) -> bool {
            defs.iter().any(|d| match d {
                ParameterType::Group { parameters, .. } => find(parameters, key),
                ParameterType::Select { id, options, default, hidden, .. } if *id == key => {
                    assert!(*hidden);
                    assert_eq!(options.len(), 3);
                    assert_eq!(options[1], *default);
                    true
                },
                _ => false,
            })
        }
        let defs = GyroflowPluginBase::get_param_definitions();
        assert!(find(&defs, "ZoomMode"));
        let ParameterType::Group { id, parameters, .. } = &defs[13] else { panic!("the existing zoom group must keep its position") };
        assert_eq!(*id, "ZoomModeGroup");
        assert_eq!(parameters.len(), 2);
        for (def, expected) in parameters.iter().zip(["UseDynamicZoom", "UseStaticZoom"]) {
            assert!(matches!(def, ParameterType::Button { id, hidden: false, .. } if *id == expected));
        }
        for (index, window) in [(0, 0.0), (1, 4.0), (2, -1.0)] {
            assert_eq!(zoom_window_from_mode_index(index), window);
            assert_eq!(mode_index_from_zoom_window(window), index);
        }
        assert_eq!(mode_index_from_zoom_window(2.0), 1);
    }

    fn manager_for_snapshot_stretch(stretch: (f64, f64)) -> StabilizationManager {
        let stab = StabilizationManager::default();
        let normalized = (
            if stretch.0 > 0.01 { stretch.0 } else { 1.0 },
            if stretch.1 > 0.01 { stretch.1 } else { 1.0 },
        );
        let calib_size = (
            (1920.0 * normalized.0).round() as usize,
            (1080.0 * normalized.1).round() as usize,
        );
        {
            let mut stab_params = stab.params.write();
            stab_params.size = (1920, 1080);
            stab_params.output_size = (1920, 1080);
            stab_params.frame_count = 2;
            stab_params.fps = 30.0;
            stab_params.duration_ms = 2_000.0 / 30.0;
        }
        {
            let mut lens = stab.lens.write();
            lens.calib_dimension = gyroflow_core::lens_profile::Dimensions {
                w: calib_size.0,
                h: calib_size.1,
            };
            lens.orig_dimension = lens.calib_dimension.clone();
            lens.fisheye_params.camera_matrix = vec![
                [3500.0, 0.0, calib_size.0 as f64 / 2.0],
                [0.0, 3500.0, calib_size.1 as f64 / 2.0],
                [0.0, 0.0, 1.0],
            ];
            lens.fisheye_params.distortion_coeffs = vec![0.0; 4];
            lens.input_horizontal_stretch = stretch.0;
            lens.input_vertical_stretch = stretch.1;
        }
        stab
    }

    fn camera_fov_bits(stab: &StabilizationManager) -> Vec<u64> {
        let mut compute = gyroflow_core::stabilization::ComputeParams::from_manager(stab);
        compute.calculate_camera_fovs();
        compute.camera_diagonal_fovs.into_iter().map(f64::to_bits).collect()
    }

    #[test]
    fn snapshot_current_stretch_override_routes_to_smoothing() {
        let stab = manager_for_snapshot_stretch((1.0, 1.0));
        let pre = snapshot_compute_inputs(&stab);

        stab.lens.write().input_horizontal_stretch = 1.5;
        let post = snapshot_compute_inputs(&stab);

        assert!(pre.diff(&post).contains(&"camera_fov"));
        assert_eq!(
            post_mutation_invalidation(&pre, &post),
            Some(PostMutationInvalidation::Smoothing),
        );
    }

    #[test]
    fn snapshot_static_horizontal_bakes_keep_fov_and_route_to_zoom() {
        for stretch in [1.5, 1.33] {
            let stab = manager_for_snapshot_stretch((stretch, 1.0));
            let pre = snapshot_compute_inputs(&stab);

            stab.disable_lens_stretch(true);
            let post = snapshot_compute_inputs(&stab);

            assert!(!pre.diff(&post).contains(&"camera_fov"), "stretch={stretch}");
            assert_eq!(
                post_mutation_invalidation(&pre, &post),
                Some(PostMutationInvalidation::Zoom),
                "stretch={stretch}",
            );
        }
    }

    #[test]
    fn snapshot_static_vertical_fractional_bake_routes_to_smoothing() {
        let stab = manager_for_snapshot_stretch((1.0, 1.33));
        let pre = snapshot_compute_inputs(&stab);

        stab.disable_lens_stretch(true);
        let post = snapshot_compute_inputs(&stab);

        assert!(pre.diff(&post).contains(&"camera_fov"));
        assert_eq!(
            post_mutation_invalidation(&pre, &post),
            Some(PostMutationInvalidation::Smoothing),
        );
    }

    #[test]
    fn snapshot_dynamic_lens_related_mutation_routes_to_smoothing() {
        let stab = manager_for_snapshot_stretch((1.0, 1.0));
        stab.gyro.write().file_metadata.write().lens_params = BTreeMap::from([
            (0, gyroflow_core::gyro_source::LensParams { pixel_focal_length: Some((3500.0, 3500.0)), ..Default::default() }),
            (100_000, gyroflow_core::gyro_source::LensParams { pixel_focal_length: Some((3600.0, 3600.0)), ..Default::default() }),
        ]);
        let pre = snapshot_compute_inputs(&stab);

        stab.lens.write().input_horizontal_stretch = 1.5;
        let post = snapshot_compute_inputs(&stab);

        assert!(matches!(pre.smoothing_camera_fov, SmoothingCameraFovSignature::Dynamic));
        assert_eq!(
            post_mutation_invalidation(&pre, &post),
            Some(PostMutationInvalidation::Smoothing),
        );
    }

    #[test]
    fn snapshot_raw_output_and_zoom_mode_only_diffs_stay_zoom_only() {
        let stab = manager_for_snapshot_stretch((1.0, 1.0));
        let pre = snapshot_compute_inputs(&stab);

        let mut raw_only = pre.clone();
        raw_only.input_horizontal_stretch_raw = Some(1.5);
        assert_eq!(
            post_mutation_invalidation(&pre, &raw_only),
            Some(PostMutationInvalidation::Zoom),
        );

        let mut output_only = pre.clone();
        output_only.output_size = (1280, 720);
        assert_eq!(
            post_mutation_invalidation(&pre, &output_only),
            Some(PostMutationInvalidation::Zoom),
        );

        let mut zoom_mode_only = pre.clone();
        zoom_mode_only.adaptive_zoom_window = pre.adaptive_zoom_window + 1.0;
        assert_eq!(
            post_mutation_invalidation(&pre, &zoom_mode_only),
            Some(PostMutationInvalidation::Zoom),
        );
    }

    #[test]
    fn static_lens_position_allows_requested_stretch_bake() {
        for adjust_size in [true, false] {
            for stretch in [(1.5, 1.0), (1.0, 1.5), (1.0, 1.0)] {
                let stab = manager_for_snapshot_stretch(stretch);
                {
                    let gyro = stab.gyro.write();
                    let mut metadata = gyro.file_metadata.write();
                    metadata.lens_positions = BTreeMap::from([(0, 45.0)]);
                    metadata.lens_params = BTreeMap::from([(0, gyroflow_core::gyro_source::LensParams {
                        focal_length: Some(45.0), ..Default::default()
                    })]);
                }
                let mut host_params = TestParams::default();
                host_params.set_bool(Params::DisableStretch, true).unwrap();
                let mut disable_stretch = true;
                let instance = GyroflowPluginBaseInstance { anamorphic_adjust_size: adjust_size, ..Default::default() };

                assert!(instance.maybe_disable_lens_stretch_on_load(&mut host_params, &mut disable_stretch, &stab).unwrap());
                assert!(disable_stretch);
                assert!(host_params.get_bool(Params::DisableStretch).unwrap());
                let expected_size = if adjust_size {
                    ((1920.0 * stretch.0).round() as usize, (1080.0 * stretch.1).round() as usize)
                } else { (1920, 1080) };
                assert_eq!(stab.params.read().size, expected_size);
                assert_eq!(stab.lens.read().horizontal_stretch_normalized(), 1.0);
                assert_eq!(stab.lens.read().vertical_stretch_normalized(), 1.0);
                assert_eq!(stab.gyro.read().file_metadata.read().lens_positions, BTreeMap::from([(0, 45.0)]));
            }
        }
    }

    #[test]
    fn static_lens_position_preserves_explicit_stretch_opt_out() {
        let stab = manager_for_snapshot_stretch((1.5, 1.0));
        stab.gyro.write().file_metadata.write().lens_positions = BTreeMap::from([(0, 45.0)]);
        let mut host_params = TestParams::default();
        let mut disable_stretch = false;
        let instance = GyroflowPluginBaseInstance { anamorphic_adjust_size: true, ..Default::default() };

        assert!(!instance.maybe_disable_lens_stretch_on_load(&mut host_params, &mut disable_stretch, &stab).unwrap());
        assert!(!disable_stretch);
        assert!(!host_params.get_bool(Params::DisableStretch).unwrap());
        assert_eq!(stab.params.read().size, (1920, 1080));
        assert_eq!(stab.lens.read().horizontal_stretch_normalized(), 1.5);
    }

    #[test]
    fn input_stretch_is_independent_of_metadata_sampling() {
        // The caller's input coordinate system cannot depend on the number of
        // focal samples or on whether a calibration is selected per frame.
        for (positions, dynamic_params, interpolations) in [
            (vec![(0, 45.0)], false, Some(serde_json::json!({"45.0": {"focal_length": 45.0}}))),
            (vec![(0, 45.0), (100_000, 50.0)], false, None),
            (vec![(0, 45.0)], true, None),
        ] {
            let stab = manager_for_snapshot_stretch((1.5, 1.0));
            stab.gyro.write().file_metadata.write().lens_positions = positions.into_iter().collect();
            if dynamic_params {
                stab.gyro.write().file_metadata.write().lens_params = BTreeMap::from([
                    (0, gyroflow_core::gyro_source::LensParams { focal_length: Some(45.0), ..Default::default() }),
                    (100_000, gyroflow_core::gyro_source::LensParams { focal_length: Some(50.0), ..Default::default() }),
                ]);
            }
            stab.lens.write().interpolations = interpolations;
            let mut host_params = TestParams::default();
            host_params.set_bool(Params::DisableStretch, true).unwrap();
            let mut disable_stretch = true;
            let instance = GyroflowPluginBaseInstance { anamorphic_adjust_size: true, ..Default::default() };

            assert!(instance.maybe_disable_lens_stretch_on_load(&mut host_params, &mut disable_stretch, &stab).unwrap());
            assert!(disable_stretch);
            assert!(host_params.get_bool(Params::DisableStretch).unwrap());
            assert_eq!(stab.params.read().size, (2880, 1080));
            assert_eq!(stab.lens.read().horizontal_stretch_normalized(), 1.0);
        }
    }

    #[test]
    #[ignore = "requires GYROFLOW_DSC5472_FIXTURE pointing to the original project"]
    fn manual_dsc5472_stretch_bake_preserves_stabilization() {
        let path = std::env::var("GYROFLOW_DSC5472_FIXTURE").unwrap();
        let data = std::fs::read(&path).unwrap();
        let stab = StabilizationManager::default();
        let mut is_preset = false;
        stab.import_gyroflow_data(&data, true, Some(&path), |_| (), Arc::new(AtomicBool::new(false)), &mut is_preset, false).unwrap();
        assert!(!is_preset);
        assert_eq!(stab.params.read().size, (1920, 1080));
        assert_eq!(stab.params.read().output_size, (2880, 1080));
        assert_eq!(stab.gyro.read().file_metadata.read().lens_positions, BTreeMap::from([(0, 45.0)]));
        assert_eq!(stab.gyro.read().file_metadata.read().lens_params.len(), 1);
        assert!(stab.lens.read().interpolations.is_none());
        let original_fovs = stab.params.read().fovs.clone();
        let original_quats = stab.gyro.read().smoothed_quaternions.clone();
        let original_camera_fovs = camera_fov_bits(&stab);
        let pre = snapshot_compute_inputs(&stab);
        let mut host_params = TestParams::default();
        host_params.set_bool(Params::DisableStretch, true).unwrap();
        let mut disable_stretch = true;
        let instance = GyroflowPluginBaseInstance { anamorphic_adjust_size: true, ..Default::default() };
        assert!(instance.maybe_disable_lens_stretch_on_load(&mut host_params, &mut disable_stretch, &stab).unwrap());
        let post = snapshot_compute_inputs(&stab);
        match post_mutation_invalidation(&pre, &post).unwrap() {
            PostMutationInvalidation::Smoothing => stab.invalidate_smoothing(),
            PostMutationInvalidation::Zoom => stab.invalidate_zooming(),
        }
        stab.recompute_blocking();
        assert_eq!(stab.params.read().size, (2880, 1080));
        assert_eq!(stab.lens.read().horizontal_stretch_normalized(), 1.0);
        assert_eq!(camera_fov_bits(&stab), original_camera_fovs);
        let ratio = stab.params.read().size.0 as f64 / stab.params.read().size.1 as f64;
        assert_eq!(GyroflowPluginBase::get_center_rect(4023, 2268, ratio), (0, 379, 4023, 1509));
        let params = stab.params.read();
        assert_eq!(params.fovs.len(), original_fovs.len());
        assert!(!params.fovs.is_empty());
        let max_fov_delta = params.fovs.iter().zip(&original_fovs)
            .map(|(a, b)| (a - b).abs()).fold(0.0_f64, f64::max);
        assert!(params.fovs.iter().all(|v| v.is_finite() && *v > 0.0));
        drop(params);
        let gyro = stab.gyro.read();
        assert_eq!(gyro.smoothed_quaternions.len(), original_quats.len());
        assert!(!original_quats.is_empty());
        let max_rotation_delta = original_quats.iter().map(|(t, q)| {
            (q.inverse() * gyro.smoothed_quaternions.get(t).unwrap()).angle().to_degrees()
        }).fold(0.0_f64, f64::max);
        eprintln!("DSC_5472: input_rect=(0,379,4023,1509) max_fov_delta={max_fov_delta} max_rotation_delta_deg={max_rotation_delta}");
        assert!(max_fov_delta < 1e-4, "{max_fov_delta}");
        assert!(max_rotation_delta < 1e-9, "{max_rotation_delta}");
    }

    #[test]
    fn lens_positions_preserve_optical_calibration_for_both_adjust_policies() {
        for anamorphic_adjust_size in [true, false] {
            let stab = manager_for_snapshot_stretch((1.5, 1.0));
            stab.gyro.write().file_metadata.write().lens_positions =
                BTreeMap::from([(0, 1.0), (100_000, 2.0)]);
            stab.lens.write().interpolations = Some(serde_json::json!({
                "1.0": { "input_horizontal_stretch": 1.5 },
                "2.0": { "input_horizontal_stretch": 2.0 }
            }));
            let pre_size = stab.params.read().size;
            let pre_lens = stab.lens.read().clone();
            let pre_fovs = camera_fov_bits(&stab);
            let mut host_params = TestParams::default();
            host_params.set_bool(Params::DisableStretch, true).unwrap();
            let mut disable_stretch = true;
            let instance = GyroflowPluginBaseInstance {
                anamorphic_adjust_size,
                ..Default::default()
            };

            let applied = instance
                .maybe_disable_lens_stretch_on_load(&mut host_params, &mut disable_stretch, &stab)
                .unwrap();

            assert!(applied);
            assert!(disable_stretch);
            assert!(host_params.get_bool(Params::DisableStretch).unwrap());
            assert_eq!(stab.params.read().size, if anamorphic_adjust_size { (2880, 1080) } else { pre_size });
            let post_lens = stab.lens.read();
            assert_eq!(post_lens.input_horizontal_stretch, pre_lens.input_horizontal_stretch);
            assert_eq!(post_lens.input_vertical_stretch, pre_lens.input_vertical_stretch);
            assert_eq!(post_lens.interpolations, pre_lens.interpolations);
            drop(post_lens);
            if anamorphic_adjust_size {
                assert_eq!(camera_fov_bits(&stab), pre_fovs);
            }
        }
    }

    // §11.9 unit stand-in: mutate the field that the OFX ZoomMode round-trip
    // writes (`stab.params.write().adaptive_zoom_window = ...` at
    // common/src/lib.rs:960), then verify the diff names that exact field.
    #[test]
    fn snapshot_diff_detects_adaptive_zoom_window_mutation() {
        let stab = StabilizationManager::default();
        let original = stab.params.read().adaptive_zoom_window;
        let pre = snapshot_compute_inputs(&stab);
        stab.params.write().adaptive_zoom_window = original + 1.0;
        let post = snapshot_compute_inputs(&stab);
        let diff = pre.diff(&post);
        assert_eq!(diff, vec!["adaptive_zoom_window"]);
    }

    // Coverage for the other commonly-mutated fields in the OFX flow so the
    // skip decision is provably safe across the mutation table in design.md.
    #[test]
    fn snapshot_diff_detects_integration_method_change() {
        let stab = StabilizationManager::default();
        let original = stab.gyro.read().integration_method;
        let pre = snapshot_compute_inputs(&stab);
        stab.gyro.write().integration_method = original.wrapping_add(1);
        let post = snapshot_compute_inputs(&stab);
        assert_eq!(pre.diff(&post), vec!["integration_method"]);
    }

    #[test]
    fn snapshot_diff_detects_output_size_change() {
        let stab = StabilizationManager::default();
        let pre = snapshot_compute_inputs(&stab);
        stab.params.write().output_size = (1920, 1080);
        let post = snapshot_compute_inputs(&stab);
        assert_eq!(pre.diff(&post), vec!["output_size"]);
    }

    // §11.7 throttle behavior: first NotFound caches; second within the window
    // returns the cached msg; after explicit clear the cache misses again.
    #[test]
    fn not_found_cache_throttles_within_window_and_clears() {
        let path = format!("not_found_cache_test_{}", fastrand::u64(..));
        assert!(check_not_found_cache(&path).is_none());
        record_not_found(&path, "boom".into());
        assert_eq!(check_not_found_cache(&path).as_deref(), Some("boom"));
        clear_not_found(&path);
        assert!(check_not_found_cache(&path).is_none());
    }

    // ============================================================================================
    // Load-time InputRotation step (openfx-restore-rotation-order). Mirrors the call inside
    // `stab_manager`'s mutation block: the step runs between `set_output_size(OutputWidth/Height)`
    // and the §11.4 post_snapshot, so its mutations are exactly what the snapshot diff sees.
    // ============================================================================================

    // Build a stab manager that mimics the post-import state of the reproduction project:
    // landscape 2048x1080 source, video_rotation = 0 (the .gyroflow's value).
    fn landscape_project_stab() -> StabilizationManager {
        let stab = StabilizationManager::default();
        {
            let mut p = stab.params.write();
            p.size = (2048, 1080);
            p.output_size = (2048, 1080);
            p.video_rotation = 0.0;
        }
        stab
    }

    // Params as persisted by the host on restore: InputRotation = 90° left (index 1), the
    // OutputWidth/Height params still hold the landscape project values.
    fn restored_rotation_params() -> TestParams {
        let mut params = TestParams::default();
        params.set_i32(Params::InputRotation, 1).unwrap();
        params.set_f64(Params::OutputWidth, 2048.0).unwrap();
        params.set_f64(Params::OutputHeight, 1080.0).unwrap();
        params
    }

    // (a) Flag off (Adobe / frei0r / Fusion): the step is unreachable and the stab is untouched —
    // the byte-identical guarantee for non-OpenFX consumers of `stab_manager`.
    #[test]
    fn load_time_rotation_step_flag_off_leaves_stab_untouched() {
        let instance = GyroflowPluginBaseInstance {
            original_project_rotation: Some(0.0),
            ..Default::default() // apply_input_rotation_on_load defaults to false
        };
        let params = restored_rotation_params();
        let stab = landscape_project_stab();

        let pre = snapshot_compute_inputs(&stab);
        assert_eq!(instance.maybe_apply_input_rotation_on_load(&params, &stab), None);
        let post = snapshot_compute_inputs(&stab);

        assert_eq!(pre, post);
        assert_eq!(stab.params.read().video_rotation, 0.0);
        assert_eq!(stab.params.read().output_size, (2048, 1080));
    }

    // (b) Flag on + restored InputRotation=90 + landscape project: the step transposes the output
    // before the snapshot diff, so the single post-mutation recompute runs on portrait geometry
    // (the diff includes "output_size" — the recompute fires, on the correct size).
    #[test]
    fn load_time_rotation_step_transposes_output_before_snapshot_diff() {
        let instance = GyroflowPluginBaseInstance {
            apply_input_rotation_on_load: true,
            original_project_rotation: Some(0.0),
            ..Default::default()
        };
        let params = restored_rotation_params();
        let stab = landscape_project_stab();

        let pre = snapshot_compute_inputs(&stab);
        assert_eq!(instance.maybe_apply_input_rotation_on_load(&params, &stab), Some(90.0));
        let post = snapshot_compute_inputs(&stab);

        assert_eq!(stab.params.read().video_rotation, 90.0);
        assert_eq!(stab.params.read().output_size, (1080, 2048));
        let diff = pre.diff(&post);
        assert!(diff.contains(&"output_size"), "diff={diff:?}");
        assert!(diff.contains(&"video_rotation"), "diff={diff:?}");
    }

    // (c) Flag on + InputRotation matching the project rotation (fresh drop on a landscape clip):
    // the step is a no-op and the skip-recompute fast path (equal snapshots) is preserved.
    #[test]
    fn load_time_rotation_step_matching_rotation_keeps_fast_path() {
        let instance = GyroflowPluginBaseInstance {
            apply_input_rotation_on_load: true,
            original_project_rotation: Some(0.0),
            ..Default::default()
        };
        let mut params = restored_rotation_params();
        params.set_i32(Params::InputRotation, 0).unwrap(); // 0° == project rotation

        let stab = landscape_project_stab();

        let pre = snapshot_compute_inputs(&stab);
        assert_eq!(instance.maybe_apply_input_rotation_on_load(&params, &stab), None);
        let post = snapshot_compute_inputs(&stab);

        assert_eq!(pre, post);
        assert!(pre.diff(&post).is_empty());
    }

    // Flag on but no project rotation captured yet (defensive: capture happens right after
    // import in the cache-miss branch, so this state should not occur in practice).
    #[test]
    fn load_time_rotation_step_without_captured_rotation_is_noop() {
        let instance = GyroflowPluginBaseInstance {
            apply_input_rotation_on_load: true,
            original_project_rotation: None,
            ..Default::default()
        };
        let params = restored_rotation_params();
        let stab = landscape_project_stab();

        assert_eq!(instance.maybe_apply_input_rotation_on_load(&params, &stab), None);
        assert_eq!(stab.params.read().video_rotation, 0.0);
        assert_eq!(stab.params.read().output_size, (2048, 1080));
    }

    // --- transposed anamorphic output gating (adobe-rotated-anamorphic-full-frame) ---

    // Truth table: host_eligible × container_rotation × raw stretch. Only the full
    // conjunction gates in; every other combination must stay on the unchanged path.
    #[test]
    fn rotated_anamorphic_gating_truth_table() {
        // DSC_3172 case: Premiere + rotation 270 + v-stretch 1.5 → gate in.
        assert!(should_render_rotated_anamorphic_full_frame(true, Some(270), 1.0, 1.5));
        // Rotation 90 and h-stretch also gate in.
        assert!(should_render_rotated_anamorphic_full_frame(true, Some(90), 1.33, 1.0));
        // Negative raw degrees normalize (e.g. -90 → 270).
        assert!(should_render_rotated_anamorphic_full_frame(true, Some(-90), 1.0, 1.5));

        // Host not eligible (OpenFX / frei0r / AE never set the instance flag).
        assert!(!should_render_rotated_anamorphic_full_frame(false, Some(270), 1.0, 1.5));
        // Landscape anamorphic: no container rotation → PAR-conform workflow untouched.
        assert!(!should_render_rotated_anamorphic_full_frame(true, Some(0), 1.0, 1.5));
        assert!(!should_render_rotated_anamorphic_full_frame(true, None, 1.0, 1.5));
        // 180° is not a quarter turn — anisotropy axes don't swap.
        assert!(!should_render_rotated_anamorphic_full_frame(true, Some(180), 1.0, 1.5));
        // Non-anamorphic rotated clip (C6505 case): stretch 1 on both axes.
        assert!(!should_render_rotated_anamorphic_full_frame(true, Some(270), 1.0, 1.0));
        // Uninitialized stretch fields (0.0) normalize to 1.0 → no gate.
        assert!(!should_render_rotated_anamorphic_full_frame(true, Some(270), 0.0, 0.0));
    }
}

#[macro_export]
macro_rules! define_params {
    ($name:ident {
        strings: [ $($str_enum:ident  => $str_field:ident: $str_host_type:ty,)* ],
        bools:   [ $($bool_enum:ident => $bool_field:ident: $bool_host_type:ty,)* ],
        f64s:    [ $($f64_enum:ident  => $f64_field:ident: $f64_host_type:ty,)* ],
        i32s:    [ $($i32_enum:ident  => $i32_field:ident: $i32_host_type:ty,)* ],

        get_string:  $gstr_s:ident   $gstr_p:ident                    $gstr_block:block,
        set_string:  $sstr_s:ident   $sstr_p:ident,   $sstr_v:ident   $sstr_block:block,
        get_bool:    $gbool_s:ident  $gbool_p:ident                   $gbool_block:block,
        set_bool:    $sbool_s:ident  $sbool_p:ident,  $sbool_v:ident  $sbool_block:block,
        get_f64:     $gf64_s:ident   $gf64_p:ident                    $gf64_block:block,
        set_f64:     $sf64_s:ident   $sf64_p:ident,   $sf64_v:ident   $sf64_block:block,
        get_i32:     $gi32_s:ident   $gi32_p:ident                    $gi32_block:block,
        set_i32:     $si32_s:ident   $si32_p:ident,   $si32_v:ident   $si32_block:block,
        set_label:   $slabel_s:ident $slabel_p:ident, $slabel_v:ident $slabel_block:block,
        set_hint:    $shint_s:ident  $shint_p:ident,  $shint_v:ident  $shint_block:block,
        set_enabled: $sen_s:ident    $sen_p:ident,    $sen_v:ident    $sen_block:block,
        set_visible: $svis_s:ident $svis_p:ident, $svis_v:ident $svis_block:block,
        get_bool_at_time: $gtbool_s:ident  $gtbool_p:ident, $gtbool_t:ident                $gtbool_block:block,
        get_f64_at_time:  $gtf64_s:ident   $gtf64_p:ident,  $gtf64_t:ident                 $gtf64_block:block,
        set_f64_at_time:  $stf64_s:ident  $stf64_p:ident,  $stf64_t:ident, $stf64_v:ident $stf64_block:block,
        is_keyframed: $iskeyframe_s:ident  $iskeyframe_p:ident $iskeyframe_block:block,
        get_keyframes: $gkeyframes_s:ident $gkeyframes_p:ident $gkeyframes_block:block,
        clear_keyframes: $clr_s:ident      $clr_p:ident $clr_block:block,

        $($additional_fields:ident: $additional_fields_t:ty,)*
    }) => {
        #[derive(Default)]
        pub struct ParamsAdditionalFields {
            $( pub $additional_fields: $additional_fields_t, )*
        }
        pub struct $name {
            $( $str_field: $str_host_type, )*
            $( $bool_field: $bool_host_type, )*
            $( $f64_field: $f64_host_type, )*
            $( $i32_field: $i32_host_type, )*

            pub fields: ParamsAdditionalFields,
        }
        impl GyroflowPluginParams for $name {
            fn set_visible(&mut self, param: Params, visible: bool) -> $crate::PluginResult<()> {
                let mut $svis_s = &mut self.fields;
                let $svis_v = visible;
                match param {
                    $( Params::$str_enum => { let $svis_p = &mut self.$str_field; $svis_block }, )*
                    $( Params::$bool_enum => { let $svis_p = &mut self.$bool_field; $svis_block }, )*
                    $( Params::$f64_enum => { let $svis_p = &mut self.$f64_field; $svis_block }, )*
                    $( Params::$i32_enum => { let $svis_p = &mut self.$i32_field; $svis_block }, )*
                    _ => Ok(()),
                }
            }
            fn get_string(&self, param: Params) -> $crate::PluginResult<String> {
                let $gstr_s = &self.fields;
                match param {
                    $( Params::$str_enum => { let $gstr_p = &self.$str_field; $gstr_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_string(&mut self, param: Params, value: &str) -> $crate::PluginResult<()> {
                let mut $sstr_s = &mut self.fields;
                match param {
                    $( Params::$str_enum => { let $sstr_p = &mut self.$str_field; let $sstr_v = value; $sstr_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn get_bool(&self, param: Params) -> $crate::PluginResult<bool> {
                let $gbool_s = &self.fields;
                match param {
                    $( Params::$bool_enum => { let $gbool_p = &self.$bool_field; $gbool_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_bool(&mut self, param: Params, value: bool) -> $crate::PluginResult<()> {
                let mut $sbool_s = &mut self.fields;
                match param {
                    $( Params::$bool_enum => { let $sbool_p = &mut self.$bool_field; let $sbool_v = value; $sbool_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn get_f64(&self, param: Params) -> $crate::PluginResult<f64> {
                let $gf64_s = &self.fields;
                match param {
                    $( Params::$f64_enum => { let $gf64_p = &self.$f64_field; $gf64_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_f64(&mut self, param: Params, value: f64) -> $crate::PluginResult<()> {
                let mut $sf64_s = &mut self.fields;
                match param {
                    $( Params::$f64_enum => { let $sf64_p = &mut self.$f64_field; let $sf64_v = value; $sf64_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn get_i32(&self, param: Params) -> $crate::PluginResult<i32> {
                let $gi32_s = &self.fields;
                match param {
                    $( Params::$i32_enum => { let $gi32_p = &self.$i32_field; $gi32_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_i32(&mut self, param: Params, value: i32) -> $crate::PluginResult<()> {
                let mut $si32_s = &mut self.fields;
                match param {
                    $( Params::$i32_enum => { let $si32_p = &mut self.$i32_field; let $si32_v = value; $si32_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_label(&mut self, param: Params, label: &str) -> $crate::PluginResult<()> {
                let mut $slabel_s = &mut self.fields;
                let $slabel_v = label;
                match param {
                    $( Params::$str_enum  => { let $slabel_p = &mut self.$str_field;  $slabel_block }, )*
                    $( Params::$bool_enum => { let $slabel_p = &mut self.$bool_field; $slabel_block }, )*
                    $( Params::$f64_enum  => { let $slabel_p = &mut self.$f64_field;  $slabel_block }, )*
                    $( Params::$i32_enum  => { let $slabel_p = &mut self.$i32_field;  $slabel_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_hint(&mut self, param: Params, hint: &str) -> $crate::PluginResult<()> {
                let mut $shint_s = &mut self.fields;
                let $shint_v = hint;
                match param {
                    $( Params::$str_enum  => { let $shint_p = &mut self.$str_field;  $shint_block }, )*
                    $( Params::$bool_enum => { let $shint_p = &mut self.$bool_field; $shint_block }, )*
                    $( Params::$f64_enum  => { let $shint_p = &mut self.$f64_field;  $shint_block }, )*
                    $( Params::$i32_enum  => { let $shint_p = &mut self.$i32_field;  $shint_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_enabled(&mut self, param: Params, enabled: bool) -> $crate::PluginResult<()> {
                let mut $sen_s = &mut self.fields;
                let $sen_v = enabled;
                match param {
                    $( Params::$str_enum  => { let $sen_p = &mut self.$str_field;  $sen_block }, )*
                    $( Params::$bool_enum => { let $sen_p = &mut self.$bool_field; $sen_block }, )*
                    $( Params::$f64_enum  => { let $sen_p = &mut self.$f64_field;  $sen_block }, )*
                    $( Params::$i32_enum  => { let $sen_p = &mut self.$i32_field;  $sen_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn get_f64_at_time(&self, param: Params, time: TimeType) -> $crate::PluginResult<f64> {
                let $gtf64_s = &self.fields;
                match param {
                    $( Params::$f64_enum => { let $gtf64_p = &self.$f64_field; let $gtf64_t = time; $gtf64_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn get_bool_at_time(&self, param: Params, time: TimeType) -> $crate::PluginResult<bool> {
                let $gtbool_s = &self.fields;
                match param {
                    $( Params::$bool_enum => { let $gtbool_p = &self.$bool_field; let $gtbool_t = time; $gtbool_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn clear_keyframes(&mut self, param: Params) -> $crate::PluginResult<()> {
                let mut $clr_s = &mut self.fields;
                match param {
                    $( Params::$f64_enum => { let $clr_p = &mut self.$f64_field; $clr_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn is_keyframed(&self, param: Params) -> bool {
                let $iskeyframe_s = &self.fields;
                match param {
                    $( Params::$f64_enum => { let $iskeyframe_p = &self.$f64_field; $iskeyframe_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn get_keyframes(&self, param: Params) -> Vec<(TimeType, f64)> {
                let $gkeyframes_s = &self.fields;
                match param {
                    $( Params::$f64_enum => { let $gkeyframes_p = &self.$f64_field; $gkeyframes_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
            fn set_f64_at_time(&mut self, param: Params, time: TimeType, value: f64) -> $crate::PluginResult<()> {
                let mut $stf64_s = &mut self.fields;
                match param {
                    $( Params::$f64_enum => { let $stf64_p = &mut self.$f64_field; let $stf64_t = time; let $stf64_v = value; $stf64_block }, )*
                    _ => panic!("Wrong parameter type"),
                }
            }
        }
    };
}
