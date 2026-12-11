// SPDX-License-Identifier: GPL-3.0-or-later

use gyroflow_plugin_base::{filesystem, serde_json};
use serde_json::Value;
use std::{collections::{HashMap, hash_map::Entry}, fs, io, path::{Path, PathBuf}, time::UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolveFailure {
    NotAbsolute,
    InputNotFound,
    InputNotFile,
    InputIoError,
    AgencyReadError,
    AgencyInvalidJson,
    AgencyVerifyMismatch,
    AgencyTargetMismatch,
    AgencySourceMissing,
    AgencyMetadataMismatch,
    ProjectNotFound,
    ProjectReadError,
    ProjectInvalidJson,
    #[cfg(target_os = "windows")]
    SharedLookupMiss,
}

impl ResolveFailure {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::NotAbsolute => "not_absolute",
            Self::InputNotFound => "input_not_found",
            Self::InputNotFile => "input_not_file",
            Self::InputIoError => "input_io_error",
            Self::AgencyReadError => "agency_read_error",
            Self::AgencyInvalidJson => "agency_invalid_json",
            Self::AgencyVerifyMismatch => "agency_verify_mismatch",
            Self::AgencyTargetMismatch => "agency_target_mismatch",
            Self::AgencySourceMissing => "agency_source_missing",
            Self::AgencyMetadataMismatch => "agency_metadata_mismatch",
            Self::ProjectNotFound => "project_not_found",
            Self::ProjectReadError => "project_read_error",
            Self::ProjectInvalidJson => "project_invalid_json",
            #[cfg(target_os = "windows")]
            Self::SharedLookupMiss => "shared_lookup_miss",
        }
    }
}

#[derive(Debug)]
enum ResolveError {
    Definitive(ResolveFailure),
    Transient(ResolveFailure),
}

impl From<ResolveFailure> for ResolveError {
    fn from(failure: ResolveFailure) -> Self { Self::Definitive(failure) }
}

fn io_failure(error: io::Error, missing: ResolveFailure, failed: ResolveFailure) -> ResolveError {
    if error.kind() == io::ErrorKind::NotFound { missing.into() }
    else { ResolveError::Transient(failed) }
}

pub(crate) struct Lookup<'a> {
    pub(crate) project: Option<&'a str>,
    pub(crate) first_failure: Option<ResolveFailure>,
    pub(crate) retry_pending: bool,
}

#[derive(Default)]
pub(crate) struct State {
    stopped: bool,
    adopted_project: Option<String>,
    candidates: HashMap<String, Option<String>>,
    transient_attempts: HashMap<String, u8>,
}

impl State {
    #[cfg(test)]
    fn candidate(&mut self, input: &str) -> Option<&str> {
        self.lookup(input).project
    }

    pub(crate) fn lookup(&mut self, input: &str) -> Lookup<'_> {
        self.lookup_with(input, resolve)
    }

    fn lookup_with(&mut self, input: &str, resolve: impl FnOnce(&str) -> Result<String, ResolveError>) -> Lookup<'_> {
        const MAX_RETRIES: u8 = 3;
        let mut result = Lookup { project: None, first_failure: None, retry_pending: false };
        if self.stopped || input.is_empty() { return result; }

        match self.candidates.entry(input.to_owned()) {
            Entry::Occupied(entry) => result.project = entry.into_mut().as_deref(),
            Entry::Vacant(entry) => match resolve(input) {
                Ok(project) => {
                    self.transient_attempts.remove(input);
                    result.project = entry.insert(Some(project)).as_deref();
                }
                Err(ResolveError::Transient(failure)) if cfg!(target_os = "macos") => {
                    let attempts = self.transient_attempts.entry(input.to_owned()).or_default();
                    if *attempts == 0 { result.first_failure = Some(failure); }
                    if *attempts < MAX_RETRIES {
                        *attempts += 1;
                        result.retry_pending = true;
                    } else {
                        self.transient_attempts.remove(input);
                        entry.insert(None);
                    }
                }
                Err(ResolveError::Definitive(failure) | ResolveError::Transient(failure)) => {
                    if self.transient_attempts.remove(input).is_none() {
                        result.first_failure = Some(failure);
                    }
                    entry.insert(None);
                }
            },
        }
        result
    }

    pub(crate) fn needs_source_bootstrap(&self) -> bool {
        !self.stopped && self.candidates.is_empty()
    }

    pub(crate) fn is_stopped(&self) -> bool { self.stopped }

    pub(crate) fn adopted(&mut self, project: &str) {
        if cfg!(target_os = "macos") {
            self.adopted_project = Some(project.to_owned());
        } else {
            self.stop();
        }
    }

    pub(crate) fn matches_adopted(&self, project: &str) -> bool {
        self.adopted_project.as_deref() == Some(project)
    }

    pub(crate) fn stop(&mut self) {
        self.stopped = true;
        self.adopted_project = None;
        self.candidates.clear();
        self.transient_attempts.clear();
    }
}

