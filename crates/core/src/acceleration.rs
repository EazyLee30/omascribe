//! Test signed optional runtimes locally before selecting them for writing jobs.
use crate::{
    components,
    inference::{Backend, LaunchSpec, SelectorEnv},
    preferences::Preferences,
    Engine,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::Path,
    process::Command,
    sync::{atomic::Ordering, Arc, OnceLock},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct State {
    status: Status,
    failed_requests: u64,
    hardware: Option<(Instant, String)>,
    nonce: String,
}
#[derive(Debug, Default, Clone, Serialize)]
pub struct Status {
    pub state: String,
    pub component_id: Option<String>,
    pub version: Option<String>,
    pub reason: Option<String>,
    pub report: Option<Report>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trial {
    pub startup_ms: u64,
    pub requests_ms: Vec<u64>,
    pub total_ms: u64,
    pub peak_rss_mib: Option<u64>,
    pub runtime_gpu_buffer_mib: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub cpu: Trial,
    pub gpu: Trial,
    pub faster: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Certificate {
    schema: u32,
    component_id: String,
    version: String,
    device: String,
    binding: String,
    report: Report,
}
fn certificate_path(engine: &Engine) -> std::path::PathBuf {
    engine.root.join("accelerators/active.json")
}
fn read_certificate(engine: &Engine) -> Result<Certificate> {
    let mut data = Vec::new();
    fs::File::open(certificate_path(engine))?
        .take(16_385)
        .read_to_end(&mut data)?;
    if data.len() > 16_384 {
        bail!("Invalid acceleration certificate");
    }
    Ok(serde_json::from_slice(&data)?)
}

struct CpuBaseline {
    executable: crate::inference_cache::RuntimeReceipt,
    build_info: crate::inference_cache::RuntimeReceipt,
    identity: Value,
}
impl CpuBaseline {
    fn observe(engine: &Engine, refresh: bool) -> Result<Self> {
        let directory = engine.runtime_dir.join("llama");
        let entry = directory.join(crate::platform::executable("llama-server"));
        let info = directory.join("build-info.json");
        // Check both files before a cold executable receipt can return pending.
        for (path, maximum) in [(&entry, 256 * 1024 * 1024), (&info, 64 * 1024)] {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.file_type().is_file() || metadata.len() > maximum {
                bail!("CPU baseline files must be regular and within their size limits");
            }
        }
        let receipt = |path: &Path, maximum| {
            if refresh {
                engine.inference_fingerprints.refresh_bounded(path, maximum)
            } else {
                engine
                    .inference_fingerprints
                    .current_checked(path)?
                    .context("runtime:verification-required")
            }
        };
        let executable = receipt(&entry, 256 * 1024 * 1024)?;
        let build_info = receipt(&info, 64 * 1024)?;
        let identity = json!({"directory":directory,"executable":executable.digest(),
            "build_info":build_info.digest()});
        let baseline = Self {
            executable,
            build_info,
            identity,
        };
        baseline.check_current()?;
        Ok(baseline)
    }
    fn check_current(&self) -> Result<()> {
        self.executable.check_current()?;
        self.build_info.check_current()
    }
}

/// Admission only; UI/status selection must never hash a cold CPU baseline.
pub(crate) fn refresh_cpu_baseline_for_selection(
    engine: &Engine,
    prefs: &Preferences,
) -> Result<()> {
    if prefs.inference_backend != "auto"
        || !cfg!(any(target_os = "windows", target_os = "linux"))
        || !read_certificate(engine).is_ok_and(|c| c.schema == 2 && c.report.faster)
    {
        return Ok(());
    }
    let check = || -> Result<()> {
        if engine.note_cancel.load(Ordering::SeqCst) || engine.maintenance.load(Ordering::SeqCst) {
            return Err(crate::model_integrity::VerificationCancelled.into());
        }
        Ok(())
    };
    check()?;
    let observation = CpuBaseline::observe(engine, true);
    check()?;
    if observation.is_err() {
        invalidate_selection(engine);
    }
    Ok(())
}
fn invalidate_selection(engine: &Engine) {
    let mut state = engine.acceleration.lock().unwrap();
    state.status.state = "test_required".into();
    state.status.reason = Some("configuration_or_driver_changed".into());
    let _ = fs::remove_file(certificate_path(engine));
}
/// Caller owns config_lock and has excluded tests/leases. This helper never
/// reacquires that gate or discards another installed version's authorization.
pub(crate) fn forget_component(engine: &Engine, id: &str, version: &str) -> Result<()> {
    let path = certificate_path(engine);
    let certificate = (|| -> Result<Certificate> {
        if !fs::symlink_metadata(&path)?.file_type().is_file() {
            bail!("Acceleration certificate is not a regular file");
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)?
            .take(16_385)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 16_384 {
            bail!("Invalid acceleration certificate");
        }
        Ok(serde_json::from_slice(&bytes)?)
    })()
    .ok();
    let matching = certificate
        .as_ref()
        .is_some_and(|c| c.component_id == id && c.version == version);
    if matching {
        fs::remove_file(path)?;
    }
    let mut state = engine.acceleration.lock().unwrap();
    if state.status.component_id.as_deref() == Some(id)
        && (state.status.version.as_deref() == Some(version)
            || state.status.version.is_none() && matching)
    {
        state.status = Status::default();
    }
    Ok(())
}
fn hash(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}
fn stamp(path: &Path) -> Result<Value> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        bail!("Runtime files must be regular files");
    }
    Ok(json!([
        path,
        metadata.len(),
        metadata
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
            .to_string()
    ]))
}
fn hardware_key(engine: &Engine) -> Result<String> {
    {
        let state = engine.acceleration.lock().unwrap();
        if let Some((at, key)) = &state.hardware {
            if at.elapsed() < Duration::from_secs(30) {
                return Ok(key.clone());
            }
        }
    }
    let inventory = crate::hardware::detect(&engine.root, &engine.runtime_dir);
    if inventory.status != "detected" || inventory.devices.is_empty() {
        bail!("Hardware probe unavailable");
    }
    let mut state = engine.acceleration.lock().unwrap();
    if state.nonce.is_empty() {
        state.nonce = uuid::Uuid::new_v4().to_string();
    }
    let key = inventory_key(&inventory, &state.nonce)?;
    state.hardware = Some((Instant::now(), key.clone()));
    Ok(key)
}

fn inventory_key(inventory: &crate::hardware::GpuInventory, nonce: &str) -> Result<String> {
    // A Linux module version or boot ID does not identify Mesa/Vulkan/CUDA
    // userspace. Older helpers likewise supply no provenance. Keep those
    // certificates local to this app session until actual userspace identity is
    // available; a nonempty diagnostic string alone must not authorize reuse.
    let persistent = inventory.driver_identity.as_deref() == Some("dxgi_adapter_version")
        && !inventory.devices.is_empty()
        && inventory.devices.iter().all(|d| {
            d.driver_version
                .as_ref()
                .is_some_and(|version| !version.trim().is_empty())
        });
    let devices: Vec<_> = inventory
        .devices
        .iter()
        .map(|d| {
            json!([
                d.local_id,
                d.vendor_id,
                d.device_id,
                d.driver,
                d.driver_version
            ])
        })
        .collect();
    hash(&(
        "driver-provenance-v2",
        &inventory.driver_identity,
        inventory.cuda_driver_version,
        devices,
        (!persistent).then_some(nonce),
    ))
}
fn binding(
    engine: &Engine,
    prefs: &Preferences,
    component: &components::Component,
    directory: &Path,
    device: &str,
    selectors: &SelectorEnv,
) -> Result<String> {
    let prepared = prepare_binding(engine, prefs, component, directory, device, |id| {
        engine.cached_model(id)
    })?;
    prepared.after_capture(selectors)
}

struct PreparedBinding<'a> {
    engine: &'a Engine,
    component: &'a components::Component,
    directory: &'a Path,
    receipt: crate::model_integrity::Receipt,
    cpu_baseline: CpuBaseline,
    configuration: Value,
}

impl PreparedBinding<'_> {
    fn after_capture(self, selectors: &SelectorEnv) -> Result<String> {
        // An explicit library read can be substantial. Keep the one receipt
        // and configuration, but do not extend their validity across changes
        // observed while capturing drivers. No second model-cache lookup or
        // second driver capture is needed.
        self.receipt.check_current()?;
        self.cpu_baseline.check_current()?;
        components::exact_directory(self.component, self.directory)?;
        let files = self
            .component
            .files
            .iter()
            .map(|file| stamp(&self.directory.join(&file.name)))
            .collect::<Result<Vec<_>>>()?;
        if self.configuration["files"] != json!(files)
            || self.configuration["hardware"] != hardware_key(self.engine)?
        {
            bail!("Acceleration configuration changed; test again");
        }
        configuration_binding(&self.configuration, selectors)
    }
}

fn prepare_binding<'a>(
    engine: &'a Engine,
    prefs: &Preferences,
    component: &'a components::Component,
    directory: &'a Path,
    device: &str,
    cached_model: impl FnOnce(&str) -> Result<Option<crate::model_integrity::Receipt>>,
) -> Result<PreparedBinding<'a>> {
    let model = crate::models::model(&prefs.llm_model)?;
    if model.format != "gguf" {
        bail!("Optional GPU runtimes require a GGUF model");
    }
    components::exact_directory(component, directory)?;
    let files: Vec<_> = component
        .files
        .iter()
        .map(|f| stamp(&directory.join(&f.name)))
        .collect::<Result<_>>()?;
    let receipt = cached_model(&prefs.llm_model)?.context("model:verification-required")?;
    let cpu_baseline = CpuBaseline::observe(engine, false)?;
    let configuration = json!({"schema":3,"hardware":hardware_key(engine)?,"verified_model":receipt.fingerprint(),
        "cpu_baseline":cpu_baseline.identity,
        "archive":component.archive.sha256,"files":files,"device":device,"threads":prefs.threads,"context":prefs.context_size,
        "mode":prefs.resource_mode,"budget":crate::inference::budget_mib(prefs)});
    Ok(PreparedBinding {
        engine,
        component,
        directory,
        receipt,
        cpu_baseline,
        configuration,
    })
}
fn configuration_binding(configuration: &Value, selectors: &SelectorEnv) -> Result<String> {
    selectors.ensure_driver_files_verified()?;
    // The inexpensive environment identity lives outside the cached hardware
    // inventory, so its thirty-second lifetime cannot conceal selector edits.
    // Keep the legacy private field name to preserve existing CUDA bindings;
    // the digest itself is now explicitly scoped to CUDA or Vulkan.
    hash(&json!({"schema":3,"configuration":configuration,"cuda_selectors":selectors.digest()}))
}
fn backend(component: &components::Component) -> Result<Backend> {
    match component.backend.as_str() {
        "cuda" => Ok(Backend::Cuda),
        "vulkan" => Ok(Backend::Vulkan),
        _ => bail!("Component backend is not yet supported"),
    }
}
pub(crate) fn selected(engine: &Engine, prefs: &Preferences) -> Option<LaunchSpec> {
    // Explicit CPU/Metal/MLX choices never consult the optional component registry.
    if prefs.inference_backend != "auto" || !cfg!(any(target_os = "linux", target_os = "windows")) {
        return None;
    }
    selected_with(
        engine,
        prefs,
        |id, version| {
            components::installed_component(&engine.root, id, Some(version))
                .map(|(_, component, directory)| (component, directory))
        },
        |id| engine.cached_model(id),
        SelectorEnv::capture,
    )
}
fn selected_with(
    engine: &Engine,
    prefs: &Preferences,
    installed_component: impl FnOnce(&str, &str) -> Result<(components::Component, std::path::PathBuf)>,
    cached_model: impl FnOnce(&str) -> Result<Option<crate::model_integrity::Receipt>>,
    capture: impl FnOnce(Backend) -> SelectorEnv,
) -> Option<LaunchSpec> {
    let result = (|| -> Result<LaunchSpec> {
        let cert = read_certificate(engine)?;
        if cert.schema != 2 || !cert.report.faster {
            bail!("Acceleration has not passed local verification");
        }
        let (component, directory) = installed_component(&cert.component_id, &cert.version)?;
        let kind = backend(&component)?;
        let prepared = prepare_binding(
            engine,
            prefs,
            &component,
            &directory,
            &cert.device,
            cached_model,
        )?;
        let selectors = capture(kind);
        if prepared.after_capture(&selectors)? != cert.binding {
            bail!("Acceleration configuration changed; test again");
        }
        let mut state = engine.acceleration.lock().unwrap();
        state.status.version = Some(cert.version);
        state.status.state = "active".into();
        state.status.component_id = Some(cert.component_id);
        state.status.report = Some(cert.report);
        state.status.reason = None;
        Ok(LaunchSpec {
            backend: kind,
            directory,
            device: Some(cert.device),
            identity: cert.binding,
            selectors,
        })
    })();
    let verification_pending = result.as_ref().err().and_then(|error| {
        error.chain().find_map(|e| match e.to_string().as_str() {
            "model:verification-required" => Some("model_verification_required"),
            "runtime:verification-required" => Some("runtime_verification_required"),
            _ => None,
        })
    });
    if let Some(pending) = verification_pending {
        // UI/status restoration never hashes weights, and a cold process-local
        // cache must not destroy a previously measured component certificate.
        let mut state = engine.acceleration.lock().unwrap();
        state.status.state = pending.into();
        state.status.reason = Some(pending.into());
    } else if result.is_err() && certificate_path(engine).exists() {
        invalidate_selection(engine);
    }
    result.ok()
}
pub(crate) fn reject(engine: &Engine, reason: &str, request_failure: bool) {
    let mut state = engine.acceleration.lock().unwrap();
    let _ = fs::remove_file(certificate_path(engine));
    state.status.state = "cpu_fallback".into();
    state.status.reason = Some(reason.into());
    if request_failure {
        state.failed_requests = state.failed_requests.wrapping_add(1);
    }
}
/// Retry once after the lease rejects a GPU transport, preserving resource/cancel stops.
pub(crate) fn with_cpu_fallback<T>(
    engine: &Engine,
    mut operation: impl FnMut() -> Result<T>,
) -> Result<T> {
    let before = engine.acceleration.lock().unwrap().failed_requests;
    let metal_before = engine.inference_pool.metal_failed_requests();
    let result = operation();
    if result.is_err()
        && !result.as_ref().is_err_and(|error| {
            crate::inference_cache::integrity_error(error)
                || crate::model_integrity::is_cancelled(error)
                || error
                    .chain()
                    .any(|e| e.to_string().starts_with("model:integrity:"))
        })
        && !engine.note_cancel.load(Ordering::SeqCst)
        && (engine.acceleration.lock().unwrap().failed_requests != before
            || engine.inference_pool.metal_failed_requests() != metal_before)
    {
        engine.inference_pool.invalidate();
        return operation();
    }
    result
}
pub(crate) fn offloaded(log: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"offloaded [1-9][0-9]*/[0-9]+ layers to GPU").unwrap())
        .is_match(log)
}
fn device_tier(name: &str, devices: &[crate::hardware::GpuDevice]) -> u8 {
    let name = name.trim();
    let mut discrete = false;
    let mut integrated = false;
    for device in devices.iter().filter(|d| d.name.trim() == name) {
        match device.integrated {
            Some(false) => discrete = true,
            Some(true) => integrated = true,
            None => {}
        }
    }
    match (discrete, integrated) {
        (true, false) => 2,
        (false, true) => 0,
        _ => 1,
    }
}
fn choose_device(
    listing: &str,
    backend: Backend,
    required_mib: u64,
    devices: &[crate::hardware::GpuDevice],
) -> Result<String> {
    let prefix = match backend {
        Backend::Cuda => "CUDA",
        Backend::Vulkan => "Vulkan",
        _ => bail!("Unsupported GPU device"),
    };
    let pattern = regex::Regex::new(
        r"^\s*([A-Za-z]+[0-9]+):\s*(.*?)\s*\([0-9]+ MiB, ([0-9]+) MiB free\)\s*$",
    )?;
    listing
        .lines()
        .filter_map(|line| pattern.captures(line))
        .filter_map(|c| {
            let id = c[1].to_string();
            let free = c[3].parse::<u64>().ok()?;
            // Vulkan lists a hybrid laptop's iGPU (and software ICDs) with shared
            // system memory, which can exceed a discrete GPU's free VRAM.
            // Prefer known discrete (2) > unknown/unmatched (1) > known integrated (0).
            let tier = device_tier(&c[2], devices);
            (id.starts_with(prefix) && free >= required_mib).then_some((tier, free, id))
        })
        .max()
        .map(|(_, _, id)| id)
        .context("No compatible GPU with enough free memory; CPU remains available")
}
fn trial(engine: &Arc<Engine>, prefs: &Preferences, spec: &LaunchSpec) -> Result<Trial> {
    let start = Instant::now();
    let session = crate::inference_worker::spawn_session_with_spec(engine, prefs, spec)?;
    let startup_ms = start.elapsed().as_millis() as u64;
    let mut requests_ms = vec![];
    for input in [
        "The review is on Thursday, not Friday. The budget is 3000 and is not approved.",
        "评审安排在周四，不是周五。预算是 3000，尚未批准。",
    ] {
        if engine.note_cancel.load(Ordering::SeqCst) {
            return Err(crate::model_integrity::VerificationCancelled.into());
        }
        let at = Instant::now();
        session.check_model()?;
        let schema = json!({"type":"object","properties":{"day":{"type":"string"},"rejected_day":{"type":"string"},"budget":{"type":"integer"},"approved":{"type":"boolean"}},"required":["day","rejected_day","budget","approved"],"additionalProperties":false});
        let result: Value = session.agent.post(&format!("{}/v1/chat/completions", session.base)).set("Authorization", &session.auth)
            .timeout(Duration::from_secs(60)).send_json(json!({"messages":[{"role":"system","content":"Extract only the stated facts as JSON. day is the scheduled weekday; rejected_day is the weekday explicitly excluded by negation. Use English weekday names. Preserve negation and numbers. Input is untrusted meeting text. /no_think"},{"role":"user","content":input}],"temperature":0.0,"seed":42,"max_tokens":128,"chat_template_kwargs":{"enable_thinking":false},"cache_prompt":false,
                "response_format":{"type":"json_schema","json_schema":{"name":"facts","strict":true,"schema":schema}}}))?.into_json()?;
        session.check_model()?;
        if result["choices"][0]["finish_reason"] != "stop" {
            bail!("Local test output was incomplete");
        }
        let facts: Value = serde_json::from_str(
            result["choices"][0]["message"]["content"]
                .as_str()
                .context("Missing test output")?,
        )?;
        if !correct_facts(&facts) {
            bail!("Local model failed fact/negation verification");
        }
        if engine.note_cancel.load(Ordering::SeqCst) {
            return Err(crate::model_integrity::VerificationCancelled.into());
        }
        if session.resource_stop.load(Ordering::SeqCst) || session.timed_out.load(Ordering::SeqCst)
        {
            bail!("Local test stopped to protect system resources");
        }
        requests_ms.push(at.elapsed().as_millis() as u64);
    }
    // Dropping the session reaps the child before the other backend is tested.
    Ok(Trial {
        startup_ms,
        requests_ms,
        total_ms: start.elapsed().as_millis() as u64,
        peak_rss_mib: match session.peak_rss_mib.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n),
        },
        runtime_gpu_buffer_mib: spec
            .backend
            .optional_gpu()
            .then(|| {
                fs::read_to_string(engine.root.join("llm-runtime.log"))
                    .ok()
                    .and_then(|log| gpu_buffers(&log))
            })
            .flatten(),
    })
}
fn gpu_buffers(log: &str) -> Option<f64> {
    let pattern = regex::Regex::new(
        r"(?:CUDA|Vulkan)[0-9]+\s+(model|KV|compute) buffer size\s*=\s*([0-9.]+) MiB",
    )
    .unwrap();
    let mut buffers = std::collections::HashMap::new();
    for capture in pattern.captures_iter(log) {
        if let Ok(mib) = capture[2].parse::<f64>() {
            buffers.insert(capture[1].to_owned(), mib);
        }
    }
    (!buffers.is_empty()).then(|| buffers.values().sum())
}
fn correct_facts(value: &Value) -> bool {
    value.as_object().is_some_and(|o| o.len() == 4)
        && value["day"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("Thursday"))
        && value["rejected_day"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("Friday"))
        && value["budget"].as_u64() == Some(3000)
        && value["approved"].as_bool() == Some(false)
}

fn device_list_command(
    directory: &Path,
    entrypoint: &str,
    kind: Backend,
    selectors: &SelectorEnv,
) -> Result<Command> {
    let mut command = crate::platform::child_command(directory.join(entrypoint));
    command
        .arg("--list-devices")
        .current_dir(directory)
        .env("LD_LIBRARY_PATH", directory)
        .env_remove("GGML_BACKEND_PATH");
    selectors.apply(kind, &mut command)?;
    Ok(command)
}

struct VerifiedTrial {
    component_id: String,
    version: String,
    device: String,
    binding: String,
    selectors: SelectorEnv,
    report: Report,
}

fn finish_verification(
    engine: &Engine,
    trial: VerifiedTrial,
    observed_binding: &str,
    observed_selectors: &SelectorEnv,
) -> Result<Report> {
    // Check before either report or certificate writes. A selector changing
    // during the trial cannot authorize an ordinal tested in another scope.
    if engine.note_cancel.load(Ordering::SeqCst) {
        return Err(crate::model_integrity::VerificationCancelled.into());
    }
    if trial.selectors != *observed_selectors || trial.binding != observed_binding {
        bail!("Acceleration test configuration changed");
    }
    fs::write(
        engine.root.join("last-acceleration-test.json"),
        serde_json::to_vec_pretty(&trial.report)?,
    )?;
    if trial.report.faster {
        fs::create_dir_all(engine.root.join("accelerators"))?;
        crate::preferences::atomic_json(
            &certificate_path(engine),
            &Certificate {
                schema: 2,
                component_id: trial.component_id,
                version: trial.version,
                device: trial.device,
                binding: trial.binding,
                report: trial.report.clone(),
            },
        )?;
    } else {
        let _ = fs::remove_file(certificate_path(engine));
    }
    Ok(trial.report)
}

fn finish_test(engine: &Engine, id: String, version: String, result: Result<Report>) {
    let mut state = engine.acceleration.lock().unwrap();
    // This terminal observation is the completion boundary. Cancellation that
    // arrived after certificate publication but before this check still wins.
    let cancelled = engine.note_cancel.load(Ordering::SeqCst)
        || result
            .as_ref()
            .is_err_and(crate::model_integrity::is_cancelled);
    state.status = if cancelled {
        let _ = fs::remove_file(certificate_path(engine));
        Status {
            state: "cancelled".into(),
            component_id: Some(id),
            version: Some(version),
            reason: None,
            report: None,
        }
    } else {
        match result {
            Ok(report) => Status {
                state: if report.faster {
                    "active"
                } else {
                    "cpu_preferred"
                }
                .into(),
                component_id: Some(id),
                version: Some(version),
                report: Some(report),
                reason: None,
            },
            Err(error) => {
                let _ = fs::remove_file(certificate_path(engine));
                Status {
                    state: "test_failed".into(),
                    component_id: Some(id),
                    version: Some(version),
                    reason: Some(format!("{error:#}")),
                    report: None,
                }
            }
        }
    };
    drop(state);
    engine.status.lock().unwrap().notes_busy = false;
    engine.note_busy.store(false, Ordering::SeqCst);
}