fn local_path(value: &str) -> Option<PathBuf> {
    let path = PathBuf::from(filesystem::url_to_path(value));
    path.is_absolute().then_some(path)
}

fn canonical_json(mut value: Value) -> Option<Vec<u8>> {
    // The workspace may enable serde_json's preserve_order feature through another crate.
    value.sort_all_objects();
    serde_json::to_vec(&value).ok()
}

#[cfg(target_os = "windows")]
fn md5_hex(bytes: &[u8]) -> Option<String> {
    use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_MD5_ALG_HANDLE};
    let mut digest = [0u8; 16];
    unsafe { BCryptHash(BCRYPT_MD5_ALG_HANDLE, None, bytes, &mut digest) }.ok().ok()?;
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(target_os = "macos")]
fn md5_hex(bytes: &[u8]) -> Option<String> {
    #[link(name = "System")]
    unsafe extern "C" {
        fn CC_MD5(data: *const std::ffi::c_void, length: u32, digest: *mut u8) -> *mut u8;
    }
    let length = u32::try_from(bytes.len()).ok()?;
    let mut digest = [0u8; 16];
    if unsafe { CC_MD5(bytes.as_ptr().cast(), length, digest.as_mut_ptr()) }.is_null() { return None; }
    Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn md5_hex(_bytes: &[u8]) -> Option<String> { None }

fn metadata_matches(metadata: &fs::Metadata, sidecar: &Value, size: &str, modified: &str) -> Result<bool, ResolveError> {
    if !metadata.is_file() || Some(metadata.len()) != sidecar.get(size).and_then(Value::as_u64) {
        return Ok(false);
    }
    let modified_time = metadata.modified()
        .map_err(|error| io_failure(error, ResolveFailure::AgencyMetadataMismatch, ResolveFailure::AgencyMetadataMismatch))?;
    Ok(modified_time.duration_since(UNIX_EPOCH).ok().map(|duration| duration.as_secs())
        .is_some_and(|seconds| Some(seconds) == sidecar.get(modified).and_then(Value::as_u64)))
}

fn has_nyg1_gyro(source: &Path, size: u64) -> bool {
    use gyroflow_plugin_base::gyroflow_core::telemetry_parser::{InputOptions, niyien::NiYienTelemetry, tags_impl::GroupId};

    let Some(ext) = source.extension().and_then(|e| e.to_str()) else { return false; };
    if !NiYienTelemetry::possible_extensions().iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return false;
    }
    // Probe only the embedded track. A generic metadata or sidecar match must not bind a clip.
    let Ok(mut file) = fs::File::open(source) else { return false; };
    let mut parser = NiYienTelemetry::default();
    let options = InputOptions { probe_only: true, ..Default::default() };
    let Ok(samples) = parser.parse(&mut file, size as usize, |_| {}, Default::default(), options) else { return false; };
    parser.has_accurate_timestamps() && samples.iter().any(|s| {
        s.tag_map.as_ref().is_some_and(|tags| tags.contains_key(&GroupId::Gyroscope))
    })
}