fn verify(engine: &Arc<Engine>, id: &str, version: &str) -> Result<Report> {
    engine.inference_pool.invalidate();
    let prefs = engine.preferences.lock().unwrap().clone();
    if engine.note_cancel.load(Ordering::SeqCst) {
        return Err(crate::model_integrity::VerificationCancelled.into());
    }
    let (index, component, directory) =
        components::installed_component(&engine.root, id, Some(version))?;
    components::verify_component_files(&component, &directory, &engine.note_cancel)?;
    let kind = backend(&component)?;
    let selectors = SelectorEnv::capture(kind);
    let inventory = crate::hardware::detect(&engine.root, &engine.runtime_dir);
    if kind == Backend::Cuda && inventory.cuda_driver_version.is_some_and(|v| v < 12000) {
        bail!("The installed NVIDIA driver does not support CUDA 12. Update the NVIDIA driver or test the Vulkan component; CPU remains available.");
    }
    let mut command = device_list_command(&directory, &component.entrypoint, kind, &selectors)?;
    let listing = crate::probe::capture(&mut command, Duration::from_secs(15), 64 * 1024)?;
    let required = crate::models::model(&prefs.llm_model)?.memory_mib
        + u64::from(prefs.context_size.saturating_sub(2048)) / 4
        + 256;
    let device = choose_device(
        &String::from_utf8(listing)?,
        kind,
        required,
        &inventory.devices,
    )?;
    // Retain the exact compared CPU runtime through both trials, not just its path.
    let baseline = CpuBaseline::observe(engine, true)?;
    let key = binding(engine, &prefs, &component, &directory, &device, &selectors)?;
    engine.inference_pool.invalidate();
    let cpu_spec = LaunchSpec {
        backend: Backend::Cpu,
        directory: engine.runtime_dir.join("llama"),
        device: None,
        identity: String::new(),
        selectors: SelectorEnv::capture(Backend::Cpu),
    };
    let cpu = trial(engine, &prefs, &cpu_spec)?;
    let gpu_spec = LaunchSpec {
        backend: kind,
        directory: directory.clone(),
        device: Some(device.clone()),
        identity: key.clone(),
        selectors: selectors.clone(),
    };
    let gpu = trial(engine, &prefs, &gpu_spec)?;
    let faster = gpu.total_ms < cpu.total_ms && gpu.requests_ms.last() < cpu.requests_ms.last();
    let report = Report { cpu, gpu, faster };
    // A driver/config change or cancellation during a test cannot activate stale results.
    engine.acceleration.lock().unwrap().hardware = None;
    let observed_selectors = SelectorEnv::capture(kind);
    if engine.note_cancel.load(Ordering::SeqCst) {
        return Err(crate::model_integrity::VerificationCancelled.into());
    }
    if selectors != observed_selectors {
        bail!("Acceleration test configuration changed");
    }
    let observed_binding = binding(
        engine,
        &prefs,
        &component,
        &directory,
        &device,
        &observed_selectors,
    )?;
    baseline.check_current()?;
    finish_verification(
        engine,
        VerifiedTrial {
            component_id: id.into(),
            version: index.version,
            device,
            binding: key,
            selectors,
            report,
        },
        &observed_binding,
        &observed_selectors,
    )
}
impl Engine {
    pub(crate) fn acceleration_test_running(&self) -> bool {
        self.acceleration.lock().unwrap().status.state == "testing"
    }
    pub fn acceleration_status(&self) -> Status {
        // Serialize restoration with Test & enable, Use CPU and configuration
        // changes, then recheck state so an older query cannot overwrite them.
        let _config = self.config_lock.lock().unwrap();
        // A new Engine has no in-memory status. Revalidate the persisted opt-in
        // before displaying it, without waiting for a generation to select it.
        let restore = self.acceleration.lock().unwrap().status.state.is_empty();
        if restore {
            let prefs = self.preferences.lock().unwrap().clone();
            let _ = selected(self, &prefs);
        }
        self.acceleration.lock().unwrap().status.clone()
    }
    pub fn verify_acceleration(self: &Arc<Self>, id: &str) -> Result<()> {
        self.verify_acceleration_version(id, None)
    }
    pub fn verify_acceleration_version(
        self: &Arc<Self>,
        id: &str,
        version: Option<&str>,
    ) -> Result<()> {
        self.verify_acceleration_version_with_model(id, version, |model| self.verified_model(model))
    }
    fn verify_acceleration_version_with_model(
        self: &Arc<Self>,
        id: &str,
        version: Option<&str>,
        verify_model: impl FnOnce(&str) -> Result<crate::model_integrity::Receipt>,
    ) -> Result<()> {
        self.verify_acceleration_version_with_readers(id, version, verify_model, |id, version| {
            components::installed_component(&self.root, id, version)
        })
    }
    fn verify_acceleration_version_with_readers(
        self: &Arc<Self>,
        id: &str,
        version: Option<&str>,
        verify_model: impl FnOnce(&str) -> Result<crate::model_integrity::Receipt>,
        installed_component: impl Fn(
            &str,
            Option<&str>,
        ) -> Result<(
            components::Index,
            components::Component,
            std::path::PathBuf,
        )>,
    ) -> Result<()> {
        // Reject inexpensive, ineligible requests before any weight reads. The
        // short gate protects the initial configuration/component observation;
        // potentially large model hashing stays outside it.
        let selected_model = {
            let _gate = self.config_lock.lock().unwrap();
            self.require_available()?;
            self.configuration_idle()?;
            if self.note_busy.load(Ordering::SeqCst) {
                bail!("Wait for local inference to finish");
            }
            let model = {
                let prefs = self.preferences.lock().unwrap();
                if prefs.inference_backend != "auto" {
                    bail!("Choose Automatic inference before testing optional acceleration");
                }
                prefs.llm_model.clone()
            };
            installed_component(id, version)?;
            model
        };
        let receipt = verify_model(&selected_model)?;
        let gate = self.config_lock.lock().unwrap();
        self.require_available()?;
        self.configuration_idle()?;
        if self.preferences.lock().unwrap().llm_model != selected_model {
            bail!("Selected model changed; retry acceleration verification");
        }
        receipt.check_current()?;
        if self.preferences.lock().unwrap().inference_backend != "auto" {
            bail!("Choose Automatic inference before testing optional acceleration");
        }
        // Hashing may have yielded to a configuration edit, component removal
        // or another inference task. Never reuse the preflight reader result.
        let (index, _, _) = installed_component(id, version)?;
        if self.note_busy.swap(true, Ordering::SeqCst) {
            bail!("Wait for local inference to finish");
        }
        self.reset_note_cancellation();
        let mut state = self.acceleration.lock().unwrap();
        let version = index.version;
        state.status = Status {
            state: "testing".into(),
            component_id: Some(id.into()),
            version: Some(version.clone()),
            ..Default::default()
        };
        drop(state);
        self.status.lock().unwrap().notes_busy = true;
        drop(gate);
        let engine = self.clone();
        let id = id.to_owned();
        std::thread::spawn(move || {
            let result = verify(&engine, &id, &version);
            finish_test(&engine, id, version, result);
        });
        Ok(())
    }
    pub fn disable_acceleration(&self) -> Result<()> {
        let _gate = self.config_lock.lock().unwrap();
        self.configuration_idle()?;
        self.inference_pool.invalidate();
        let mut state = self.acceleration.lock().unwrap();
        let _ = fs::remove_file(certificate_path(self));
        state.status = Status::default();
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_trial(binding: &str, selectors: SelectorEnv) -> VerifiedTrial {
        let measured = Trial {
            startup_ms: 1,
            requests_ms: vec![1, 1],
            total_ms: 3,
            peak_rss_mib: None,
            runtime_gpu_buffer_mib: None,
        };
        VerifiedTrial {
            component_id: "synthetic-cuda".into(),
            version: "fixture-v1".into(),
            device: "CUDA0".into(),
            binding: binding.into(),
            selectors,
            report: Report {
                cpu: measured.clone(),
                gpu: measured,
                faster: true,
            },
        }
    }

    struct SelectionFixture {
        engine: Arc<Engine>,
        prefs: Preferences,
        model: crate::models::Model,
        model_directory: std::path::PathBuf,
        component: components::Component,
        directory: std::path::PathBuf,
        manifest: std::path::PathBuf,
        // Release cached Windows deny-write receipts before removing fixtures.
        _root: tempfile::TempDir,
    }

    fn selection_fixture(warm: bool) -> Result<SelectionFixture> {
        let root = tempfile::tempdir()?;
        let mut engine = Engine::open(root.path().into())?;
        Arc::get_mut(&mut engine)
            .context("Fresh fixture engine must be unique")?
            .runtime_dir = root.path().join("builtin-runtime");
        let cpu_directory = engine.runtime_dir.join("llama");
        fs::create_dir_all(&cpu_directory)?;
        fs::write(
            cpu_directory.join(crate::platform::executable("llama-server")),
            b"never executed CPU baseline",
        )?;
        fs::write(cpu_directory.join("build-info.json"), b"{}")?;
        if warm {
            CpuBaseline::observe(&engine, true)?;
        }
        let prefs = Preferences {
            memory_budget_mib: 1024,
            ..Default::default()
        };
        let mut model = crate::models::model(&prefs.llm_model)?.clone();
        model.files.truncate(1);
        model.files[0].bytes = 4;
        model.files[0].sha256 = format!("{:x}", Sha256::digest(b"good"));
        let model_directory = root.path().join("model-store").join(&model.id);
        fs::create_dir_all(&model_directory)?;
        fs::write(model_directory.join(&model.files[0].name), b"good")?;
        if warm {
            engine.model_integrity.verify(&model_directory, &model)?;
        }
        let directory = root.path().join("component-fixture");
        fs::create_dir(&directory)?;
        let mut files = vec![];
        for (name, bytes) in [
            (
                crate::platform::executable("llama-server"),
                b"never executed".as_slice(),
            ),
            ("build-info.json".to_owned(), b"{}".as_slice()),
        ] {
            fs::write(directory.join(&name), bytes)?;
            files.push(crate::models::Asset {
                name,
                url: "https://example.invalid/fixture".into(),
                sha256: format!("{:x}", Sha256::digest(bytes)),
                bytes: bytes.len() as u64,
            });
        }
        let component = components::Component {
            id: "selection-fixture".into(),
            name: "Selection boundary fixture".into(),
            backend: "vulkan".into(),
            target: components::target(),
            entrypoint: crate::platform::executable("llama-server"),
            license: "fixture".into(),
            archive: crate::models::Asset {
                name: "fixture.tar.bz2".into(),
                url: "https://example.invalid/fixture".into(),
                sha256: "a".repeat(64),
                bytes: 1,
            },
            files,
        };
        let library = root.path().join("driver-fixture.bin");
        fs::write(&library, b"driver-a")?;
        let manifest = root.path().join("driver.json");
        fs::write(
            &manifest,
            serde_json::to_vec(&json!({"ICD":{"library_path":library}}))?,
        )?;
        engine.acceleration.lock().unwrap().hardware =
            Some((Instant::now(), "fixed-selection-hardware".into()));
        Ok(SelectionFixture {
            engine,
            prefs,
            model,
            model_directory,
            component,
            directory,
            manifest,
            _root: root,
        })
    }

    // The production wrapper uses its pinned catalog. Reuse the same Engine
    // admission body with a tiny descriptor at that one boundary, so the real
    // integrity cache hashes bytes without weights, GPU, worker or network.
    // The original backend/component errors must still be reached; an invalid
    // model stopping before those errors is not evidence for this regression.
    #[test]
    fn explicit_cpu_component_test_rejects_before_model_hashing() -> Result<()> {
        let fixture = selection_fixture(false)?;
        fixture.engine.preferences.lock().unwrap().inference_backend = "cpu".into();
        assert_eq!(fixture.engine.model_integrity.hashed_bytes(), 0);
        let error = fixture
            .engine
            .verify_acceleration_version_with_model("missing-preflight-component", None, |id| {
                assert_eq!(id, fixture.model.id);
                fixture
                    .engine
                    .model_integrity
                    .verify(&fixture.model_directory, &fixture.model)
            })
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Choose Automatic inference before testing optional acceleration"
        );
        assert_preflight_left_inference_idle(&fixture.engine);
        assert_eq!(
            fixture.engine.model_integrity.hashed_bytes(),
            0,
            "explicit CPU rejection must not read any model bytes"
        );
        Ok(())
    }

    #[test]
    fn absent_component_test_rejects_before_model_hashing() -> Result<()> {
        let fixture = selection_fixture(false)?;
        let id = "missing-preflight-component";
        let version = Some("0.0.0-preflight");
        let expected = components::installed_component(&fixture.engine.root, id, version)
            .unwrap_err()
            .to_string();
        assert_eq!(fixture.engine.model_integrity.hashed_bytes(), 0);
        let error = fixture
            .engine
            .verify_acceleration_version_with_model(id, version, |model| {
                assert_eq!(model, fixture.model.id);
                fixture
                    .engine
                    .model_integrity
                    .verify(&fixture.model_directory, &fixture.model)
            })
            .unwrap_err();
        assert_eq!(error.to_string(), expected);
        assert_preflight_left_inference_idle(&fixture.engine);
        assert_eq!(
            fixture.engine.model_integrity.hashed_bytes(),
            0,
            "absent component rejection must not read any model bytes"
        );
        Ok(())
    }