fn resolve(input: &str) -> Result<String, ResolveError> {
    use ResolveFailure::*;
    let input_path = local_path(input).ok_or(NotAbsolute)?;
    let input_metadata = fs::metadata(&input_path).map_err(|error| io_failure(error, InputNotFound, InputIoError))?;
    if !input_metadata.is_file() { return Err(InputNotFile.into()); }
    let agency_path = input_path.with_extension("agency");
    let (source, source_size) = match fs::metadata(&agency_path) {
        Ok(metadata) if metadata.is_file() => {
            let bytes = fs::read(&agency_path).map_err(|error| io_failure(error, AgencyReadError, AgencyReadError))?;
            let sidecar: Value = serde_json::from_slice(&bytes).map_err(|_| AgencyInvalidJson)?;
            let data = sidecar.get("data").filter(|data| data.is_object()).ok_or(AgencyInvalidJson)?;
            let digest = canonical_json(data.clone()).and_then(|data| md5_hex(&data)).ok_or(AgencyVerifyMismatch)?;
            if Some(digest.as_str()) != sidecar.get("verify").and_then(Value::as_str) {
                return Err(AgencyVerifyMismatch.into());
            }
            let target = data.get("target_path").and_then(Value::as_str).ok_or(AgencyTargetMismatch)?;
            let target = agency_path.parent().ok_or(AgencyTargetMismatch)?.join(filesystem::url_to_path(target));
            let canonicalize = |path: &Path| {
                fs::canonicalize(path).map_err(|error| io_failure(error, AgencyTargetMismatch, AgencyTargetMismatch))
            };
            if canonicalize(&target)? != canonicalize(&input_path)? { return Err(AgencyTargetMismatch.into()); }
            let source = data.get("source_path").and_then(Value::as_str).and_then(local_path).ok_or(AgencySourceMissing)?;
            let source_metadata = fs::metadata(&source).map_err(|error| io_failure(error, AgencySourceMissing, AgencyMetadataMismatch))?;
            if !metadata_matches(&source_metadata, &sidecar, "source_size", "source_modifyTime")?
                || !metadata_matches(&input_metadata, &sidecar, "target_size", "target_modifyTime")? {
                return Err(AgencyMetadataMismatch.into());
            }
            (source, source_metadata.len())
        }
        Ok(_) => return Err(AgencyReadError.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (input_path, input_metadata.len()),
        Err(error) => return Err(io_failure(error, AgencyReadError, AgencyReadError)),
    };
    let project_path = source.with_extension("gyroflow");
    let metadata = match fs::metadata(&project_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound && has_nyg1_gyro(&source, source_size) => {
            return Ok(source.to_string_lossy().into_owned());
        }
        Err(error) => return Err(io_failure(error, ProjectNotFound, ProjectReadError)),
    };
    if !metadata.is_file() { return Err(ProjectReadError.into()); }
    let bytes = fs::read(&project_path).map_err(|error| io_failure(error, ProjectNotFound, ProjectReadError))?;
    let project: Value = serde_json::from_slice(&bytes).map_err(|_| ProjectInvalidJson)?;
    if !project.is_object() { return Err(ProjectInvalidJson.into()); }
    // On macOS only the validated exact path is eligible, even if it disappears after the read.
    #[cfg(target_os = "macos")]
    return Ok(project_path.to_string_lossy().into_owned());
    #[cfg(target_os = "windows")]
    gyroflow_plugin_base::GyroflowPluginBase::get_project_path(source.to_str().ok_or(SharedLookupMiss)?)
        .ok_or(SharedLookupMiss.into())
}

#[cfg(all(test, any(target_os = "windows", target_os = "macos")))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/jianying-autoload-tests")
            .join(format!("{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&folder).unwrap();
        fs::canonicalize(folder).unwrap()
    }

    fn project_for(source: &Path, videofile: &str) -> PathBuf {
        let project = source.with_extension("gyroflow");
        fs::write(&project, serde_json::to_vec(&serde_json::json!({"videofile": videofile})).unwrap()).unwrap();
        project
    }

    fn sidecar_for(input: &Path, source: &Path) -> Value {
        let data = serde_json::json!({"target_path": input.file_name().unwrap().to_str().unwrap(), "source_path": source.to_str().unwrap()});
        let source_metadata = fs::metadata(source).unwrap();
        let target_metadata = fs::metadata(input).unwrap();
        serde_json::json!({
            "verify": md5_hex(&canonical_json(data.clone()).unwrap()).unwrap(), "data": data,
            "source_size": source_metadata.len(), "target_size": target_metadata.len(),
            "source_modifyTime": source_metadata.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            "target_modifyTime": target_metadata.modified().unwrap().duration_since(UNIX_EPOCH).unwrap().as_secs()
        })
    }

    #[test]
    fn jianying_autoload_canonical_data_and_known_md5_vectors() {
        assert_eq!(md5_hex(b"").as_deref(), Some("d41d8cd98f00b204e9800998ecf8427e"));
        assert_eq!(md5_hex(b"abc").as_deref(), Some("900150983cd24fb0d6963f7d28e17f72"));
        let data = serde_json::from_str(r#"{"z":{"b":2,"a":1},"a":"中文"}"#).unwrap();
        let bytes = canonical_json(data).unwrap();
        assert_eq!(bytes, "{\"a\":\"中文\",\"z\":{\"a\":1,\"b\":2}}".as_bytes());
        // This digest was independently calculated from the fixed UTF-8 bytes with Python hashlib.
        assert_eq!(md5_hex(&bytes).as_deref(), Some("85a642c381409f0c7bd1a2b6b0f83b97"));
    }

    #[test]
    fn jianying_autoload_direct_file_url_and_empty_retry() {
        let folder = fixture("direct-url");
        let source = folder.join("原片 空格.MP4");
        fs::write(&source, b"source").unwrap();
        let project = project_for(&source, &filesystem::path_to_url(source.to_str().unwrap()));
        let mut state = State::default();
        assert!(state.candidate("").is_none());
        let source_url = filesystem::path_to_url(source.to_str().unwrap());
        assert!(source_url.starts_with("file:///"));
        assert!(source_url.contains("%20"));
        let candidate = state.candidate(&source_url).expect("The exact project for the file URL must resolve");
        // A file URL preserves the source identity across native path representations.
        assert_eq!(fs::canonicalize(candidate).unwrap(), fs::canonicalize(project).unwrap());
    }

    #[test]
    #[ignore = "requires GYROFLOW_NYG1_FIXTURE pointing to telemetry-parser/tests/fixtures/nyg1_dcs5_lut_estab.mp4"]
    fn jianying_autoload_nyg1_video_and_proxy_prefer_exact_project() {
        let folder = fixture("nyg1");
        let source = folder.join("camera.MOV");
        fs::copy(std::env::var_os("GYROFLOW_NYG1_FIXTURE").unwrap(), &source).unwrap();
        let proxy = folder.join("proxy.mp4");
        fs::write(&proxy, b"proxy").unwrap();
        let agency = sidecar_for(&proxy, &source);
        fs::write(proxy.with_extension("agency"), serde_json::to_vec(&agency).unwrap()).unwrap();
        let input = source.to_str().unwrap();
        assert_eq!(State::default().candidate(input), Some(input));
        assert_eq!(State::default().candidate(proxy.to_str().unwrap()), Some(input));
        let project = project_for(&source, input);
        assert_eq!(State::default().candidate(input), project.to_str());
        fs::write(&project, b"invalid").unwrap();
        assert!(State::default().candidate(input).is_none());
    }

    #[test]
    fn jianying_autoload_requires_exact_readable_project() {
        let folder = fixture("exact-only");
        let source = folder.join("clip.mp4");
        let other = folder.join("other.mp4");
        fs::write(&source, b"source").unwrap();
        fs::write(&other, b"other").unwrap();
        fs::write(folder.join("clip-final.gyroflow"), serde_json::to_vec(&serde_json::json!({"videofile": source})).unwrap()).unwrap();
        assert!(State::default().candidate(source.to_str().unwrap()).is_none());
        let project = project_for(&source, other.to_str().unwrap());
        assert_eq!(State::default().candidate(source.to_str().unwrap()), project.to_str());
        for invalid in [b"invalid JSON".as_slice(), b"null", b"[]"] {
            fs::write(&project, invalid).unwrap();
            assert!(State::default().candidate(source.to_str().unwrap()).is_none());
        }
    }

    #[test]
    fn jianying_autoload_same_name_project_survives_media_move() {
        let folder = fixture("moved-media");
        let source = folder.join("原片 空格.MOV");
        fs::write(&source, b"moved source").unwrap();
        let missing = folder.join("old location").join(source.file_name().unwrap());
        assert!(!missing.exists());
        let project = project_for(&source, &filesystem::path_to_url(missing.to_str().unwrap()));
        let before = fs::read(&project).unwrap();
        let source_url = filesystem::path_to_url(source.to_str().unwrap());
        let mut state = State::default();
        let candidate = state.candidate(&source_url).expect("The moved media's exact project must resolve");
        assert_eq!(fs::canonicalize(candidate).unwrap(), fs::canonicalize(&project).unwrap());
        assert_eq!(gyroflow_plugin_base::GyroflowPluginBase::get_project_path(source.to_str().unwrap()),
                   Some(project.to_str().unwrap().to_owned()));
        assert_eq!(fs::read(&project).unwrap(), before);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn jianying_autoload_can_restore_its_project_after_a_host_reset() {
        let mut state = State::default();
        let source = "/owned/clip.mov";
        let project = "/owned/clip.gyroflow";
        let other_source = "/owned/other.mov";
        let other_project = "/owned/other.gyroflow";
        assert_eq!(state.lookup_with(source, |_| Ok(project.to_owned())).project, Some(project));
        state.adopted(project);
        assert!(state.matches_adopted(project));
        assert_eq!(state.lookup_with(source, |_| panic!("cached project")).project, Some(project));
        assert_eq!(state.lookup_with(other_source, |_| Ok(other_project.to_owned())).project, Some(other_project));
        assert!(!state.matches_adopted(other_project));

        state.stop();
        assert!(!state.matches_adopted(project));
        assert!(state.lookup_with(source, |_| panic!("autoload stopped")).project.is_none());
    }

    #[test]
    fn jianying_autoload_caches_each_nonempty_source_and_stops() {
        let folder = fixture("cache");
        let first = folder.join("first.mp4");
        let second = folder.join("second.mp4");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let mut state = State::default();
        assert!(state.candidate(first.to_str().unwrap()).is_none());
        project_for(&first, first.to_str().unwrap());
        let second_project = project_for(&second, second.to_str().unwrap());
        assert_eq!(state.candidate(second.to_str().unwrap()), second_project.to_str());
        assert!(state.candidate(first.to_str().unwrap()).is_none());
        fs::write(&second_project, b"now invalid").unwrap();
        assert_eq!(state.candidate(second.to_str().unwrap()), second_project.to_str());
        state.stop();
        assert!(state.candidate(second.to_str().unwrap()).is_none());
        assert!(state.candidates.is_empty());
    }

    #[test]
    fn jianying_autoload_reports_definitive_missing_project_once() {
        let folder = fixture("missing-project");
        let source = folder.join("clip.mp4");
        fs::write(&source, b"source").unwrap();
        let input = source.to_str().unwrap();
        let mut state = State::default();
        let missing = state.lookup(input);
        assert_eq!(missing.first_failure, Some(ResolveFailure::ProjectNotFound));
        assert!(!missing.retry_pending && missing.project.is_none());
        project_for(&source, input);
        let cached = state.lookup(input);
        assert!(cached.first_failure.is_none() && cached.project.is_none() && !cached.retry_pending);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn jianying_autoload_retries_transient_io_until_success_or_limit() {
        let permission_denied = |_: &str| Err(io_failure(io::ErrorKind::PermissionDenied.into(),
            ResolveFailure::ProjectNotFound, ResolveFailure::ProjectReadError));
        let mut state = State::default();
        let first = state.lookup_with("/retry.mp4", permission_denied);
        assert_eq!(first.first_failure, Some(ResolveFailure::ProjectReadError));
        assert!(first.retry_pending && first.project.is_none());
        let recovered = state.lookup_with("/retry.mp4", |_| Ok("/retry.gyroflow".into()));
        assert_eq!(recovered.project, Some("/retry.gyroflow"));
        assert!(recovered.first_failure.is_none() && !recovered.retry_pending);

        for attempt in 0..4 {
            let result = state.lookup_with("/unavailable.mp4", permission_denied);
            assert_eq!(result.retry_pending, attempt < 3);
            assert_eq!(result.first_failure.is_some(), attempt == 0);
            assert!(result.project.is_none());
        }
        let cached = state.lookup_with("/unavailable.mp4", |_| panic!("transient budget was exhausted"));
        assert!(cached.project.is_none() && cached.first_failure.is_none() && !cached.retry_pending);
    }

    #[test]
    fn jianying_autoload_validates_proxy_sidecar_and_metadata() {
        let folder = fixture("agency");
        let source = folder.join("原片.MP4");
        let input = folder.join("proxy.mp4");
        fs::write(&source, b"original source").unwrap();
        fs::write(&input, b"proxy").unwrap();
        let project = project_for(&source, source.to_str().unwrap());
        let sidecar = sidecar_for(&input, &source);
        let sidecar_path = input.with_extension("agency");
        fs::write(&sidecar_path, serde_json::to_vec(&sidecar).unwrap()).unwrap();
        assert_eq!(State::default().candidate(input.to_str().unwrap()), project.to_str());
        for field in ["source_size", "target_size", "source_modifyTime", "target_modifyTime"] {
            let mut changed = sidecar.clone();
            changed[field] = (changed[field].as_u64().unwrap() + 1).into();
            fs::write(&sidecar_path, serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(State::default().candidate(input.to_str().unwrap()).is_none(), "{field}");
        }
        let mut changed = sidecar.clone();
        changed["verify"] = "00000000000000000000000000000000".into();
        fs::write(&sidecar_path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(State::default().candidate(input.to_str().unwrap()).is_none());
        let other = folder.join("other-proxy.mp4");
        fs::write(&other, b"proxy").unwrap();
        let mut changed = sidecar;
        changed["data"]["target_path"] = "other-proxy.mp4".into();
        changed["verify"] = md5_hex(&canonical_json(changed["data"].clone()).unwrap()).unwrap().into();
        fs::write(&sidecar_path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(State::default().candidate(input.to_str().unwrap()).is_none());
    }

    #[test]
    fn jianying_autoload_present_invalid_sidecar_prevents_direct_fallback() {
        let folder = fixture("invalid-agency");
        let source = folder.join("clip.mp4");
        fs::write(&source, b"source").unwrap();
        project_for(&source, source.to_str().unwrap());
        fs::write(source.with_extension("agency"), b"invalid JSON").unwrap();
        assert!(State::default().candidate(source.to_str().unwrap()).is_none());
    }
}