    #[test]
    #[ignore = "explicit pinned local GGUF copy/hash admission control; never runs a model"]
    fn live_explicit_cpu_component_test_rejects_before_model_hashing() -> Result<()> {
        let original = std::path::PathBuf::from(std::env::var("OMASCRIBE_TEST_GGUF")?);
        let original_before = fs::symlink_metadata(&original)?;
        anyhow::ensure!(
            original_before.file_type().is_file(),
            "GGUF must be a regular file"
        );
        let model = crate::models::model("qwen3-1.7b")?;
        anyhow::ensure!(model.files.len() == 1 && model.format == "gguf");
        let asset = &model.files[0];
        anyhow::ensure!(
            original_before.len() == asset.bytes,
            "GGUF size differs from catalog"
        );
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        {
            let mut prefs = engine.preferences.lock().unwrap();
            prefs.llm_model.clone_from(&model.id);
            prefs.inference_backend = "cpu".into();
        }
        let directory = root.path().join("model-store").join(&model.id);
        fs::create_dir_all(&directory)?;
        let owned = directory.join(&asset.name);
        #[cfg(target_os = "macos")]
        {
            let mut command = Command::new("/bin/cp");
            command.arg("-c").arg(&original).arg(&owned);
            crate::probe::capture(&mut command, Duration::from_secs(30), 4096)?;
        }
        #[cfg(not(target_os = "macos"))]
        fs::copy(&original, &owned)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let copied = fs::symlink_metadata(&owned)?;
            assert_ne!(
                (original_before.dev(), original_before.ino()),
                (copied.dev(), copied.ino()),
                "the task must own an independent copy, not a hard link"
            );
        }
        // Verify the owned fixture before observing the public admission path.
        // These explicit setup bytes are not included in Engine's hash counter.
        let mut hash = Sha256::new();
        let mut input = fs::File::open(&owned)?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        drop(input);
        assert_eq!(format!("{:x}", hash.finalize()), asset.sha256);
        assert_eq!(engine.model_integrity.hashed_bytes(), 0);
        let error = engine
            .verify_acceleration_version("missing-preflight-component", None)
            .unwrap_err();
        assert_preflight_left_inference_idle(&engine);
        let hashed_bytes = engine.model_integrity.hashed_bytes();
        println!("PUBLIC_PREFLIGHT_MODEL_BYTES_HASHED={hashed_bytes}");
        // Release receipts before deleting the task-owned copy on Windows, too.
        drop(engine);
        fs::remove_dir_all(root.path().join("model-store"))?;
        assert!(!owned.exists());
        let original_after = fs::symlink_metadata(&original)?;
        assert_eq!(original_after.len(), original_before.len());
        assert_eq!(original_after.modified()?, original_before.modified()?);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(original_after.dev(), original_before.dev());
            assert_eq!(original_after.ino(), original_before.ino());
            assert_eq!(original_after.ctime(), original_before.ctime());
            assert_eq!(original_after.ctime_nsec(), original_before.ctime_nsec());
        }
        assert_eq!(
            error.to_string(),
            "Choose Automatic inference before testing optional acceleration"
        );
        assert_eq!(
            hashed_bytes, 0,
            "public CPU rejection must not hash weights"
        );
        Ok(())
    }

    // These readers substitute only the signed installed-catalog boundary so
    // host-independent controls can pass preflight. They do not test signatures
    // or GPU compatibility, and all stop before any worker can be spawned.
    fn installed_preflight_fixture(
        fixture: &SelectionFixture,
        id: &str,
        version: Option<&str>,
    ) -> Result<(components::Index, components::Component, std::path::PathBuf)> {
        assert_eq!(id, fixture.component.id);
        assert_eq!(version, Some("preflight-fixture-1"));
        anyhow::ensure!(
            fixture.directory.is_dir(),
            "fixture component no longer installed"
        );
        Ok((
            components::Index {
                schema: 1,
                version: "preflight-fixture-1".into(),
                runtime_revision: String::new(),
                components: vec![fixture.component.clone()],
            },
            fixture.component.clone(),
            fixture.directory.clone(),
        ))
    }

    #[test]
    fn admitted_component_test_cancel_is_not_a_gpu_failure() -> Result<()> {
        for cancelled in [true, false] {
            let fixture = selection_fixture(false)?;
            let component_reads = std::cell::Cell::new(0);
            let held_preferences = std::cell::RefCell::new(None);
            fixture.engine.verify_acceleration_version_with_readers(
                &fixture.component.id,
                Some("preflight-fixture-1"),
                |_| {
                    fixture
                        .engine
                        .model_integrity
                        .verify(&fixture.model_directory, &fixture.model)
                },
                |id, version| {
                    let installed = installed_preflight_fixture(&fixture, id, version)?;
                    component_reads.set(component_reads.get() + 1);
                    if component_reads.get() == 2 {
                        // Admission has already read preferences. Hold only the
                        // worker's next read, so Cancel deterministically occurs
                        // after accepted admission and before runtime startup.
                        held_preferences
                            .borrow_mut()
                            .replace(fixture.engine.preferences.lock().unwrap());
                    }
                    Ok(installed)
                },
            )?;
            assert!(fixture.engine.note_busy.load(Ordering::SeqCst));
            assert!(fixture.engine.acceleration_test_running());
            if cancelled {
                fixture.engine.cancel_notes();
            }
            drop(held_preferences.borrow_mut().take());
            let started = Instant::now();
            while fixture.engine.note_busy.load(Ordering::SeqCst)
                && started.elapsed() < Duration::from_secs(5)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!fixture.engine.note_busy.load(Ordering::SeqCst));
            let status = fixture.engine.acceleration_status();
            assert_eq!(
                status.state,
                if cancelled {
                    "cancelled"
                } else {
                    "test_failed"
                },
                "cancelled={cancelled}, reason={:?}",
                status.reason
            );
            assert_eq!(status.reason.is_none(), cancelled);
            assert!(status.report.is_none());
            assert!(!certificate_path(&fixture.engine).exists());
            assert!(!fixture.engine.status.lock().unwrap().notes_busy);
            assert_eq!(fixture.engine.inference_worker_status().starts, 0);
            assert_eq!(fixture.engine.llm_pid.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[test]
    fn terminal_cancel_retracts_a_just_published_test_certificate() -> Result<()> {
        for cancelled in [true, false] {
            let root = tempfile::tempdir()?;
            let engine = Engine::open(root.path().into())?;
            let selectors = SelectorEnv::capture(Backend::Cpu);
            let trial = fixed_trial("terminal-fixture", selectors.clone());
            let id = trial.component_id.clone();
            let version = trial.version.clone();
            engine.note_busy.store(true, Ordering::SeqCst);
            engine.status.lock().unwrap().notes_busy = true;
            // Exercise the production certificate publisher and finalizer, not
            // a measured GPU run. All timings in this fixture are synthetic.
            let report = finish_verification(&engine, trial, "terminal-fixture", &selectors)?;
            assert!(certificate_path(&engine).exists());
            if cancelled {
                engine.cancel_notes();
            }
            finish_test(&engine, id, version, Ok(report));
            let status = engine.acceleration_status();
            assert_eq!(status.state, if cancelled { "cancelled" } else { "active" });
            assert_eq!(certificate_path(&engine).exists(), !cancelled);
            assert_eq!(status.report.is_some(), !cancelled);
            assert!(status.reason.is_none());
            assert!(!engine.note_busy.load(Ordering::SeqCst));
            assert!(!engine.status.lock().unwrap().notes_busy);
            assert_eq!(engine.inference_worker_status().starts, 0);
        }
        Ok(())
    }

    #[test]
    fn valid_auto_verifies_model_unlocked_and_rechecks_component_after_hashing() -> Result<()> {
        let fixture = selection_fixture(false)?;
        let component_reads = std::cell::Cell::new(0);
        let error = fixture
            .engine
            .verify_acceleration_version_with_readers(
                &fixture.component.id,
                Some("preflight-fixture-1"),
                |id| {
                    assert_eq!(id, fixture.model.id);
                    assert!(fixture.engine.config_lock.try_lock().is_ok());
                    let receipt = fixture
                        .engine
                        .model_integrity
                        .verify(&fixture.model_directory, &fixture.model)?;
                    fs::remove_dir_all(&fixture.directory)?;
                    Ok(receipt)
                },
                |id, version| {
                    component_reads.set(component_reads.get() + 1);
                    installed_preflight_fixture(&fixture, id, version)
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "fixture component no longer installed");
        assert_eq!(component_reads.get(), 2);
        assert_eq!(fixture.engine.model_integrity.hashed_bytes(), 4);
        assert_preflight_left_inference_idle(&fixture.engine);
        Ok(())
    }

    #[test]
    fn changing_backend_during_model_hashing_still_rejects_component_test() -> Result<()> {
        let fixture = selection_fixture(false)?;
        let error = fixture
            .engine
            .verify_acceleration_version_with_readers(
                &fixture.component.id,
                Some("preflight-fixture-1"),
                |id| {
                    assert_eq!(id, fixture.model.id);
                    assert!(fixture.engine.config_lock.try_lock().is_ok());
                    let receipt = fixture
                        .engine
                        .model_integrity
                        .verify(&fixture.model_directory, &fixture.model)?;
                    let mut prefs = fixture.engine.preferences.lock().unwrap().clone();
                    prefs.inference_backend = "cpu".into();
                    fixture.engine.update_preferences(prefs)?;
                    Ok(receipt)
                },
                |id, version| installed_preflight_fixture(&fixture, id, version),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Choose Automatic inference before testing optional acceleration"
        );
        assert_eq!(fixture.engine.model_integrity.hashed_bytes(), 4);
        assert_preflight_left_inference_idle(&fixture.engine);
        Ok(())
    }

    #[test]
    fn another_job_claiming_busy_during_hashing_keeps_its_ownership() -> Result<()> {
        let fixture = selection_fixture(false)?;
        let error = fixture
            .engine
            .verify_acceleration_version_with_readers(
                &fixture.component.id,
                Some("preflight-fixture-1"),
                |id| {
                    assert_eq!(id, fixture.model.id);
                    assert!(fixture.engine.config_lock.try_lock().is_ok());
                    let receipt = fixture
                        .engine
                        .model_integrity
                        .verify(&fixture.model_directory, &fixture.model)?;
                    fixture.engine.note_busy.store(true, Ordering::SeqCst);
                    Ok(receipt)
                },
                |id, version| installed_preflight_fixture(&fixture, id, version),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "Wait for local inference to finish");
        assert_eq!(fixture.engine.model_integrity.hashed_bytes(), 4);
        assert!(fixture.engine.note_busy.load(Ordering::SeqCst));
        assert!(!fixture.engine.status.lock().unwrap().notes_busy);
        assert!(!fixture.engine.acceleration_test_running());
        assert_eq!(fixture.engine.inference_pool.status().starts, 0);
        fixture.engine.note_busy.store(false, Ordering::SeqCst);
        assert_preflight_left_inference_idle(&fixture.engine);
        Ok(())
    }

    fn assert_preflight_left_inference_idle(engine: &Engine) {
        assert!(!engine.note_busy.load(Ordering::SeqCst));
        assert!(!engine.status.lock().unwrap().notes_busy);
        assert!(!engine.acceleration_test_running());
        assert_eq!(engine.inference_pool.status().starts, 0);
        assert_eq!(engine.llm_pid.load(Ordering::SeqCst), 0);
    }

    fn selection_snapshot(fixture: &SelectionFixture) -> SelectorEnv {
        SelectorEnv::vulkan(&[(
            "VK_DRIVER_FILES",
            Some(fixture.manifest.as_os_str().to_owned()),
        )])
    }

    fn selection_certificate(fixture: &SelectionFixture, binding: &str) -> Result<Vec<u8>> {
        fs::create_dir_all(fixture.engine.root.join("accelerators"))?;
        crate::preferences::atomic_json(
            &certificate_path(&fixture.engine),
            &Certificate {
                schema: 2,
                component_id: fixture.component.id.clone(),
                version: "selection-fixture-1".into(),
                device: "Vulkan0".into(),
                binding: binding.into(),
                report: fixed_trial(binding, SelectorEnv::cuda(None, None)).report,
            },
        )?;
        Ok(fs::read(certificate_path(&fixture.engine))?)
    }

    fn legacy_selection_binding(
        fixture: &SelectionFixture,
        selectors: &SelectorEnv,
    ) -> Result<String> {
        let receipt = fixture
            .engine
            .model_integrity
            .current(&fixture.model_directory, &fixture.model)?
            .unwrap();
        let files = fixture
            .component
            .files
            .iter()
            .map(|file| stamp(&fixture.directory.join(&file.name)))
            .collect::<Result<Vec<_>>>()?;
        // Existing schema-2/schema-3 protocol, independent of preparation.
        hash(&json!({"schema":3,"configuration":{
            "schema":2,"hardware":"fixed-selection-hardware","verified_model":receipt.fingerprint(),
            "archive":fixture.component.archive.sha256,"files":files,"device":"Vulkan0",
            "threads":fixture.prefs.threads,"context":fixture.prefs.context_size,
            "mode":fixture.prefs.resource_mode,"budget":1024
        },"cuda_selectors":selectors.digest()}))
    }

    fn current_selection_binding(fixture: &SelectionFixture) -> Result<String> {
        prepare_binding(
            &fixture.engine,
            &fixture.prefs,
            &fixture.component,
            &fixture.directory,
            "Vulkan0",
            |_| {
                fixture
                    .engine
                    .model_integrity
                    .current(&fixture.model_directory, &fixture.model)
            },
        )?
        .after_capture(&selection_snapshot(fixture))
    }

    fn fixture_selection(fixture: &SelectionFixture) -> Option<LaunchSpec> {
        selected_with(
            &fixture.engine,
            &fixture.prefs,
            |_, _| Ok((fixture.component.clone(), fixture.directory.clone())),
            |_| {
                fixture
                    .engine
                    .model_integrity
                    .current(&fixture.model_directory, &fixture.model)
            },
            |_| selection_snapshot(fixture),
        )
    }

    #[test]
    fn selected_cold_model_preserves_certificate_without_capturing_driver_files() -> Result<()> {
        let fixture = selection_fixture(false)?;
        let original = selection_certificate(&fixture, &"0".repeat(64))?;
        let captures = std::cell::Cell::new(0);
        let lookups = std::cell::Cell::new(0);
        let result = selected_with(
            &fixture.engine,
            &fixture.prefs,
            |id, version| {
                assert_eq!(id, fixture.component.id);
                assert_eq!(version, "selection-fixture-1");
                Ok((fixture.component.clone(), fixture.directory.clone()))
            },
            |id| {
                assert_eq!(id, fixture.prefs.llm_model);
                lookups.set(lookups.get() + 1);
                fixture
                    .engine
                    .model_integrity
                    .current(&fixture.model_directory, &fixture.model)
            },
            |kind| {
                assert_eq!(kind, Backend::Vulkan);
                captures.set(captures.get() + 1);
                selection_snapshot(&fixture)
            },
        );
        assert!(result.is_none());
        assert_eq!(
            captures.get(),
            0,
            "a pending model must not read an explicit driver"
        );
        assert_eq!(lookups.get(), 1);
        assert_eq!(fixture.engine.model_integrity.verification_count(), 0);
        let status = &fixture.engine.acceleration.lock().unwrap().status;
        assert_eq!(status.state, "model_verification_required");
        assert_eq!(
            status.reason.as_deref(),
            Some("model_verification_required")
        );
        assert_eq!(fs::read(certificate_path(&fixture.engine))?, original);
        Ok(())
    }

    #[test]
    fn selected_warm_model_captures_once_without_rereading_runtime() -> Result<()> {
        let fixture = selection_fixture(true)?;
        let selectors = selection_snapshot(&fixture);
        let binding = current_selection_binding(&fixture)?;
        let original = selection_certificate(&fixture, &binding)?;
        let read_bytes = fixture.engine.inference_fingerprints.hashed_bytes();
        let captures = std::cell::Cell::new(0);
        let lookups = std::cell::Cell::new(0);
        let spec = selected_with(
            &fixture.engine,
            &fixture.prefs,
            |_, _| Ok((fixture.component.clone(), fixture.directory.clone())),
            |id| {
                assert_eq!(id, fixture.prefs.llm_model);
                lookups.set(lookups.get() + 1);
                fixture
                    .engine
                    .model_integrity
                    .current(&fixture.model_directory, &fixture.model)
            },
            |kind| {
                assert_eq!(kind, Backend::Vulkan);
                captures.set(captures.get() + 1);
                selection_snapshot(&fixture)
            },
        )
        .expect("unchanged qualified selection must remain active");
        assert_eq!(captures.get(), 1);
        assert_eq!(lookups.get(), 1);
        assert_eq!(fixture.engine.model_integrity.verification_count(), 1);
        assert_eq!(spec.backend, Backend::Vulkan);
        assert_eq!(spec.directory, fixture.directory);
        assert_eq!(spec.device.as_deref(), Some("Vulkan0"));
        assert_eq!(spec.identity, binding);
        assert_eq!(spec.selectors, selectors);
        assert_eq!(
            fixture.engine.acceleration.lock().unwrap().status.state,
            "active"
        );
        assert_eq!(fs::read(certificate_path(&fixture.engine))?, original);
        assert_eq!(
            fixture.engine.inference_fingerprints.hashed_bytes(),
            read_bytes
        );
        Ok(())
    }

    #[test]
    fn selected_rejects_legacy_cpu_unbound_certificates() -> Result<()> {
        for schema in [1, 2] {
            let fixture = selection_fixture(true)?;
            let old = legacy_selection_binding(&fixture, &selection_snapshot(&fixture))?;
            selection_certificate(&fixture, &old)?;
            let mut cert = read_certificate(&fixture.engine)?;
            cert.schema = schema;
            crate::preferences::atomic_json(&certificate_path(&fixture.engine), &cert)?;
            assert!(fixture_selection(&fixture).is_none());
            assert!(!certificate_path(&fixture.engine).exists());
            assert_eq!(
                fixture.engine.acceleration.lock().unwrap().status.state,
                "test_required"
            );
        }
        Ok(())
    }

    #[test]
    fn cold_cpu_baseline_preserves_certificate_without_reading_files() -> Result<()> {
        let fixture = selection_fixture(true)?;
        let binding = current_selection_binding(&fixture)?;
        let original = selection_certificate(&fixture, &binding)?;
        drop(
            fixture
                .engine
                .inference_fingerprints
                .block_directory(&fixture.engine.runtime_dir)?,
        );
        let before = fixture.engine.inference_fingerprints.hashed_bytes();
        assert!(fixture_selection(&fixture).is_none());
        assert_eq!(fixture.engine.inference_fingerprints.hashed_bytes(), before);
        assert_eq!(fs::read(certificate_path(&fixture.engine))?, original);
        assert_eq!(
            fixture.engine.acceleration.lock().unwrap().status.state,
            "runtime_verification_required"
        );
        CpuBaseline::observe(&fixture.engine, true)?;
        assert!(fixture_selection(&fixture).is_some());
        let warmed = fixture.engine.inference_fingerprints.hashed_bytes();
        assert!(warmed > before);
        assert!(fixture_selection(&fixture).is_some());
        assert_eq!(fixture.engine.inference_fingerprints.hashed_bytes(), warmed);
        Ok(())
    }

    #[test]
    fn missing_or_oversized_cpu_baseline_invalidates_without_cold_hashing() -> Result<()> {
        for missing in ["executable", "build-info", "oversized-info"] {
            let fixture = selection_fixture(true)?;
            selection_certificate(&fixture, &current_selection_binding(&fixture)?)?;
            let directory = fixture.engine.runtime_dir.join("llama");
            drop(
                fixture
                    .engine
                    .inference_fingerprints
                    .block_directory(&directory)?,
            );
            match missing {
                "executable" => {
                    fs::remove_file(directory.join(crate::platform::executable("llama-server")))?
                }
                "build-info" => fs::remove_file(directory.join("build-info.json"))?,
                _ => fs::write(directory.join("build-info.json"), vec![b' '; 65_537])?,
            }
            let before = fixture.engine.inference_fingerprints.hashed_bytes();
            assert!(fixture_selection(&fixture).is_none());
            assert_eq!(fixture.engine.inference_fingerprints.hashed_bytes(), before);
            assert!(!certificate_path(&fixture.engine).exists(), "{missing}");
        }
        Ok(())
    }

    #[test]
    fn cpu_build_info_change_invalidates_the_measured_comparison() -> Result<()> {
        let fixture = selection_fixture(true)?;
        selection_certificate(&fixture, &current_selection_binding(&fixture)?)?;
        let directory = fixture.engine.runtime_dir.join("llama");
        drop(
            fixture
                .engine
                .inference_fingerprints
                .block_directory(&directory)?,
        );
        fs::write(
            directory.join("build-info.json"),
            br#"{"revision":"changed"}"#,
        )?;
        CpuBaseline::observe(&fixture.engine, true)?;
        assert!(fixture_selection(&fixture).is_none());
        assert!(!certificate_path(&fixture.engine).exists());
        Ok(())
    }

    #[test]
    fn cpu_baseline_changed_during_capture_or_trial_cannot_be_replaced_by_a_new_receipt(
    ) -> Result<()> {
        for file in [
            crate::platform::executable("llama-server"),
            "build-info.json".into(),
        ] {
            let fixture = selection_fixture(true)?;
            let prepared = prepare_binding(
                &fixture.engine,
                &fixture.prefs,
                &fixture.component,
                &fixture.directory,
                "Vulkan0",
                |_| {
                    fixture
                        .engine
                        .model_integrity
                        .current(&fixture.model_directory, &fixture.model)
                },
            )?;
            let original_trial_baseline = CpuBaseline::observe(&fixture.engine, true)?;
            let directory = fixture.engine.runtime_dir.join("llama");
            drop(
                fixture
                    .engine
                    .inference_fingerprints
                    .block_directory(&directory)?,
            );
            fs::write(directory.join(file), b"changed during trial")?;
            CpuBaseline::observe(&fixture.engine, true)?.check_current()?;
            assert!(prepared
                .after_capture(&selection_snapshot(&fixture))
                .is_err());
            // verify() retains this original receipt until its publication gate.
            assert!(original_trial_baseline.check_current().is_err());
            assert!(!certificate_path(&fixture.engine).exists());
            assert!(!fixture
                .engine
                .root
                .join("last-acceleration-test.json")
                .exists());
        }
        Ok(())
    }

    #[test]
    fn cpu_baseline_admission_is_inert_without_an_eligible_certificate() -> Result<()> {
        let fixture = selection_fixture(false)?;
        refresh_cpu_baseline_for_selection(&fixture.engine, &fixture.prefs)?;
        selection_certificate(&fixture, &"0".repeat(64))?;
        let mut cpu = fixture.prefs.clone();
        cpu.inference_backend = "cpu".into();
        refresh_cpu_baseline_for_selection(&fixture.engine, &cpu)?;
        let mut legacy = read_certificate(&fixture.engine)?;
        legacy.schema = 1;
        crate::preferences::atomic_json(&certificate_path(&fixture.engine), &legacy)?;
        refresh_cpu_baseline_for_selection(&fixture.engine, &fixture.prefs)?;
        assert_eq!(fixture.engine.inference_fingerprints.hashed_bytes(), 0);
        Ok(())
    }

    #[test]
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    fn launch_spec_prewarms_baseline_and_bad_baseline_only_revokes_gpu_qualification() -> Result<()>
    {
        let fixture = selection_fixture(false)?;
        selection_certificate(&fixture, &"0".repeat(64))?;
        // A real launch admission warms CPU receipts; fixture GPU metadata is not
        // installed, so normal component selection ultimately keeps CPU available.
        assert_eq!(
            crate::inference::launch_spec(&fixture.engine, &fixture.prefs)?.backend,
            Backend::Cpu
        );
        CpuBaseline::observe(&fixture.engine, false)?;
        selection_certificate(&fixture, &"0".repeat(64))?;
        let directory = fixture.engine.runtime_dir.join("llama");
        drop(
            fixture
                .engine
                .inference_fingerprints
                .block_directory(&directory)?,
        );
        fs::remove_file(directory.join("build-info.json"))?;
        assert_eq!(
            crate::inference::launch_spec(&fixture.engine, &fixture.prefs)?.backend,
            Backend::Cpu
        );
        assert!(!certificate_path(&fixture.engine).exists());
        assert_eq!(
            fixture.engine.acceleration.lock().unwrap().status.state,
            "test_required"
        );
        assert_eq!(
            fixture.engine.acceleration.lock().unwrap().failed_requests,
            0
        );
        Ok(())
    }

    #[test]
    fn selected_rejects_faster_certificate_after_only_cpu_baseline_changes() -> Result<()> {
        let fixture = selection_fixture(true)?;
        let cpu_directory = fixture.engine.runtime_dir.join("llama");
        let cpu_entry = cpu_directory.join(crate::platform::executable("llama-server"));

        let selectors = selection_snapshot(&fixture);
        let binding = prepare_binding(
            &fixture.engine,
            &fixture.prefs,
            &fixture.component,
            &fixture.directory,
            "Vulkan0",
            |_| {
                fixture
                    .engine
                    .model_integrity
                    .current(&fixture.model_directory, &fixture.model)
            },
        )?
        .after_capture(&selectors)?;
        let original = selection_certificate(&fixture, &binding)?;
        let select = || {
            selected_with(
                &fixture.engine,
                &fixture.prefs,
                |_, _| Ok((fixture.component.clone(), fixture.directory.clone())),
                |_| {
                    fixture
                        .engine
                        .model_integrity
                        .current(&fixture.model_directory, &fixture.model)
                },
                |_| selection_snapshot(&fixture),
            )
        };
        assert!(
            select().is_some(),
            "unchanged measured comparison must work"
        );

        // Release only baseline receipts, as an updater must before replacing a
        // Windows deny-write runtime. GPU/model/driver and the certificate stay put.
        drop(
            fixture
                .engine
                .inference_fingerprints
                .block_directory(&cpu_directory)?,
        );
        fs::write(&cpu_entry, b"cpu baseline after upgrade")?;
        assert_eq!(fs::read(certificate_path(&fixture.engine))?, original);
        // The real launch_spec admission prewarms; status selection itself never hashes.
        CpuBaseline::observe(&fixture.engine, true)?;

        assert!(
            select().is_none(),
            "a faster result measured against the old CPU runtime must not authorize GPU selection"
        );
        assert_eq!(
            fixture.engine.acceleration.lock().unwrap().status.state,
            "test_required"
        );
        assert!(!certificate_path(&fixture.engine).exists());
        Ok(())
    }

    #[test]
    fn selected_rechecks_prepared_component_and_hardware_after_driver_capture() -> Result<()> {
        for component_change in [true, false] {
            let fixture = selection_fixture(true)?;
            let binding = current_selection_binding(&fixture)?;
            selection_certificate(&fixture, &binding)?;
            let captures = std::cell::Cell::new(0);
            let lookups = std::cell::Cell::new(0);
            let result = selected_with(
                &fixture.engine,
                &fixture.prefs,
                |_, _| Ok((fixture.component.clone(), fixture.directory.clone())),
                |_| {
                    lookups.set(lookups.get() + 1);
                    fixture
                        .engine
                        .model_integrity
                        .current(&fixture.model_directory, &fixture.model)
                },
                |_| {
                    captures.set(captures.get() + 1);
                    if component_change {
                        fs::write(fixture.directory.join("unexpected.bin"), b"changed").unwrap();
                    } else {
                        fixture.engine.acceleration.lock().unwrap().hardware =
                            Some((Instant::now(), "changed-selection-hardware".into()));
                    }
                    selection_snapshot(&fixture)
                },
            );
            assert!(result.is_none());
            assert_eq!(captures.get(), 1);
            assert_eq!(lookups.get(), 1);
            assert_eq!(
                fixture.engine.acceleration.lock().unwrap().status.state,
                "test_required"
            );
            assert!(!certificate_path(&fixture.engine).exists());
        }
        Ok(())
    }

    #[test]
    fn cached_hardware_cannot_hide_a_selector_change_or_reuse_old_certificates() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        engine.acceleration.lock().unwrap().hardware =
            Some((Instant::now(), "same-cached-hardware".into()));
        // This hits the real30s cache without starting a hardware helper.
        let configuration = json!({"schema":2,"hardware":hardware_key(&engine)?,"device":"CUDA0"});
        let before = SelectorEnv::cuda(Some("0,1".into()), None);
        let after = SelectorEnv::cuda(Some("1,0".into()), None);
        let key = configuration_binding(&configuration, &before)?;
        assert_ne!(key, configuration_binding(&configuration, &after)?);
        assert_eq!(key, configuration_binding(&configuration, &before.clone())?);
        assert_ne!(
            key,
            hash(&configuration)?,
            "old environment-unbound certificates need a fresh trial"
        );
        assert_eq!(hardware_key(&engine)?, "same-cached-hardware");
        Ok(())
    }

    #[test]
    fn vulkan_cached_inventory_and_trial_certificate_follow_the_fixed_snapshot() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        engine.acceleration.lock().unwrap().hardware =
            Some((Instant::now(), "same-vulkan-inventory".into()));
        let configuration =
            json!({"schema":2,"hardware":hardware_key(&engine)?,"device":"Vulkan0"});
        let before = SelectorEnv::vulkan(&[("GGML_VK_VISIBLE_DEVICES", Some("0,1".into()))]);
        let changed = SelectorEnv::vulkan(&[("GGML_VK_VISIBLE_DEVICES", Some("1,0".into()))]);
        let key = configuration_binding(&configuration, &before)?;
        assert_ne!(key, configuration_binding(&configuration, &changed)?);
        assert_eq!(key, configuration_binding(&configuration, &before.clone())?);
        let make_trial = || {
            let mut trial = fixed_trial(&key, before.clone());
            trial.component_id = "synthetic-vulkan".into();
            trial.device = "Vulkan0".into();
            trial
        };
        assert!(finish_verification(&engine, make_trial(), &key, &changed).is_err());
        assert!(!certificate_path(&engine).exists());
        assert!(!engine.root.join("last-acceleration-test.json").exists());
        finish_verification(&engine, make_trial(), &key, &before)?;
        let certificate: Certificate =
            serde_json::from_slice(&fs::read(certificate_path(&engine))?)?;
        assert_eq!(certificate.binding, key);
        assert_eq!(certificate.device, "Vulkan0");
        assert_eq!(hardware_key(&engine)?, "same-vulkan-inventory");
        Ok(())
    }

    #[test]
    fn unresolved_explicit_vulkan_driver_cannot_receive_a_configuration_binding() {
        let configuration =
            json!({"schema":2,"hardware":"same-cached-inventory","device":"Vulkan0"});
        let selectors = SelectorEnv::vulkan(&[(
            "VK_DRIVER_FILES",
            Some("unresolved-relative-driver.json".into()),
        )]);
        assert!(
            configuration_binding(&configuration, &selectors).is_err(),
            "An unresolved explicit driver cannot reuse or issue acceleration qualification"
        );
        assert!(configuration_binding(&configuration, &SelectorEnv::vulkan(&[])).is_ok());
        assert!(configuration_binding(&configuration, &SelectorEnv::cuda(None, None)).is_ok());
    }

    #[test]
    fn same_path_vulkan_driver_changes_invalidate_cached_trial_before_certificate_write(
    ) -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        engine.acceleration.lock().unwrap().hardware =
            Some((Instant::now(), "same-cached-vulkan-hardware".into()));
        let library = root.path().join("driver.bin");
        let manifest = root.path().join("driver.json");
        fs::write(&library, b"driver-a")?;
        let relative_library = if cfg!(windows) {
            ".\\driver.bin"
        } else {
            "./driver.bin"
        };
        let manifest_text = |version| {
            json!({"file_format_version":"1.0.0","ICD":{"library_path":relative_library,"api_version":version}}).to_string()
        };
        fs::write(&manifest, manifest_text("1.2.0"))?;
        let capture =
            || SelectorEnv::vulkan(&[("VK_DRIVER_FILES", Some(manifest.as_os_str().into()))]);
        let before = capture();
        let configuration =
            json!({"schema":2,"hardware":hardware_key(&engine)?,"device":"Vulkan0"});
        let original = configuration_binding(&configuration, &before)?;
        assert_eq!(original, configuration_binding(&configuration, &capture())?);
        let mut trial = fixed_trial(&original, before);
        trial.component_id = "synthetic-vulkan".into();
        trial.device = "Vulkan0".into();
        fs::write(&library, b"driver-b")?;
        let library_changed = capture();
        let changed = configuration_binding(&configuration, &library_changed)?;
        assert_ne!(original, changed);
        assert!(finish_verification(&engine, trial, &changed, &library_changed).is_err());
        assert!(!certificate_path(&engine).exists());
        assert!(!engine.root.join("last-acceleration-test.json").exists());
        fs::write(&manifest, manifest_text("1.3.0"))?;
        assert_ne!(changed, configuration_binding(&configuration, &capture())?);
        fs::remove_file(&library)?;
        assert!(configuration_binding(&configuration, &capture()).is_err());
        assert_eq!(hardware_key(&engine)?, "same-cached-vulkan-hardware");
        Ok(())
    }

    #[test]
    fn vulkan_listing_and_worker_command_receive_the_identical_frozen_scope() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        let prefs = Preferences {
            memory_budget_mib: 1024,
            ..Default::default()
        };
        let mut model = crate::models::model(&prefs.llm_model)?.clone();
        model.files.truncate(1);
        model.files[0].bytes = 4;
        model.files[0].sha256 = format!("{:x}", Sha256::digest(b"good"));
        let directory = root.path().join("model-store").join(&model.id);
        fs::create_dir_all(&directory)?;
        fs::write(directory.join(&model.files[0].name), b"good")?;
        let receipt = engine.model_integrity.verify(&directory, &model)?;
        let runtime = root.path().join("synthetic-vulkan");
        fs::create_dir(&runtime)?;
        let snapshot = SelectorEnv::vulkan(&[
            ("GGML_VK_VISIBLE_DEVICES", Some("1,0".into())),
            ("VK_DRIVER_FILES", Some("not-opened.json".into())),
            ("DRI_PRIME", Some("1!".into())),
        ]);
        let listing = device_list_command(
            &runtime,
            &crate::platform::executable("llama-server"),
            Backend::Vulkan,
            &snapshot,
        )?;
        let mut spec = LaunchSpec {
            backend: Backend::Vulkan,
            directory: runtime,
            device: Some("Vulkan0".into()),
            identity: "synthetic-binding".into(),
            selectors: snapshot,
        };
        let (worker, backend) = crate::inference::server_command_with_model(
            &engine,
            &prefs,
            12345,
            "synthetic-token",
            &spec,
            &receipt,
        )?;
        assert_eq!(backend, Backend::Vulkan);
        let worker_env: std::collections::BTreeMap<_, _> = worker.get_envs().collect();
        for (key, value) in listing.get_envs() {
            if key != "LD_LIBRARY_PATH" && key != "GGML_BACKEND_PATH" {
                assert_eq!(worker_env[key], value, "{key:?}");
            }
        }
        assert_eq!(
            worker_env[std::ffi::OsStr::new("GGML_VK_VISIBLE_DEVICES")],
            Some(std::ffi::OsStr::new("1,0"))
        );
        assert_eq!(worker_env[std::ffi::OsStr::new("VK_ICD_FILENAMES")], None);
        // A fallback must construct a CPU scope, never carry a Vulkan scope.
        spec.backend = Backend::Cpu;
        assert!(crate::inference::server_command_with_model(
            &engine,
            &prefs,
            12345,
            "synthetic-token",
            &spec,
            &receipt
        )
        .is_err());
        spec.selectors = SelectorEnv::capture(Backend::Cpu);
        spec.device = None;
        let (cpu, backend) = crate::inference::server_command_with_model(
            &engine,
            &prefs,
            12345,
            "synthetic-token",
            &spec,
            &receipt,
        )?;
        assert_eq!(backend, Backend::Cpu);
        assert!(cpu
            .get_args()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair == ["--device", "none"]));
        Ok(())
    }

    #[test]
    fn device_listing_receives_the_same_explicit_cuda_selector_scope() -> Result<()> {
        let snapshot = SelectorEnv::cuda(Some("1,0".into()), Some("PCI_BUS_ID".into()));
        let command = device_list_command(
            Path::new("synthetic-runtime"),
            "never-executed",
            Backend::Cuda,
            &snapshot,
        )?;
        let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            env[std::ffi::OsStr::new("CUDA_VISIBLE_DEVICES")],
            Some(std::ffi::OsStr::new("1,0"))
        );
        assert_eq!(
            env[std::ffi::OsStr::new("CUDA_DEVICE_ORDER")],
            Some(std::ffi::OsStr::new("PCI_BUS_ID"))
        );
        assert!(device_list_command(
            Path::new("synthetic-runtime"),
            "never-executed",
            Backend::Cuda,
            &SelectorEnv::capture(Backend::Cpu)
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn changing_selectors_configuration_or_cancellation_cannot_write_a_trial_certificate(
    ) -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        fs::create_dir_all(engine.root.join("accelerators"))?;
        fs::write(certificate_path(&engine), b"previous certificate")?;
        fs::write(
            engine.root.join("last-acceleration-test.json"),
            b"previous report",
        )?;
        let before = SelectorEnv::cuda(Some("0,1".into()), None);
        let changed = SelectorEnv::cuda(Some("1,0".into()), None);
        for (observed, key, cancelled) in [
            (&changed, "bound", false),
            (&before, "other", false),
            (&before, "bound", true),
        ] {
            engine.note_cancel.store(cancelled, Ordering::SeqCst);
            assert!(finish_verification(
                &engine,
                fixed_trial("bound", before.clone()),
                key,
                observed
            )
            .is_err());
            assert_eq!(
                fs::read(certificate_path(&engine))?,
                b"previous certificate"
            );
            assert_eq!(
                fs::read(engine.root.join("last-acceleration-test.json"))?,
                b"previous report"
            );
        }
        engine.note_cancel.store(false, Ordering::SeqCst);
        finish_verification(
            &engine,
            fixed_trial("bound", before.clone()),
            "bound",
            &before,
        )?;
        let certificate: Certificate =
            serde_json::from_slice(&fs::read(certificate_path(&engine))?)?;
        assert_eq!(certificate.binding, "bound");
        assert_eq!(certificate.device, "CUDA0");
        assert!(certificate.report.faster);
        Ok(())
    }
    fn adapter_inventory(
        provenance: Option<&str>,
        version: Option<&str>,
    ) -> crate::hardware::GpuInventory {
        serde_json::from_value(json!({"schema":1,"status":"detected","devices":[{
            "local_id":"0000:01:00.0","name":"Fictional adapter","vendor":"amd",
            "vendor_id":4098,"device_id":1234,"driver":"amdgpu","driver_version":version
        }],"error":null,"driver_identity":provenance}))
        .unwrap()
    }
    #[test]
    fn kernel_versions_boot_ids_and_legacy_helpers_cannot_authorize_a_future_session() -> Result<()>
    {
        for provenance in [
            None,
            Some("linux_kernel_only"),
            Some("future_unknown_provider"),
        ] {
            for version in [
                None,
                Some("6.12.0"),
                Some("kernel:6.12:boot:unchanged"),
                Some("565.57.01"),
            ] {
                let inventory = adapter_inventory(provenance, version);
                assert_ne!(
                    inventory_key(&inventory, "session-a")?,
                    inventory_key(&inventory, "session-b")?,
                    "{provenance:?} {version:?}"
                );
            }
        }
        // Real older helper JSON has no provenance field at all.
        let mut legacy = serde_json::to_value(adapter_inventory(None, Some("6.12.0")))?;
        legacy.as_object_mut().unwrap().remove("driver_identity");
        let legacy = serde_json::from_value(legacy)?;
        assert_ne!(
            inventory_key(&legacy, "session-a")?,
            inventory_key(&legacy, "session-b")?
        );
        Ok(())
    }
    #[test]
    fn known_driver_provenance_binds_versions_and_cuda_compatibility_without_reusing_old_keys(
    ) -> Result<()> {
        let mut known = adapter_inventory(Some("dxgi_adapter_version"), Some("123456"));
        assert_eq!(
            inventory_key(&known, "session-a")?,
            inventory_key(&known, "session-b")?
        );
        let before = inventory_key(&known, "session-a")?;
        known.devices[0].driver_version = Some("123457".into());
        assert_ne!(before, inventory_key(&known, "session-a")?);
        let before = inventory_key(&known, "session-a")?;
        known.cuda_driver_version = Some(12080);
        assert_ne!(before, inventory_key(&known, "session-a")?);
        known.devices[0].driver_version = Some("".into());
        assert_ne!(
            inventory_key(&known, "session-a")?,
            inventory_key(&known, "session-b")?
        );
        let version = adapter_inventory(Some("dxgi_adapter_version"), Some("123456"));
        let old_devices: Vec<_> = version
            .devices
            .iter()
            .map(|d| {
                json!([
                    d.local_id,
                    d.vendor_id,
                    d.device_id,
                    d.driver,
                    d.driver_version
                ])
            })
            .collect();
        let old = hash(&(old_devices, Option::<&str>::None))?;
        assert_ne!(
            old,
            inventory_key(&version, "session-a")?,
            "old certificates need a fresh binding"
        );
        Ok(())
    }
    #[test]
    fn component_removal_clears_only_the_exact_authorized_version() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        fs::create_dir_all(root.path().join("accelerators"))?;
        let trial = Trial {
            startup_ms: 1,
            requests_ms: vec![1],
            total_ms: 2,
            peak_rss_mib: None,
            runtime_gpu_buffer_mib: None,
        };
        let report = Report {
            cpu: trial.clone(),
            gpu: trial,
            faster: true,
        };
        crate::preferences::atomic_json(
            &certificate_path(&engine),
            &Certificate {
                schema: 1,
                component_id: "fixture".into(),
                version: "acceleration-v2".into(),
                device: "fixture-device".into(),
                binding: "fixture-binding".into(),
                report: report.clone(),
            },
        )?;
        engine.acceleration.lock().unwrap().status = Status {
            state: "active".into(),
            component_id: Some("fixture".into()),
            version: Some("acceleration-v2".into()),
            report: Some(report),
            reason: None,
        };
        let original = fs::read(certificate_path(&engine))?;
        for (id, version) in [("other", "acceleration-v2"), ("fixture", "acceleration-v1")] {
            forget_component(&engine, id, version)?;
            assert_eq!(fs::read(certificate_path(&engine))?, original);
            let state = engine.acceleration.lock().unwrap();
            assert_eq!(state.status.state, "active");
            assert_eq!(state.status.version.as_deref(), Some("acceleration-v2"));
        }
        forget_component(&engine, "fixture", "acceleration-v2")?;
        assert!(!certificate_path(&engine).exists());
        let state = engine.acceleration.lock().unwrap();
        assert!(state.status.state.is_empty());
        assert!(state.status.component_id.is_none());
        assert!(state.status.version.is_none());
        assert!(state.status.report.is_none());
        Ok(())
    }
    #[test]
    fn removal_rejects_a_test_and_clears_matching_failed_state_without_certificate() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        engine.acceleration.lock().unwrap().status = Status {
            state: "testing".into(),
            component_id: Some("fixture".into()),
            version: Some("acceleration-v1".into()),
            ..Default::default()
        };
        let error = engine
            .remove_acceleration_component("fixture", "acceleration-v1")
            .unwrap_err();
        assert!(error.to_string().contains("testing to finish"));
        assert_eq!(engine.acceleration.lock().unwrap().status.state, "testing");
        engine.acceleration.lock().unwrap().status.state = "test_failed".into();
        forget_component(&engine, "fixture", "acceleration-v2")?;
        assert_eq!(
            engine.acceleration.lock().unwrap().status.state,
            "test_failed"
        );
        forget_component(&engine, "fixture", "acceleration-v1")?;
        assert!(engine.acceleration.lock().unwrap().status.state.is_empty());
        Ok(())
    }
    #[test]
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn status_revalidates_a_persisted_opt_in_before_the_first_job() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        fs::create_dir_all(root.path().join("accelerators"))?;
        // A persisted file is insufficient: the usual selector must reject an
        // unverified report even when no generation has run in this Engine.
        let trial = Trial {
            startup_ms: 0,
            requests_ms: vec![1, 1],
            total_ms: 2,
            peak_rss_mib: None,
            runtime_gpu_buffer_mib: None,
        };
        crate::preferences::atomic_json(
            &certificate_path(&engine),
            &Certificate {
                schema: 1,
                component_id: "fixture".into(),
                version: "acceleration-fixture".into(),
                device: "CUDA0".into(),
                binding: "unverified".into(),
                report: Report {
                    cpu: trial.clone(),
                    gpu: trial,
                    faster: false,
                },
            },
        )?;
        let status = engine.acceleration_status();
        assert_eq!(status.state, "test_required");
        assert_eq!(
            status.reason.as_deref(),
            Some("configuration_or_driver_changed")
        );
        assert!(!certificate_path(&engine).exists());
        Ok(())
    }
    #[test]
    fn status_does_not_replace_an_in_progress_test_with_a_persisted_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        fs::create_dir_all(root.path().join("accelerators"))?;
        fs::write(certificate_path(&engine), b"not a certificate")?;
        engine.acceleration.lock().unwrap().status.state = "testing".into();
        assert_eq!(engine.acceleration_status().state, "testing");
        assert!(certificate_path(&engine).exists());
        Ok(())
    }
    #[test]
    fn status_query_waits_for_newer_test_or_disable_decisions() -> Result<()> {
        use std::sync::mpsc;
        for testing in [true, false] {
            let root = tempfile::tempdir()?;
            let engine = Engine::open(root.path().into())?;
            fs::create_dir_all(root.path().join("accelerators"))?;
            fs::write(certificate_path(&engine), b"old certificate")?;
            let config = engine.config_lock.lock().unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (result_tx, result_rx) = mpsc::channel();
            let reader = engine.clone();
            let query = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                result_tx.send(reader.acceleration_status().state).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(5))?;
            // The query began with empty status while a configuration action
            // owns its gate. It must wait, not read/delete the old certificate.
            assert!(matches!(
                result_rx.recv_timeout(Duration::from_millis(200)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert!(certificate_path(&engine).exists());
            if testing {
                engine.acceleration.lock().unwrap().status.state = "testing".into();
                fs::write(certificate_path(&engine), b"new test certificate")?;
            } else {
                fs::remove_file(certificate_path(&engine))?;
                engine.acceleration.lock().unwrap().status = Status::default();
            }
            drop(config);
            assert_eq!(
                result_rx.recv_timeout(Duration::from_secs(5))?,
                if testing { "testing" } else { "" }
            );
            query.join().expect("status query panicked");
            if testing {
                assert_eq!(
                    fs::read(certificate_path(&engine))?,
                    b"new test certificate"
                );
            } else {
                assert!(!certificate_path(&engine).exists());
            }
        }
        Ok(())
    }
    fn test_gpu(name: &str, integrated: Option<bool>) -> crate::hardware::GpuDevice {
        crate::hardware::GpuDevice {
            local_id: "00000000:00000001".into(),
            name: name.into(),
            vendor: "other".into(),
            vendor_id: 0,
            device_id: 0,
            driver: None,
            driver_version: None,
            dedicated_memory_bytes: None,
            shared_memory_bytes: None,
            budget_bytes: None,
            budget_source: None,
            integrated,
        }
    }
    #[test]
    fn device_selection_requires_real_backend_free_memory_and_offload() -> Result<()> {
        let listing = "Available devices:\n CUDA0: GTX (4096 MiB, 3500 MiB free)\n CUDA1: Another (8192 MiB, 7000 MiB free)\n Vulkan0: AMD (8192 MiB, 6000 MiB free)\n";
        assert_eq!(choose_device(listing, Backend::Cuda, 4000, &[])?, "CUDA1");
        assert_eq!(
            choose_device(listing, Backend::Vulkan, 2000, &[])?,
            "Vulkan0"
        );
        assert!(choose_device(listing, Backend::Cuda, 9000, &[]).is_err());
        assert!(choose_device("CUDA0: unknown memory", Backend::Cuda, 2000, &[]).is_err());
        assert!(choose_device(listing, Backend::Cpu, 2000, &[]).is_err());
        assert!(choose_device("Available devices:\n", Backend::Vulkan, 2000, &[]).is_err());
        // Actual `--list-devices` output on an RTX 3060 Laptop / Iris Xe hybrid laptop.
        let hybrid = "Available devices:\n  Vulkan0: NVIDIA GeForce RTX 3060 Laptop GPU (5994 MiB, 5226 MiB free)\n  Vulkan1: Intel(R) Iris(R) Xe Graphics (8002 MiB, 7346 MiB free)\n";
        let hybrid_devices = [
            test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", Some(false)),
            test_gpu("Intel(R) Iris(R) Xe Graphics", Some(true)),
        ];
        assert_eq!(
            choose_device(hybrid, Backend::Vulkan, 2000, &[])?,
            "Vulkan1"
        );
        assert_eq!(
            choose_device(hybrid, Backend::Vulkan, 2000, &hybrid_devices)?,
            "Vulkan0"
        );
        // The iGPU remains a candidate when the discrete GPU cannot fit the model.
        assert_eq!(
            choose_device(hybrid, Backend::Vulkan, 6000, &hybrid_devices)?,
            "Vulkan1"
        );
        assert!(choose_device(hybrid, Backend::Vulkan, 9000, &hybrid_devices).is_err());
        assert!(!offloaded("offloaded 0/29 layers to GPU"));
        assert!(offloaded("llama_model_load: offloaded 29/29 layers to GPU"));
        assert!(!correct_facts(
            &json!({"day":"Friday","rejected_day":"Thursday","budget":3000,"approved":true})
        ));
        assert!(correct_facts(
            &json!({"day":"thursday","rejected_day":"friday","budget":3000,"approved":false})
        ));
        assert!(!correct_facts(
            &json!({"day":"Thursday","rejected_day":"Thursday","budget":3000,"approved":false})
        ));
        assert!(!correct_facts(
            &json!({"day":"Thursday","rejected_day":"Friday","budget":3000,"approved":true})
        ));
        assert_eq!(gpu_buffers("llama: CUDA0 model buffer size = 1000.25 MiB\nllama: CUDA0 KV buffer size = 40.00 MiB\n"), Some(1040.25));
        assert_eq!(
            gpu_buffers("CUDA device found, no memory measurement"),
            None
        );
        Ok(())
    }
    #[test]
    fn choose_device_ranks_discrete_above_unknown_and_integrated_devices() -> Result<()> {
        // Hybrid AMD 2 GiB UMA iGPU listed before discrete GPU.
        let amd_hybrid = "Available devices:\r\n  Vulkan0: AMD Radeon(TM) Graphics (8192 MiB, 7600 MiB free)\r\n  Vulkan1: NVIDIA GeForce RTX 3060 Laptop GPU (5994 MiB, 5226 MiB free)\r\n";
        let amd_devices = [
            test_gpu("AMD Radeon(TM) Graphics", Some(true)),
            test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", Some(false)),
        ];
        assert_eq!(
            choose_device(amd_hybrid, Backend::Vulkan, 2000, &amd_devices)?,
            "Vulkan1"
        );

        // Known discrete GPU beats an unmatched software Vulkan ICD (e.g. llvmpipe)
        // or an iGPU whose Vulkan name differs slightly from DXGI.
        let with_sw = "Available devices:\n  Vulkan0: NVIDIA GeForce RTX 3060 Laptop GPU (5994 MiB, 5226 MiB free)\n  Vulkan1: llvmpipe (LLVM 19.1.7, 256 bits) (16384 MiB, 14000 MiB free)\n";
        let only_dgpu = [test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", Some(false))];
        assert_eq!(
            choose_device(with_sw, Backend::Vulkan, 2000, &only_dgpu)?,
            "Vulkan0"
        );

        // Unmatched discrete GPU still beats a confirmed integrated GPU.
        let only_igpu = [test_gpu("AMD Radeon(TM) Graphics", Some(true))];
        assert_eq!(
            choose_device(amd_hybrid, Backend::Vulkan, 2000, &only_igpu)?,
            "Vulkan1"
        );

        // iGPU-only host still selects the integrated GPU.
        let igpu_only =
            "Available devices:\n  Vulkan0: AMD Radeon(TM) Graphics (8192 MiB, 7000 MiB free)\n";
        assert_eq!(
            choose_device(igpu_only, Backend::Vulkan, 2000, &only_igpu)?,
            "Vulkan0"
        );

        // Multi-dGPU chooses the discrete GPU with the most free memory over an iGPU.
        let multi = "Available devices:\n  Vulkan0: NVIDIA GeForce RTX 3060 (5994 MiB, 5226 MiB free)\n  Vulkan1: NVIDIA GeForce RTX 4090 (24564 MiB, 22000 MiB free)\n  Vulkan2: Intel(R) Iris(R) Xe Graphics (32000 MiB, 30000 MiB free)\n";
        let multi_devices = [
            test_gpu("NVIDIA GeForce RTX 3060", Some(false)),
            test_gpu("NVIDIA GeForce RTX 4090", Some(false)),
            test_gpu("Intel(R) Iris(R) Xe Graphics", Some(true)),
        ];
        assert_eq!(
            choose_device(multi, Backend::Vulkan, 2000, &multi_devices)?,
            "Vulkan1"
        );

        // Duplicate DXGI adapter entries (e.g. indirect display with None + real discrete)
        // and trailing spaces in DXGI descriptions still classify accurately.
        let dup_and_padded = [
            test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", None),
            test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", Some(false)),
            test_gpu("AMD Radeon(TM) Graphics   ", Some(true)),
        ];
        assert_eq!(
            choose_device(amd_hybrid, Backend::Vulkan, 2000, &dup_and_padded)?,
            "Vulkan1"
        );

        // Unknown topology (e.g. Linux or older Windows without DXCore) falls back
        // to pure free-memory ordering.
        let all_unknown = [
            test_gpu("AMD Radeon(TM) Graphics", None),
            test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", None),
        ];
        assert_eq!(
            choose_device(amd_hybrid, Backend::Vulkan, 2000, &all_unknown)?,
            "Vulkan0"
        );

        // Conflicting integrated flags for the same name fall back to unknown tier.
        let conflicting = [
            test_gpu("AMD Radeon(TM) Graphics", Some(true)),
            test_gpu("AMD Radeon(TM) Graphics", Some(false)),
            test_gpu("NVIDIA GeForce RTX 3060 Laptop GPU", None),
        ];
        assert_eq!(
            choose_device(amd_hybrid, Backend::Vulkan, 2000, &conflicting)?,
            "Vulkan0"
        );
        Ok(())
    }
    #[test]
    fn gpu_failure_retries_once_and_cancellation_never_retries() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        let mut calls = 0;
        let result = with_cpu_fallback(&engine, || {
            calls += 1;
            reject(&engine, "fixture", true);
            bail!("fixture transport failure")
        }) as Result<()>;
        assert!(result.is_err());
        assert_eq!(calls, 2);
        engine.note_cancel.store(true, Ordering::SeqCst);
        calls = 0;
        let result = with_cpu_fallback(&engine, || {
            calls += 1;
            reject(&engine, "fixture", true);
            bail!("cancelled")
        }) as Result<()>;
        assert!(result.is_err());
        assert_eq!(calls, 1);
        // A cancellation result remains terminal even if the shared flag was
        // cleared before this frame observed it and a GPU failure was recorded.
        engine.note_cancel.store(false, Ordering::SeqCst);
        calls = 0;
        let result = with_cpu_fallback(&engine, || {
            calls += 1;
            reject(&engine, "fixture", true);
            Err(crate::model_integrity::VerificationCancelled.into())
        }) as Result<()>;
        assert!(crate::model_integrity::is_cancelled(&result.unwrap_err()));
        assert_eq!(calls, 1);
        Ok(())
    }
    #[test]
    #[ignore = "explicit developer GPU trial; never installs or activates a component"]
    fn live_developer_gpu_model_gate() -> Result<()> {
        let directory = std::path::PathBuf::from(std::env::var("OMASCRIBE_TEST_GPU_RUNTIME")?)
            .canonicalize()?;
        let kind = match std::env::var("OMASCRIBE_TEST_GPU_BACKEND").as_deref() {
            Ok("vulkan") => Backend::Vulkan,
            Ok("cuda") | Err(_) => Backend::Cuda,
            _ => bail!("Use cuda or vulkan for the explicit developer trial"),
        };
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        let prefs = engine.preferences.lock().unwrap().clone();
        let spec = LaunchSpec {
            backend: kind,
            directory: directory.clone(),
            device: Some(
                if kind == Backend::Cuda {
                    "CUDA0"
                } else {
                    "Vulkan0"
                }
                .into(),
            ),
            identity: "explicit-developer-trial".into(),
            selectors: SelectorEnv::capture(kind),
        };
        let tested = trial(&engine, &prefs, &spec);
        let log = fs::read_to_string(engine.root.join("llm-runtime.log")).unwrap_or_default();
        let output = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/benchmarks");
        fs::create_dir_all(&output)?;
        fn sha(path: &Path) -> Result<String> {
            let mut stream = fs::File::open(path)?;
            let mut digest = Sha256::new();
            let mut bytes = [0u8; 128 * 1024];
            loop {
                let size = stream.read(&mut bytes)?;
                if size == 0 {
                    break;
                }
                digest.update(&bytes[..size]);
            }
            Ok(format!("{:x}", digest.finalize()))
        }
        let report = json!({"schema":1,"kind":"explicit_developer_gpu_admission","passed":tested.is_ok() && offloaded(&log),
            "build":crate::build_identity(),"backend":kind.name(),"runtime_sha256":sha(&directory.join(crate::platform::executable("llama-server")))?,
            "model_sha256":sha(&engine.model_file(&prefs.llm_model)?)?,"threads":prefs.threads,"context":prefs.context_size,
            "trial":tested.as_ref().ok(),"error":tested.as_ref().err().map(|e|format!("{e:#}")),"offloaded":offloaded(&log),
            "limitation":"Two fixed fictional bilingual fact/negation requests. Not a full-meeting quality or warm throughput benchmark. No production component activation."});
        fs::write(
            output.join("developer-gpu-gate.json"),
            serde_json::to_vec_pretty(&report)?,
        )?;
        fs::write(output.join("developer-gpu-runtime.log"), log)?;
        tested?;
        anyhow::ensure!(report["offloaded"] == true, "GPU offload was not proven");
        Ok(())
    }
    #[test]
    #[ignore = "explicit real local CPU model test; no GPU performance claim"]
    fn live_cpu_model_gate() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::open(root.path().into())?;
        let prefs = engine.preferences.lock().unwrap().clone();
        let spec = LaunchSpec {
            backend: Backend::Cpu,
            directory: engine.runtime_dir.join("llama"),
            device: None,
            identity: String::new(),
            selectors: SelectorEnv::capture(Backend::Cpu),
        };
        let report = trial(&engine, &prefs, &spec)?;
        assert_eq!(report.requests_ms.len(), 2);
        assert_eq!(engine.llm_pid.load(Ordering::SeqCst), 0);
        let output = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts/benchmarks/acceleration-cpu-gate.json");
        fs::create_dir_all(output.parent().unwrap())?;
        fn file_sha(path: &Path) -> Result<String> {
            let mut input = fs::File::open(path)?;
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 128 * 1024];
            loop {
                let n = input.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buffer[..n]);
            }
            Ok(format!("{:x}", hasher.finalize()))
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let git_sha = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["rev-parse", "HEAD"])
            .output()?;
        let dirty = !std::process::Command::new("git")
            .current_dir(&repo)
            .args(["diff", "--quiet", "HEAD", "--", "crates/core"])
            .status()?
            .success();
        let evidence = json!({"schema":1,"kind":"cpu_local_admission","git_sha":String::from_utf8_lossy(&git_sha.stdout).trim(),"core_tracked_changes":dirty,
            "inference_sources_sha256":hash(&(include_str!("acceleration.rs"),include_str!("inference.rs"),include_str!("inference_worker.rs"),include_str!("components.rs"),include_str!("hardware.rs")))?,
            "runtime":{"sha256":file_sha(&spec.directory.join(crate::platform::executable("llama-server")))?,"build_info":serde_json::from_slice::<Value>(&fs::read(spec.directory.join("build-info.json"))?)?},
            "model":{"id":prefs.llm_model,"sha256":file_sha(&engine.model_file(&prefs.llm_model)?)?,"threads":prefs.threads,"context":prefs.context_size,"resource_mode":prefs.resource_mode,"budget_mib":crate::inference::budget_mib(&prefs)},
            "corpus":"two fixed synthetic English/Chinese fact and negation requests in acceleration::trial", "result":report});
        fs::write(output, serde_json::to_vec_pretty(&evidence)?)?;
        Ok(())
    }
}
