use crate::metrics::{self, Metric};
use anyhow::{bail, Result};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};

mod cpu_members;
pub mod gpu_memory;
mod ipmi;
mod sensors;

const MAX_BODY: usize = 4 * 1024 * 1024;
const BACKOFF_BASE: u64 = 180;
const BACKOFF_MAX: u64 = 1800;
const MAX_REQUESTS_PER_SCRAPE: usize = 96;
/// PSU AC input sensors of the 1U10E, whose Redfish service reports no PSU power.
const IPMI_1U10E_INPUTS: [&str; 2] = ["PWR_PSU1_PIN", "PWR_PSU2_PIN"];
/// Repeated failed logins could lock the shared monitoring account, so back off quickly.
const IPMI_BACKOFF_BASE: u64 = 900;
const IPMI_BACKOFF_MAX: u64 = 14_400;
const POWER_UNKNOWN: u8 = 0;
const POWER_ON: u8 = 1;
const POWER_OFF: u8 = 2;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
enum Profile {
    #[default]
    #[serde(rename = "asrockrack_b300_8u16x")]
    AsrockrackB3008u16x,
    #[serde(rename = "tyan_b8037")]
    TyanB8037,
    #[serde(rename = "asrockrack_1u10e")]
    Asrockrack1u10e,
    #[serde(rename = "asrockrack_1u12e")]
    Asrockrack1u12e,
}

impl Profile {
    fn id(self) -> &'static str {
        match self {
            Self::AsrockrackB3008u16x => "asrockrack_b300_8u16x",
            Self::TyanB8037 => "tyan_b8037",
            Self::Asrockrack1u10e => "asrockrack_1u10e",
            Self::Asrockrack1u12e => "asrockrack_1u12e",
        }
    }

    fn model(self) -> &'static str {
        match self {
            Self::AsrockrackB3008u16x => "8U16X-GNR2",
            Self::TyanB8037 => "B8037T73X4-200PE4HR-L",
            Self::Asrockrack1u10e => "1U10E-ICX2",
            Self::Asrockrack1u12e => "1U12E-EGS2-EVAC",
        }
    }

    fn device_type(self) -> &'static str {
        match self {
            Self::AsrockrackB3008u16x => "gpu_server",
            Self::TyanB8037 | Self::Asrockrack1u10e | Self::Asrockrack1u12e => "cpu_server",
        }
    }

    fn system_path(self) -> &'static str {
        match self {
            Self::AsrockrackB3008u16x => "/redfish/v1/Systems/System_0",
            Self::TyanB8037 | Self::Asrockrack1u10e | Self::Asrockrack1u12e => {
                "/redfish/v1/Systems/Self"
            }
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetConfig {
    address: String,
    /// IDC-local reference, not a password. Required only by identity-v2 binding checks.
    #[serde(default)]
    credential_ref: Option<String>,
    username: String,
    password: String,
    #[serde(default)]
    insecure_tls: bool,
    /// Legacy files without a profile remain B300-only. Other models must opt in.
    #[serde(default)]
    profile: Profile,
    /// Explicit IDC opt-in. Never enabled by a central scrape query alone.
    #[serde(default)]
    slow_drive_wear: bool,
    /// IDC opt-in; use the coordinated GPU memory cache instead of duplicate GETs.
    #[serde(default)]
    gpu_memory_state: bool,
}

#[derive(Default)]
struct Circuit {
    until: Option<Instant>,
    forbidden: bool,
    strikes: u32,
    timeouts: u32,
}

/// IPMI lookup hints and failure backoff, separate from the Redfish circuit.
#[derive(Default)]
struct IpmiState {
    records: Option<ipmi::Records>,
    until: Option<Instant>,
    strikes: u32,
}

impl IpmiState {
    /// The first failure retries on the next scrape; later ones wait 15 min, 30 min .. 4 h.
    fn note_failure(&mut self) {
        self.strikes = self.strikes.saturating_add(1);
        self.until = (self.strikes > 1).then(|| {
            let factor = 1u64 << (self.strikes - 2).min(8);
            Instant::now() + Duration::from_secs((IPMI_BACKOFF_BASE * factor).min(IPMI_BACKOFF_MAX))
        });
    }
}

pub struct Target {
    base: reqwest::Url,
    /// Set only for profiles that read input power over IPMI.
    ipmi_address: Option<Ipv4Addr>,
    ipmi: Mutex<IpmiState>,
    address: String,
    credential_ref: Option<String>,
    username: String,
    password: String,
    client: reqwest::Client,
    pub scrape_lock: Mutex<()>,
    pub fast_lock: Mutex<()>,
    circuit: Mutex<Circuit>,
    profile: Profile,
    pub slow_drive_wear: bool,
    pub gpu_memory_state: bool,
    pub gpu_memory_snapshot: Mutex<Option<crate::gpu_memory::Snapshot>>,
    pub slow_lock: Mutex<()>,
    pub slow_snapshot: Mutex<Option<String>>,
    pub slow_due: Mutex<Option<Instant>>,
    sensors: Mutex<sensors::Cache>,
    cpu_members: Mutex<cpu_members::Cache>,
    power_state: std::sync::atomic::AtomicU8,
}

#[derive(Debug)]
enum FetchError {
    Http(u16),
    Timeout,
    Transport,
    InvalidJson,
    TooLarge,
}

impl FetchError {
    fn reason(&self) -> &'static str {
        match self {
            Self::Http(403) => "http_403",
            Self::Http(_) => "http_error",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::InvalidJson => "invalid_json",
            Self::TooLarge => "body_too_large",
        }
    }
}

impl Target {
    pub fn enable_b300_drive_wear(&mut self) {
        if self.profile == Profile::AsrockrackB3008u16x {
            self.slow_drive_wear = true;
        }
    }

    pub fn address(&self) -> &str {
        &self.address
    }
    pub fn binding_matches(&self, address: &str, profile: &str, credential_ref: &str) -> bool {
        self.address == address
            && self.profile.id() == profile
            && self.credential_ref.as_deref() == Some(credential_ref)
            && !credential_ref.is_empty()
    }
    pub fn capabilities(&self) -> Value {
        let mut value = crate::capabilities::profile(
            self.profile.id(),
            self.profile.model(),
            self.profile.device_type(),
        );
        if self.slow_drive_wear {
            if let Some(capability) = value["capabilities"]
                .as_array_mut()
                .and_then(|items| items.iter_mut().find(|c| c["id"] == "drive_wear"))
            {
                capability["state"] = serde_json::json!("conditional");
                capability["reason"] = serde_json::json!("IDC opt-in slow snapshot with its own observation timestamp and 90s active batch budget");
            }
        }
        value
    }
    pub fn new(config: TargetConfig) -> Result<Self> {
        let address: Ipv4Addr = config.address.parse()?;
        if !address.is_private()
            || address.is_loopback()
            || address.is_link_local()
            || address.is_unspecified()
            || config.username.is_empty()
            || config.password.is_empty()
        {
            bail!("invalid private BMC target or missing credentials");
        }
        let base = reqwest::Url::parse(&format!("https://{address}/"))?;
        let ipmi_address = (config.profile == Profile::Asrockrack1u10e).then_some(address);
        let mut target = Self::with_base(config, base)?;
        target.ipmi_address = ipmi_address;
        Ok(target)
    }

    fn with_base(config: TargetConfig, base: reqwest::Url) -> Result<Self> {
        if config.slow_drive_wear && config.profile != Profile::AsrockrackB3008u16x {
            bail!("slow drive wear is currently supported only by B300 profile");
        }
        if config.gpu_memory_state && config.profile != Profile::AsrockrackB3008u16x {
            bail!("GPU memory state is currently supported only by B300 profile");
        }
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(config.insecure_tls)
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            base,
            ipmi_address: None,
            ipmi: Mutex::new(IpmiState::default()),
            address: config.address,
            credential_ref: config.credential_ref,
            username: config.username,
            password: config.password,
            client,
            scrape_lock: Mutex::new(()),
            fast_lock: Mutex::new(()),
            circuit: Mutex::new(Circuit::default()),
            profile: config.profile,
            slow_drive_wear: config.slow_drive_wear,
            gpu_memory_state: config.gpu_memory_state,
            gpu_memory_snapshot: Mutex::new(None),
            slow_lock: Mutex::new(()),
            slow_snapshot: Mutex::new(None),
            slow_due: Mutex::new(None),
            sensors: Mutex::new(sensors::Cache::default()),
            cpu_members: Mutex::new(cpu_members::Cache::default()),
            power_state: std::sync::atomic::AtomicU8::new(POWER_UNKNOWN),
        })
    }

    pub fn is_powered_off(&self) -> bool {
        self.power_state.load(std::sync::atomic::Ordering::Relaxed) == POWER_OFF
    }

    pub fn power_state_known(&self) -> bool {
        self.power_state.load(std::sync::atomic::Ordering::Relaxed) != POWER_UNKNOWN
    }

    pub fn set_powered_off(&self, off: bool) {
        self.power_state.store(
            if off { POWER_OFF } else { POWER_ON },
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn clear_power_state(&self) {
        self.power_state
            .store(POWER_UNKNOWN, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn system_path(&self) -> &'static str {
        self.profile.system_path()
    }

    #[cfg(test)]
    fn mock(base: &str) -> Self {
        Self::mock_profile(base, Profile::AsrockrackB3008u16x)
    }

    #[cfg(test)]
    fn mock_profile(base: &str, profile: Profile) -> Self {
        Self::with_base(
            TargetConfig {
                address: "10.0.0.1".into(),
                credential_ref: None,
                username: "test".into(),
                password: "secret".into(),
                insecure_tls: false,
                profile,
                slow_drive_wear: false,
                gpu_memory_state: false,
            },
            reqwest::Url::parse(base).expect("mock URL"),
        )
        .expect("mock target")
    }

    async fn get(&self, path: &str, inflight: &Semaphore) -> Result<Value, FetchError> {
        self.get_with_timeout(path, inflight, Duration::from_secs(15))
            .await
    }
    async fn get_with_timeout(
        &self,
        path: &str,
        inflight: &Semaphore,
        timeout: Duration,
    ) -> Result<Value, FetchError> {
        if !safe_path(path) {
            return Err(FetchError::Transport);
        }
        let url = self.base.join(path).map_err(|_| FetchError::Transport)?;
        // Wait for local concurrency admission outside the per-BMC request timeout so
        // queueing behind other targets never falsely trips this BMC's timeout breaker.
        let _permit = inflight
            .acquire()
            .await
            .map_err(|_| FetchError::Transport)?;
        tokio::time::timeout(timeout, async {
            let response = self
                .client
                .get(url)
                .timeout(timeout)
                .basic_auth(&self.username, Some(&self.password))
                .header(reqwest::header::CONNECTION, "close")
                .send()
                .await
                .map_err(classify_request)?;
            if !response.status().is_success() {
                return Err(FetchError::Http(response.status().as_u16()));
            }
            if response
                .content_length()
                .is_some_and(|n| n > MAX_BODY as u64)
            {
                return Err(FetchError::TooLarge);
            }
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(classify_request)?;
                if body.len().saturating_add(chunk.len()) > MAX_BODY {
                    return Err(FetchError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&body).map_err(|_| FetchError::InvalidJson)
        })
        .await
        .unwrap_or(Err(FetchError::Timeout))
    }

    async fn blocked(&self) -> Option<bool> {
        let state = self.circuit.lock().await;
        state
            .until
            .filter(|until| *until > Instant::now())
            .map(|_| state.forbidden)
    }

    async fn note_forbidden(&self) {
        let mut state = self.circuit.lock().await;
        state.strikes = state.strikes.saturating_add(1);
        state.timeouts = 0;
        state.forbidden = true;
        state.until = Some(Instant::now() + backoff(state.strikes));
    }

    pub async fn note_timeout(&self) {
        let mut state = self.circuit.lock().await;
        state.timeouts = state.timeouts.saturating_add(1);
        if state.timeouts >= 2 {
            state.strikes = state.strikes.saturating_add(1);
            state.forbidden = false;
            state.until = Some(Instant::now() + backoff(state.strikes));
        }
    }

    async fn clear_circuit(&self) {
        *self.circuit.lock().await = Circuit::default();
    }
}

fn backoff(strikes: u32) -> Duration {
    Duration::from_secs(
        BACKOFF_BASE
            .saturating_mul(1_u64 << strikes.saturating_sub(1).min(4))
            .min(BACKOFF_MAX),
    )
}

fn classify_request(error: reqwest::Error) -> FetchError {
    if error.is_timeout() {
        FetchError::Timeout
    } else {
        FetchError::Transport
    }
}

fn safe_path(path: &str) -> bool {
    path.starts_with("/redfish/v1/")
        && !path.contains("..")
        && path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/_-.$?=()*&".contains(&c))
}

fn refs(value: &Value, key: &str, max: usize) -> Vec<String> {
    value[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["@odata.id"].as_str())
        .filter(|path| safe_path(path))
        .take(max)
        .map(str::to_owned)
        .collect()
}

fn path_group(path: &str) -> &'static str {
    if path.contains("MetricReports/") {
        return "gpu";
    }
    if path.contains("Storage") || path.contains("Drives") {
        "drives"
    } else if path.contains("Ethernet") || path.contains("PCIe") {
        "network"
    } else if path.contains("Thermal")
        || path.contains("Power")
        || path.contains("Sensors")
        || path.contains("EnvironmentMetrics")
    {
        "power"
    } else if path.contains("HGX") {
        "gpu"
    } else if path.contains("Processors") || path.contains("Memory") {
        "compute"
    } else {
        "health"
    }
}

const B300_THERMAL: &str = "/redfish/v1/Chassis/BMC_0/Thermal";
const B300_FANS: &str = "/redfish/v1/Chassis/BMC_0/ThermalSubsystem/Fans";

/// A slow batch never takes the lock for the entire batch. A waiting fast scrape
/// gets the fair mutex before the next slow GET. At most one 30s request delays it.
pub async fn collect_drive_wear(name: &str, target: &Target) -> Collection {
    let mut out = Collection::failed();
    out.errors = 0;
    if !target.slow_drive_wear || target.is_powered_off() || target.blocked().await.is_some() {
        return out;
    }
    let read = |path: String| async move {
        let _guard = target.scrape_lock.lock().await;
        target
            .get_with_timeout(&path, &Semaphore::new(1), Duration::from_secs(30))
            .await
    };
    let storage =
        match read("/redfish/v1/Systems/System_0/Storage?$expand=*($levels=1)".into()).await {
            Ok(value) => value,
            Err(error) => {
                out.errors = 1;
                tracing::warn!(
                    target = name,
                    reason = error.reason(),
                    "slow Redfish storage read failed"
                );
                if matches!(error, FetchError::Http(403)) {
                    target.note_forbidden().await;
                    out.blocked = true;
                }
                return out;
            }
        };
    let Some(units) = storage["Members"].as_array() else {
        out.errors = 1;
        return out;
    };
    if units.len() > 32 || !storage["Members@odata.nextLink"].is_null() {
        out.errors = 1;
        return out;
    }
    let paths: Vec<String> = units
        .iter()
        .flat_map(|unit| refs(unit, "Drives", 17))
        .collect();
    if paths.is_empty()
        || paths.len() > 16
        || paths
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != paths.len()
        || units.iter().any(|unit| {
            unit["Drives"]
                .as_array()
                .is_some_and(|links| refs(unit, "Drives", 17).len() != links.len())
        })
    {
        out.errors = 1;
        return out;
    }
    out.up = true;
    for path in paths {
        match read(path).await {
            Ok(value) => metrics::drive_wear(&mut out.samples, &value),
            Err(error) => {
                out.errors += 1;
                tracing::warn!(
                    target = name,
                    reason = error.reason(),
                    "slow Redfish read failed"
                );
                if matches!(error, FetchError::Http(403)) {
                    target.note_forbidden().await;
                    out.blocked = true;
                    break;
                }
            }
        }
    }
    out
}

pub struct Collection {
    pub samples: Vec<Metric>,
    pub up: bool,
    pub blocked: bool,
    pub errors: u32,
    requests: usize,
    budget_exhausted: bool,
    pub failed_groups: std::collections::BTreeSet<&'static str>,
    pub b300_thermal_groups: bool,
    pub cpu_chassis_input: bool,
    pub powered_off: bool,
}

impl Collection {
    pub fn failed() -> Self {
        Self {
            samples: Vec::new(),
            up: false,
            blocked: false,
            errors: 1,
            requests: 0,
            budget_exhausted: false,
            failed_groups: Default::default(),
            b300_thermal_groups: false,
            cpu_chassis_input: false,
            powered_off: false,
        }
    }

    async fn fetch(
        &mut self,
        name: &str,
        target: &Target,
        inflight: &Semaphore,
        path: &str,
    ) -> Option<Value> {
        self.fetch_group(name, target, inflight, path, path_group(path), false)
            .await
    }

    async fn fetch_group(
        &mut self,
        name: &str,
        target: &Target,
        inflight: &Semaphore,
        path: &str,
        group: &'static str,
        allow_not_found: bool,
    ) -> Option<Value> {
        if self.blocked {
            self.failed_groups.insert(group);
            return None;
        }
        if self.requests >= MAX_REQUESTS_PER_SCRAPE {
            self.failed_groups.insert(group);
            if !self.budget_exhausted {
                self.errors = self.errors.saturating_add(1);
                self.budget_exhausted = true;
            }
            return None;
        }
        self.requests += 1;
        match target.get(path, inflight).await {
            Ok(value) => Some(value),
            Err(FetchError::Http(404)) if allow_not_found => None,
            Err(error) => {
                self.failed_groups.insert(group);
                tracing::warn!(
                    target = name,
                    path,
                    reason = error.reason(),
                    "Redfish read failed"
                );
                self.errors = self.errors.saturating_add(1);
                if matches!(error, FetchError::Http(403)) {
                    target.note_forbidden().await;
                    self.blocked = true;
                }
                None
            }
        }
    }

    async fn fetch_members(
        &mut self,
        name: &str,
        target: &Target,
        inflight: &Semaphore,
        path: &str,
        limit: usize,
    ) -> Option<Vec<Value>> {
        let collection = self.fetch(name, target, inflight, path).await?;
        let Some(members) = collection["Members"].as_array() else {
            self.failed_groups.insert(path_group(path));
            self.errors = self.errors.saturating_add(1);
            return None;
        };
        if members.len() > limit
            || !collection["Members@odata.nextLink"].is_null()
            || collection["Members@odata.count"]
                .as_u64()
                .is_some_and(|count| count != members.len() as u64)
        {
            self.failed_groups.insert(path_group(path));
            self.errors = self.errors.saturating_add(1);
            return None;
        }
        let paths = refs(&collection, "Members", limit);
        if paths.len() != members.len() {
            self.failed_groups.insert(path_group(path));
            self.errors = self.errors.saturating_add(1);
            return None;
        }
        let mut values = Vec::with_capacity(paths.len());
        for path in paths {
            values.push(self.fetch(name, target, inflight, &path).await?);
        }
        Some(values)
    }

    fn advertised_link(&mut self, value: &Value, key: &str) -> Option<String> {
        let advertised = value.get(key).filter(|value| !value.is_null())?;
        match advertised["@odata.id"].as_str() {
            Some(path) if safe_path(path) => Some(path.to_owned()),
            _ => {
                self.failed_groups.insert(path_group(key));
                self.errors = self.errors.saturating_add(1);
                None
            }
        }
    }
}

async fn collect_cpu(
    name: &str,
    target: &Target,
    inflight: &Semaphore,
    out: &mut Collection,
    system: &Value,
) {
    let rolling = target.profile == Profile::Asrockrack1u12e;
    let mut specs = Vec::new();
    if rolling {
        collect_cpu_chassis(name, target, inflight, out).await;
    }
    if let Some(path) = out.advertised_link(system, "Processors") {
        if rolling {
            specs.push(cpu_members::Spec::new("processors", path, 8));
        } else if let Some(items) = out.fetch_members(name, target, inflight, &path, 8).await {
            metrics::processors(&mut out.samples, &serde_json::json!({"Members": items}));
        }
    }
    if let Some(path) = out.advertised_link(system, "Memory") {
        if rolling {
            specs.push(cpu_members::Spec::new("memory", path, 64));
        } else if let Some(items) = out.fetch_members(name, target, inflight, &path, 64).await {
            metrics::memory(&mut out.samples, &serde_json::json!({"Members": items}));
        }
    }
    if let Some(path) = out.advertised_link(system, "Storage") {
        if let Some(units) = out.fetch_members(name, target, inflight, &path, 8).await {
            let complete_links = units.iter().all(|unit| {
                unit["Drives"]
                    .as_array()
                    .is_some_and(|drives| refs(unit, "Drives", 17).len() == drives.len())
            });
            let drive_paths: Vec<String> = units
                .iter()
                .flat_map(|unit| refs(unit, "Drives", 17))
                .collect();
            let unique_links = drive_paths
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == drive_paths.len();
            if complete_links && unique_links && drive_paths.len() <= 16 {
                let mut drives = Vec::with_capacity(drive_paths.len());
                for path in &drive_paths {
                    if let Some(drive) = out.fetch(name, target, inflight, path).await {
                        metrics::drive(&mut out.samples, &drive);
                        drives.push(drive);
                    }
                }
                if drives.len() == drive_paths.len()
                    && !metrics::nvme_count(&mut out.samples, &drives)
                {
                    out.failed_groups.insert("drives");
                    out.errors = out.errors.saturating_add(1);
                }
            } else {
                out.failed_groups.insert("drives");
                out.errors = out.errors.saturating_add(1);
            }
        }
    }
    if let Some(path) = out.advertised_link(system, "EthernetInterfaces") {
        if rolling {
            specs.push(cpu_members::Spec::new("onboard", path, 16));
        } else if let Some(items) = out.fetch_members(name, target, inflight, &path, 16).await {
            metrics::nics(
                &mut out.samples,
                &serde_json::json!({"Members": items}),
                "onboard",
            );
        }
    }
    if let Some(manager) = out
        .fetch(name, target, inflight, "/redfish/v1/Managers/Self")
        .await
    {
        metrics::manager(&mut out.samples, &manager);
        if let Some(path) = out.advertised_link(&manager, "EthernetInterfaces") {
            if rolling {
                specs.push(cpu_members::Spec::new("bmc", path, 8));
            } else if let Some(items) = out.fetch_members(name, target, inflight, &path, 8).await {
                metrics::nics(
                    &mut out.samples,
                    &serde_json::json!({"Members": items}),
                    "bmc",
                );
            }
        }
    }
    if rolling {
        cpu_members::collect(name, target, inflight, out, specs).await;
    } else {
        collect_cpu_chassis(name, target, inflight, out).await;
    }
}

async fn collect_cpu_chassis(
    name: &str,
    target: &Target,
    inflight: &Semaphore,
    out: &mut Collection,
) {
    if let Some(chassis) = out
        .fetch(name, target, inflight, "/redfish/v1/Chassis/Self")
        .await
    {
        metrics::chassis(&mut out.samples, &chassis);
        if let Some(path) = out.advertised_link(&chassis, "Thermal") {
            if let Some(value) = out.fetch(name, target, inflight, &path).await {
                metrics::thermal(&mut out.samples, &value);
            }
        }
        if let Some(path) = out.advertised_link(&chassis, "Power") {
            if let Some(value) = out.fetch(name, target, inflight, &path).await {
                if !metrics::power(&mut out.samples, &value) {
                    out.failed_groups.insert("power");
                    out.errors = out.errors.saturating_add(1);
                } else {
                    match target.profile {
                        Profile::TyanB8037 => {
                            metrics::tyan_chassis_input_power(&mut out.samples, &value)
                        }
                        Profile::Asrockrack1u12e => {
                            metrics::asrockrack_1u12e_chassis_input_power(&mut out.samples, &value);
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(path) = out.advertised_link(&chassis, "Sensors") {
            if target.profile == Profile::Asrockrack1u12e {
                sensors::collect(name, target, inflight, out, &path).await;
            } else if let Some(items) = out.fetch_members(name, target, inflight, &path, 64).await {
                for sensor in items {
                    metrics::sensor(&mut out.samples, &sensor);
                }
            }
        }
    }
}

/// Runs after the Redfish requests, under the same per-BMC lock, so the two never overlap.
/// A failure only fails `chassis_input`; it is not a Redfish error and never yields a zero.
async fn collect_ipmi_input_power(
    name: &str,
    target: &Target,
    inflight: &Semaphore,
    out: &mut Collection,
) {
    let Some(address) = target.ipmi_address else {
        return;
    };
    let mut state = target.ipmi.lock().await;
    if out.blocked || state.until.is_some_and(|until| Instant::now() < until) {
        out.failed_groups.insert("chassis_input");
        return;
    }
    let Ok(_permit) = inflight.acquire().await else {
        return;
    };
    let (username, password) = (target.username.clone(), target.password.clone());
    let mut records = state.records.take();
    let round = tokio::task::spawn_blocking(move || {
        let result = ipmi::input_power(
            address.into(),
            &username,
            &password,
            &IPMI_1U10E_INPUTS,
            &mut records,
        );
        (result, records)
    })
    .await;
    let reason = match round {
        Ok((Ok(watts), records)) => {
            *state = IpmiState {
                records,
                ..Default::default()
            };
            metrics::ipmi_chassis_input_power(&mut out.samples, watts);
            return;
        }
        Ok((Err(error), records)) => {
            state.records = records;
            error.reason()
        }
        Err(_) => "worker",
    };
    state.note_failure();
    out.failed_groups.insert("chassis_input");
    tracing::warn!(target = name, reason, "IPMI input power round failed");
}

pub async fn collect(name: &str, target: &Target, inflight: &Semaphore) -> Collection {
    let b300_thermal_groups = target.profile == Profile::AsrockrackB3008u16x;
    let cpu_chassis_input = target.ipmi_address.is_some()
        || matches!(
            target.profile,
            Profile::TyanB8037 | Profile::Asrockrack1u12e
        );
    if let Some(forbidden) = target.blocked().await {
        let mut failed_groups: std::collections::BTreeSet<&'static str> =
            ["health", "compute", "drives", "network", "power"].into();
        if b300_thermal_groups {
            failed_groups.insert("gpu");
        }
        return Collection {
            samples: Vec::new(),
            up: forbidden,
            blocked: forbidden,
            errors: 1,
            requests: 0,
            budget_exhausted: false,
            failed_groups,
            b300_thermal_groups,
            cpu_chassis_input,
            powered_off: false,
        };
    }
    let mut out = Collection {
        samples: Vec::new(),
        up: false,
        blocked: false,
        errors: 0,
        requests: 1,
        budget_exhausted: false,
        failed_groups: Default::default(),
        b300_thermal_groups,
        cpu_chassis_input,
        powered_off: false,
    };
    let probe = target
        .get_with_timeout(
            target.profile.system_path(),
            inflight,
            Duration::from_secs(10),
        )
        .await;
    let system = match probe {
        Ok(value) => value,
        Err(FetchError::Http(403)) => {
            target.note_forbidden().await;
            out.up = true;
            out.blocked = true;
            out.errors = 1;
            return out;
        }
        Err(FetchError::Timeout) => {
            target.note_timeout().await;
            out.errors = 1;
            return out;
        }
        Err(FetchError::Http(_)) => {
            out.errors = 1;
            return out;
        }
        Err(_) => {
            out.errors = 1;
            return out;
        }
    };
    target.clear_circuit().await;
    out.up = true;
    metrics::target_info(
        &mut out.samples,
        target.profile.id(),
        target.profile.model(),
        target.profile.device_type(),
    );
    metrics::system(&mut out.samples, &system);
    let powered_off = system["PowerState"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("Off"));
    target.set_powered_off(powered_off);
    out.powered_off = powered_off;

    if !b300_thermal_groups {
        collect_cpu(name, target, inflight, &mut out, &system).await;
        collect_ipmi_input_power(name, target, inflight, &mut out).await;
        return out;
    }

    // One request at a time per BMC. Do not parallelize these: AMI returns 403
    // and may block the caller's IP when the management controller is crowded.
    if let Some(v) = out
        .fetch(
            name,
            target,
            inflight,
            "/redfish/v1/Systems/System_0/Processors?$expand=*($levels=1)",
        )
        .await
    {
        metrics::processors(&mut out.samples, &v);
    }
    if let Some(v) = out
        .fetch(
            name,
            target,
            inflight,
            "/redfish/v1/Systems/System_0/Memory?$expand=*($levels=1)",
        )
        .await
    {
        metrics::memory(&mut out.samples, &v);
    }
    if !powered_off {
        if let Some(storage) = out
            .fetch(
                name,
                target,
                inflight,
                "/redfish/v1/Systems/System_0/Storage?$expand=*($levels=1)",
            )
            .await
        {
            if let Some(simple) = out
                .fetch(
                    name,
                    target,
                    inflight,
                    "/redfish/v1/Systems/System_0/SimpleStorage?$expand=*($levels=1)",
                )
                .await
            {
                if !metrics::b300_nvme_inventory(&mut out.samples, &storage, &simple) {
                    out.failed_groups.insert("drives");
                    out.errors = out.errors.saturating_add(1);
                }
            }
        }
    }
    if let Some(v) = out
        .fetch(
            name,
            target,
            inflight,
            "/redfish/v1/Systems/System_0/EthernetInterfaces?$expand=*($levels=1)",
        )
        .await
    {
        metrics::nics(&mut out.samples, &v, "onboard");
    }
    if let Some(v) = out
        .fetch(
            name,
            target,
            inflight,
            "/redfish/v1/Managers/BMC_0/EthernetInterfaces?$expand=*($levels=1)",
        )
        .await
    {
        metrics::nics(&mut out.samples, &v, "bmc");
    }
    if let Some(v) = out
        .fetch(name, target, inflight, "/redfish/v1/Managers/BMC_0")
        .await
    {
        metrics::manager(&mut out.samples, &v);
    }
    if let Some(v) = out
        .fetch_group(name, target, inflight, B300_THERMAL, "thermal", true)
        .await
    {
        metrics::thermal(&mut out.samples, &v);
    } else if !out.failed_groups.contains("thermal") {
        if let Some(fans) = sensors::directory(name, target, inflight, &mut out, B300_FANS).await {
            metrics::fan_count(&mut out.samples, fans.len());
        }
    }
    if !powered_off {
        if let Some(v) = out
            .fetch(
                name,
                target,
                inflight,
                "/redfish/v1/Chassis/BMC_0/PCIeDevices",
            )
            .await
        {
            metrics::pcie(&mut out.samples, &v);
        }
    }
    if powered_off {
        tracing::debug!(
            target = name,
            "skipping host-powered Storage/PCIe/HGX/Power Redfish reads while host PowerState is Off"
        );
    } else {
        if let Some(v) = out
            .fetch(name, target, inflight, "/redfish/v1/Chassis/HGX_Chassis_0")
            .await
        {
            metrics::gpu_board(&mut out.samples, &v);
        }
        if let Some(v) = out
            .fetch(
                name,
                target,
                inflight,
                "/redfish/v1/Chassis/HGX_Chassis_0/EnvironmentMetrics",
            )
            .await
        {
            metrics::board_power(&mut out.samples, &v);
        }
        if target.gpu_memory_state {
            // Use the coordinated read for both the hardware and alert paths.
            match target
                .gpu_memory_snapshot
                .lock()
                .await
                .as_ref()
                .filter(|s| s.fresh(metrics::epoch()))
            {
                Some(snapshot) => {
                    out.samples.extend(snapshot.inventory.iter().cloned());
                    if !snapshot.complete {
                        out.failed_groups.insert("gpu");
                        out.errors = out.errors.saturating_add(1);
                    }
                }
                None => {
                    out.failed_groups.insert("gpu");
                    out.errors = out.errors.saturating_add(1);
                }
            }
        } else if let Some(v) = out
            .fetch(
                name,
                target,
                inflight,
                "/redfish/v1/Systems/HGX_Baseboard_0/Processors",
            )
            .await
        {
            let gpu_refs: Vec<String> = refs(&v, "Members", 16)
                .into_iter()
                .filter(|path| {
                    path.rsplit('/')
                        .next()
                        .is_some_and(|id| id.starts_with("GPU_"))
                })
                .collect();
            metrics::gpu_slots(&mut out.samples, gpu_refs.len());
            let mut gpu_details = Vec::new();
            for reference in &gpu_refs {
                if let Some(gpu) = out.fetch(name, target, inflight, reference).await {
                    gpu_details.push((reference.as_str(), gpu));
                }
            }
            metrics::gpu_details(&mut out.samples, &gpu_details, gpu_refs.len());
        }
        if let Some(v) = out
            .fetch_group(
                name,
                target,
                inflight,
                "/redfish/v1/TelemetryService/MetricReports/HGX_PlatformEnvironmentMetrics_0",
                "gpu",
                true,
            )
            .await
        {
            metrics::gpu_environment(&mut out.samples, &v);
        }
        if !target.gpu_memory_state {
            if let Some(v) = out
                .fetch_group(
                    name,
                    target,
                    inflight,
                    "/redfish/v1/TelemetryService/MetricReports/HGX_MemoryMetrics_0",
                    "gpu",
                    true,
                )
                .await
            {
                metrics::gpu_memory(&mut out.samples, &v);
            }
        }
        if let Some(v) = out
            .fetch_group(
                name,
                target,
                inflight,
                "/redfish/v1/Chassis/BMC_0/Power",
                "chassis_input",
                true,
            )
            .await
        {
            metrics::b300_chassis_input_power(&mut out.samples, &v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{StatusCode, Uri},
        response::IntoResponse,
        routing::get,
        Json, Router,
    };
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    #[tokio::test]
    async fn hung_slow_http_is_deadlined_and_does_not_turn_into_success() {
        let app = Router::new().fallback(get(|| async {
            std::future::pending::<Json<Value>>().await
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            target.get_with_timeout(
                "/redfish/v1/Systems/System_0/Storage",
                &Semaphore::new(1),
                Duration::from_millis(50),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Err(FetchError::Timeout)));
        let text = metrics::render_slow("fixture", Collection::failed());
        assert!(text.contains("redfish_group_success{target=\"fixture\",group=\"drive_wear\"} 0"));
        assert!(!text.contains("redfish_group_last_success_timestamp_seconds"));
        task.abort();
    }

    #[tokio::test]
    async fn optional_wear_reads_only_advertised_details_and_emits_no_inventory() {
        let app = Router::new().fallback(get(|uri:Uri|async move {Json(match uri.path() {
            "/redfish/v1/Systems/System_0/Storage"=>json!({"Members":[{"Drives":[{"@odata.id":"/redfish/v1/Systems/System_0/Storage/Unit/Drives/NVMe1"}]}]}),
            "/redfish/v1/Systems/System_0/Storage/Unit/Drives/NVMe1"=>json!({"Name":"NVMe1","SerialNumber":"fixture","PredictedMediaLifeLeftPercent":90}),
            _=>json!({}),
        })}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut target = Target::mock(&format!("http://{addr}/"));
        assert!(!collect_drive_wear("fixture", &target).await.up);
        target.slow_drive_wear = true;
        let result = collect_drive_wear("fixture", &target).await;
        assert!(result.up);
        assert_eq!(result.errors, 0);
        let text = metrics::render_slow("fixture", result);
        assert!(text.contains("redfish_drive_life_left_percent"));
        assert!(!text.contains("redfish_nvme_drive_count"));
        task.abort();
    }
    #[tokio::test]
    async fn queued_baseline_get_precedes_next_slow_get() {
        let lock = Arc::new(Mutex::new(()));
        let guard = lock.lock().await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let (queued, ready) = tokio::sync::oneshot::channel();
        let fast_lock = lock.clone();
        let fast_order = order.clone();
        let fast = tokio::spawn(async move {
            queued.send(()).unwrap();
            let _guard = fast_lock.lock().await;
            fast_order.lock().await.push("fast");
        });
        ready.await.unwrap();
        let (queued, ready) = tokio::sync::oneshot::channel();
        let slow_lock = lock.clone();
        let slow_order = order.clone();
        let slow = tokio::spawn(async move {
            queued.send(()).unwrap();
            let _guard = slow_lock.lock().await;
            slow_order.lock().await.push("slow");
        });
        ready.await.unwrap();
        drop(guard);
        fast.await.unwrap();
        slow.await.unwrap();
        assert_eq!(*order.lock().await, vec!["fast", "slow"]);
    }
    #[test]
    fn rejects_ssrf_and_unsafe_references() {
        for address in [
            "127.0.0.1",
            "169.254.169.254",
            "192.0.2.1",
            "example.com",
            "10.0.0.1:443",
        ] {
            assert!(Target::new(TargetConfig {
                address: address.into(),
                credential_ref: None,
                username: "a".into(),
                password: "b".into(),
                insecure_tls: true,
                profile: Profile::AsrockrackB3008u16x,
                slow_drive_wear: false,
                gpu_memory_state: false,
            })
            .is_err());
        }
        for path in [
            "https://example.com/redfish/v1/X",
            "/redfish/v1/../admin",
            "//evil/redfish/v1/X",
            "/redfish/v1/X%2fY",
        ] {
            assert!(!safe_path(path));
        }
    }

    #[test]
    fn profiles_are_explicit_and_unknown_models_are_rejected() {
        for (id, expected) in [
            ("asrockrack_b300_8u16x", Profile::AsrockrackB3008u16x),
            ("tyan_b8037", Profile::TyanB8037),
            ("asrockrack_1u10e", Profile::Asrockrack1u10e),
            ("asrockrack_1u12e", Profile::Asrockrack1u12e),
        ] {
            let config: TargetConfig = serde_json::from_value(json!({
                "address":"10.0.0.1", "username":"test", "password":"secret", "profile":id
            }))
            .unwrap();
            assert_eq!(config.profile, expected);
        }
        assert!(serde_json::from_value::<TargetConfig>(json!({
            "address":"10.0.0.1", "username":"test", "password":"secret", "profile":"unknown"
        }))
        .is_err());
    }

    #[test]
    fn unsafe_advertised_link_marks_scrape_incomplete() {
        let mut result = Collection::failed();
        assert!(result
            .advertised_link(
                &json!({"Memory":{"@odata.id":"//evil.example/Memory"}}),
                "Memory"
            )
            .is_none());
        assert_eq!(result.errors, 2);
    }

    #[tokio::test]
    async fn wrong_profile_does_not_claim_redfish_up() {
        let app = Router::new().fallback(get(|| async { StatusCode::NOT_FOUND }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock_profile(&format!("http://{addr}/"), Profile::TyanB8037);
        let result = collect("CPU-01", &target, &Semaphore::new(4)).await;
        assert!(!result.up);
        assert_eq!(result.errors, 1);
    }

    #[tokio::test]
    async fn paginated_cpu_memory_is_incomplete_not_zero_dimms() {
        let app = Router::new().fallback(get(|uri: Uri| async move {
            Json(match uri.path() {
                "/redfish/v1/Systems/Self" => json!({"PowerState":"On","Memory":{"@odata.id":"/redfish/v1/Systems/Self/Memory"}}),
                "/redfish/v1/Systems/Self/Memory" => json!({"Members":[{"@odata.id":"/redfish/v1/Systems/Self/Memory/DIMM0"}],"Members@odata.nextLink":"/redfish/v1/Systems/Self/Memory?page=2"}),
                _ => json!({}),
            })
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock_profile(&format!("http://{addr}/"), Profile::TyanB8037);
        let output = metrics::render(
            "TYAN-01",
            collect("TYAN-01", &target, &Semaphore::new(4)).await,
            0.1,
        );
        assert!(output.contains("redfish_scrape_complete{target=\"TYAN-01\"} 0"));
        assert!(!output.contains("redfish_dimm_count"));
    }

    #[tokio::test]
    async fn b300_uses_simple_storage_without_slow_drive_detail_gets() {
        let drive_calls = Arc::new(AtomicUsize::new(0));
        let observed = drive_calls.clone();
        let app = Router::new().fallback(get(move |uri: Uri| {
            let observed = observed.clone();
            async move {
                let value = match uri.path() {
                    "/redfish/v1/Systems/System_0" => json!({"PowerState":"On","Status":{"Health":"OK"}}),
                    "/redfish/v1/Systems/System_0/Storage" => json!({
                        "Members@odata.count":1,
                        "Members":[{"@odata.id":"/redfish/v1/Systems/System_0/Storage/StorageUnit_A",
                            "StorageControllers":[{"SerialNumber":"NVME-A","SupportedDeviceProtocols":["NVMe"]}],
                            "Drives":[{"@odata.id":"/redfish/v1/Systems/System_0/Storage/StorageUnit_A/Drives/NVMe_Device7_NSID1"}]}]
                    }),
                    "/redfish/v1/Systems/System_0/SimpleStorage" => json!({
                        "Members@odata.count":1,
                        "Members":[{"Links":{"Storage":{"@odata.id":"/redfish/v1/Systems/System_0/Storage/StorageUnit_A"}},
                            "Devices":[{"Name":"PCIeDevice_01_8F_00","CapacityBytes":3840755982336_u64,
                                        "Status":{"Health":"OK","State":"Enabled"}}]}]
                    }),
                    path if path.contains("/Drives/") => {
                        observed.fetch_add(1, Ordering::SeqCst);
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    _ => json!({"Members":[]}),
                };
                Json(value).into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        let result = collect("B300-10", &target, &Semaphore::new(4)).await;
        assert_eq!(result.errors, 0);
        assert_eq!(drive_calls.load(Ordering::SeqCst), 0);
        let output = metrics::render("B300-10", result, 0.1);
        assert!(output.contains("redfish_nvme_drive_count{target=\"B300-10\"} 1"));
        assert!(output.contains("redfish_scrape_complete{target=\"B300-10\"} 1"));
        assert!(!output.contains("redfish_drive_life_left_percent"));
    }

    #[tokio::test]
    async fn missing_b300_simple_storage_does_not_claim_a_drive_count() {
        let app = Router::new().fallback(get(|uri: Uri| async move {
            let value = match uri.path() {
                "/redfish/v1/Systems/System_0" => json!({"PowerState":"On","Status":{"Health":"OK"}}),
                "/redfish/v1/Systems/System_0/Storage" => json!({"Members@odata.count":1,"Members":[{"@odata.id":"/redfish/v1/Systems/System_0/Storage/StorageUnit_A","StorageControllers":[{"SerialNumber":"NVME-A","SupportedDeviceProtocols":["NVMe"]}]}]}),
                "/redfish/v1/Systems/System_0/SimpleStorage" => return StatusCode::NOT_FOUND.into_response(),
                _ => json!({"Members":[]}),
            };
            Json(value).into_response()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        let output = metrics::render(
            "B300-10",
            collect("B300-10", &target, &Semaphore::new(4)).await,
            0.1,
        );
        assert!(output.contains("redfish_scrape_complete{target=\"B300-10\"} 0"));
        assert!(!output.contains("redfish_nvme_drive_count"));
    }

    #[tokio::test]
    async fn a_403_stops_requests_and_enters_quiet_backoff() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().fallback(get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                StatusCode::FORBIDDEN
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listen");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock server");
        });
        let target = Target::mock(&format!("http://{addr}/"));
        let inflight = Semaphore::new(4);
        let first = collect("B300-01", &target, &inflight).await;
        let second = collect("B300-01", &target, &inflight).await;
        assert!(first.blocked && second.blocked);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(first.samples.is_empty() && second.samples.is_empty());
    }

    #[tokio::test]
    async fn b300_fan_pages_and_board_power_are_independent() {
        for complete in [true, false] {
            let app = Router::new().fallback(get(move |uri: Uri| async move {
                use axum::response::IntoResponse;
                let value = match uri.path() {
                    B300_THERMAL => return StatusCode::NOT_FOUND.into_response(),
                    B300_FANS => {
                        let start = if uri.query().is_none() { 0 } else { 50 };
                        let end = if start == 0 {
                            50
                        } else if complete {
                            76
                        } else {
                            75
                        };
                        let mut page = json!({
                            "Members@odata.count": 76,
                            "Members": (start..end).map(|id| json!({
                                "@odata.id": format!("{B300_FANS}/{id}")
                            })).collect::<Vec<_>>(),
                        });
                        if start == 0 {
                            page["Members@odata.nextLink"] = json!(format!("{B300_FANS}?$skip=50"));
                        }
                        page
                    }
                    "/redfish/v1/Chassis/HGX_Chassis_0/EnvironmentMetrics" => {
                        json!({"PowerWatts": {"Reading": 2337}})
                    }
                    path if path.starts_with(B300_FANS) => {
                        panic!("inventory fallback must not request fan details");
                    }
                    _ => json!({"Members": []}),
                };
                Json(value).into_response()
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let target = Target::mock(&format!("http://{addr}/"));
            let result = collect("B300-38", &target, &Semaphore::new(1)).await;
            assert_eq!(result.failed_groups.contains("thermal"), !complete);
            let rendered = metrics::render("B300-38", result, 1.0);
            assert!(rendered.contains("redfish_board_power_watts{target=\"B300-38\"} 2337"));
            for (group, success) in [
                ("power", true),
                ("thermal", complete),
                ("fan_details", false),
            ] {
                let value = u8::from(success);
                assert!(
                    rendered.contains(&format!(
                        "redfish_group_success{{target=\"B300-38\",group=\"{group}\"}} {value}"
                    )),
                    "{rendered}"
                );
            }
            assert_eq!(
                rendered.contains("redfish_fan_count{target=\"B300-38\"} 76"),
                complete
            );
            assert!(!rendered.contains("redfish_fan_rpm{"));
            assert!(!rendered.contains("redfish_fan_health{"));
            server.abort();
        }
    }

    #[tokio::test]
    async fn representative_b300_is_scraped_sequentially_and_only_with_get() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let a = active.clone();
        let m = maximum.clone();
        let app = Router::new().fallback(get(move |uri: Uri| {
            let a = a.clone();
            let m = m.clone();
            async move {
                let n = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
                a.fetch_sub(1, Ordering::SeqCst);
                let v = match uri.path() {
                    "/redfish/v1/Systems/System_0" => json!({"PowerState":"On","Status":{"HealthRollup":"OK"}}),
                    "/redfish/v1/Systems/System_0/Storage" => json!({"Members@odata.count":1,"Members":[{"@odata.id":"/redfish/v1/Systems/System_0/Storage/StorageUnit_A","StorageControllers":[{"SerialNumber":"NVME-A","SupportedDeviceProtocols":["NVMe"]}]}]}),
                    "/redfish/v1/Systems/System_0/SimpleStorage" => json!({"Members@odata.count":1,"Members":[{"Links":{"Storage":{"@odata.id":"/redfish/v1/Systems/System_0/Storage/StorageUnit_A"}},"Devices":[{"Name":"NVMe","CapacityBytes":100,"Status":{"Health":"OK","State":"Enabled"}}]}]}),
                    "/redfish/v1/Systems/HGX_Baseboard_0/Processors" => json!({"Members":[{"@odata.id":"/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_0"}]}),
                    "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_0" => json!({"Status":{"State":"Enabled"},"MemorySummary":{"TotalMemorySizeMiB":288000}}),
                    "/redfish/v1/TelemetryService/MetricReports/HGX_PlatformEnvironmentMetrics_0" => json!({"MetricValues":[{"MetricProperty":"/HGX_GPU_0_TEMP_0","MetricValue":"51"},{"MetricProperty":"/HGX_GPU_0_DRAM_0_TEMP_0","MetricValue":"75"}]}),
                    _ => json!({"Members":[]}),
                };
                Json(v)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        let result = collect("B300-01", &target, &Semaphore::new(4)).await;
        assert!(result.up && !result.blocked && result.errors == 0);
        assert_eq!(maximum.load(Ordering::SeqCst), 1);
        let output = metrics::render("B300-01", result, 0.1);
        assert!(output.contains("redfish_gpu_count{target=\"B300-01\"} 1"));
        assert!(output.contains("redfish_gpu_online_count{target=\"B300-01\"} 1"));
        assert!(
            output.contains("redfish_gpu_temperature_celsius{target=\"B300-01\",gpu=\"GPU_0\"} 51")
        );
        // Freshness timestamps may contain "75"; inspect the temperature series,
        // not unrelated numbers elsewhere in the exposition.
        let gpu_temperatures: Vec<_> = output
            .lines()
            .filter(|line| line.starts_with("redfish_gpu_temperature_celsius{"))
            .collect();
        assert_eq!(
            gpu_temperatures,
            ["redfish_gpu_temperature_celsius{target=\"B300-01\",gpu=\"GPU_0\"} 51"]
        );
    }

    #[tokio::test]
    async fn full_cpu_inventory_and_136_sensors_converge_in_three_bounded_rounds() {
        let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = paths.clone();
        let app = Router::new().fallback(get(move |uri: Uri| {
            seen.lock().unwrap().push(uri.to_string());
            async move {
                let root = "/redfish/v1/Chassis/Self/Sensors";
                let collection = |path: &str, count: usize| json!({"Members@odata.count":count,"Members":(0..count).map(|i| json!({"@odata.id":format!("{path}/{i}")})).collect::<Vec<_>>()});
                let value = match uri.path() {
                    "/redfish/v1/Systems/Self" => json!({"Status":{"Health":"OK"},"Processors":{"@odata.id":"/redfish/v1/Systems/Self/Processors"},"Memory":{"@odata.id":"/redfish/v1/Systems/Self/Memory"},"EthernetInterfaces":{"@odata.id":"/redfish/v1/Systems/Self/EthernetInterfaces"}}),
                    "/redfish/v1/Systems/Self/Processors" => collection(uri.path(),8),
                    "/redfish/v1/Systems/Self/Memory" => collection(uri.path(),64),
                    "/redfish/v1/Systems/Self/EthernetInterfaces" => collection(uri.path(),16),
                    "/redfish/v1/Managers/Self" => json!({"EthernetInterfaces":{"@odata.id":"/redfish/v1/Managers/Self/EthernetInterfaces"}}),
                    "/redfish/v1/Managers/Self/EthernetInterfaces" => collection(uri.path(),8),
                    "/redfish/v1/Chassis/Self" => json!({"Sensors":{"@odata.id":root}}),
                    path if path==root => {
                        let skip=uri.query().and_then(|q| q.strip_prefix("$skip=")).and_then(|q| q.parse::<usize>().ok()).unwrap_or(0);
                        let end=(skip+50).min(136);
                        let mut page=json!({"Members@odata.count":136,"Members":(skip..end).map(|i| json!({"@odata.id":format!("{root}/{i}")})).collect::<Vec<_>>()});
                        if end<136 { page["Members@odata.nextLink"]=json!(format!("{root}?$skip={end}")); }
                        page
                    },
                    path if path.starts_with(&format!("{root}/")) => json!({"Name":path,"ReadingType":"Temperature","ReadingUnits":"Cel","Reading":42,"Status":{"Health":"OK"}}),
                    path if path.contains("/Processors/") => json!({"ProcessorType":"CPU","Socket":path,"Status":{"Health":"OK"}}),
                    path if path.contains("/Memory/") => json!({"Name":path,"CapacityMiB":32768,"Status":{"Health":"OK"}}),
                    path if path.contains("/EthernetInterfaces/") => json!({"Id":path,"MACAddress":path,"LinkStatus":"LinkUp","SpeedMbps":1000}),
                    _ => json!({"Members":[]}),
                };
                Json(value)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock_profile(&format!("http://{addr}/"), Profile::Asrockrack1u12e);
        let mut first_dimm_observation = None;
        for round in 0..18 {
            if round > 0 {
                target
                    .cpu_members
                    .lock()
                    .await
                    .age_by(Duration::from_secs(600));
                target.sensors.lock().await.age_by(Duration::from_secs(600));
            }
            let cached = [48, 96, 136][round.min(2)];
            paths.lock().unwrap().clear();
            let result = collect("CPU", &target, &Semaphore::new(1)).await;
            assert!(result.requests <= MAX_REQUESTS_PER_SCRAPE);
            let output = metrics::render("CPU", result, 0.1);
            assert!(
                output.contains(&format!(
                    "redfish_sensor_cached_count{{target=\"CPU\"}} {cached}"
                )),
                "round {round}: sensors must not be starved"
            );
            let dimm = output.lines().find(|line| {
                line.starts_with("redfish_dimm_health{")
                    && line.contains("slot=\"/redfish/v1/Systems/Self/Memory/0\"")
            });
            if round == 0 {
                first_dimm_observation =
                    Some(dimm.expect("first round has a DIMM observation").to_owned());
            }
            if round == 1 {
                // The missing-first global queue keeps this old sample intact.
                assert_eq!(dimm, first_dimm_observation.as_deref());
            }
            if round >= 2 {
                assert!(output.contains("redfish_cpu_count{target=\"CPU\"} 8"));
                assert!(output.contains("redfish_dimm_count{target=\"CPU\"} 64"));
                assert!(output.contains("redfish_onboard_nic_count{target=\"CPU\"} 16"));
                assert!(output.contains("redfish_scrape_complete{target=\"CPU\"} 1"));
            }
            assert!(paths.lock().unwrap().len() <= MAX_REQUESTS_PER_SCRAPE);
        }
        task.abort();
    }

    #[tokio::test]
    async fn paginated_136_sensors_converge_without_exceeding_request_budget() {
        let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = paths.clone();
        let app = Router::new().fallback(get(move |uri: Uri| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(uri.to_string());
                let root = "/redfish/v1/Chassis/Self/Sensors";
                let value = if uri.path() == "/redfish/v1/Systems/Self" {
                    json!({"Status":{"Health":"OK"}})
                } else if uri.path() == "/redfish/v1/Chassis/Self" {
                    json!({"Sensors":{"@odata.id":root}})
                } else if uri.path() == root {
                    let skip = uri.query().and_then(|q| q.strip_prefix("$skip="))
                        .and_then(|q| q.parse::<usize>().ok()).unwrap_or(0);
                    let end = (skip + 50).min(136);
                    let mut value = json!({"Members@odata.count":136,"Members":
                        (skip..end).map(|i| json!({"@odata.id":format!("{root}/{i}")})).collect::<Vec<_>>()});
                    if end < 136 { value["Members@odata.nextLink"] = json!(format!("{root}?$skip={end}")); }
                    value
                } else if let Some(id) = uri.path().strip_prefix(&format!("{root}/")) {
                    json!({"Name":format!("Sensor-{id}"),"ReadingType":"Temperature","ReadingUnits":"Cel","Reading":42,"Status":{"Health":"OK"}})
                } else {
                    json!({"Members":[]})
                };
                Json(value)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock_profile(&format!("http://{addr}/"), Profile::Asrockrack1u12e);
        let mut original_sample = None;
        for (round, cached) in [48, 96, 136].into_iter().enumerate() {
            paths.lock().unwrap().clear();
            let result = collect("CPU-02", &target, &Semaphore::new(4)).await;
            assert!(result.requests <= MAX_REQUESTS_PER_SCRAPE);
            assert_eq!(result.errors, u32::from(round < 2));
            let output = metrics::render("CPU-02", result, 0.1);
            assert!(output.contains("redfish_sensor_inventory_count{target=\"CPU-02\"} 136"));
            assert!(output.contains(&format!(
                "redfish_sensor_cached_count{{target=\"CPU-02\"}} {cached}"
            )));
            assert_eq!(
                output
                    .lines()
                    .filter(|l| l.starts_with("redfish_sensor_temperature_celsius{"))
                    .count(),
                cached
            );
            let zero = output
                .lines()
                .find(|l| {
                    l.starts_with("redfish_sensor_temperature_celsius{")
                        && l.contains("name=\"Sensor-0\"")
                })
                .unwrap();
            assert_eq!(
                zero.split_whitespace().count(),
                3,
                "source timestamps must survive cached replay"
            );
            if let Some(original) = &original_sample {
                assert_eq!(zero, original);
            } else {
                original_sample = Some(zero.to_owned());
            }
            let requested = paths.lock().unwrap();
            assert_eq!(
                requested
                    .iter()
                    .filter(|p| p.starts_with("/redfish/v1/Chassis/Self/Sensors/"))
                    .count(),
                48.min(136 - round * 48)
            );
            assert!(requested
                .iter()
                .all(|p| !p.contains("$expand") && !p.contains("HGX")));
        }
        task.abort();
    }

    #[tokio::test]
    async fn invalid_power_entries_fail_the_power_group_without_inventing_psus() {
        let app = Router::new().fallback(get(|uri: Uri| async move {
            Json(match uri.path() {
                "/redfish/v1/Systems/Self" => json!({"Status":{"Health":"OK"},"PowerState":"On"}),
                "/redfish/v1/Chassis/Self" => {
                    json!({"Power":{"@odata.id":"/redfish/v1/Chassis/Self/Power"}})
                }
                "/redfish/v1/Chassis/Self/Power" => {
                    json!({"PowerControl":[{"PowerConsumedWatts":420}],"PowerSupplies":[{},null]})
                }
                _ => json!({}),
            })
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let target = Target::mock_profile(&format!("http://{addr}/"), Profile::Asrockrack1u12e);
        let result = collect("fixture", &target, &Semaphore::new(1)).await;
        assert!(result.up);
        assert!(result.failed_groups.contains("power"));
        assert!(result.requests <= MAX_REQUESTS_PER_SCRAPE);
        let output = metrics::render("fixture", result, 0.1);
        assert!(output.contains("redfish_scrape_complete{target=\"fixture\"} 0"));
        assert!(output.contains("redfish_group_success{target=\"fixture\",group=\"power\"} 0"));
        assert!(!output.contains("redfish_psu_"));
        assert!(!output.contains("redfish_sensor_power_supply_entry_count"));
        task.abort();
    }

    #[tokio::test]
    async fn cpu_drive_protocol_gaps_and_duplicate_links_never_claim_complete_inventory() {
        for (profile, duplicate) in [
            (Profile::TyanB8037, false),
            (Profile::Asrockrack1u10e, false),
            (Profile::Asrockrack1u12e, false),
            (Profile::Asrockrack1u12e, true),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = Router::new().fallback(get(move |uri: Uri| {
                let seen = seen.clone();
                async move {
                    let root = "/redfish/v1/Systems/Self/Storage";
                    let value = match uri.path() {
                        "/redfish/v1/Systems/Self" => json!({"Status":{"Health":"OK"},"Storage":{"@odata.id":root}}),
                        path if path == root => json!({"Members":[{"@odata.id":format!("{root}/0")}]}),
                        "/redfish/v1/Systems/Self/Storage/0" => json!({"Drives":[{"@odata.id":format!("{root}/0/Drives/0")},{"@odata.id":format!("{root}/0/Drives/{}", if duplicate {0} else {1})}]}),
                        path if path.contains("/Drives/") => {
                            seen.fetch_add(1, Ordering::SeqCst);
                            let mut drive = json!({"Id":path.rsplit('/').next().unwrap(),"Name":"NVMe-by-name","Status":{"Health":"OK"},"CapacityBytes":100});
                            if path.ends_with("/0") {drive["Protocol"] = json!("NVMe");}
                            drive
                        }
                        _ => json!({}),
                    };
                    Json(value)
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let target = Target::mock_profile(&format!("http://{addr}/"), profile);
            let result = collect("fixture", &target, &Semaphore::new(1)).await;
            assert!(result.up);
            assert!(result.failed_groups.contains("drives"));
            assert!(result.requests <= MAX_REQUESTS_PER_SCRAPE);
            let output = metrics::render("fixture", result, 0.1);
            assert!(!output.contains("redfish_nvme_drive_count{"));
            assert!(output.contains("redfish_group_success{target=\"fixture\",group=\"drives\"} 0"));
            if duplicate {
                assert_eq!(calls.load(Ordering::SeqCst), 0);
                assert!(!output.contains("redfish_drive_inventory_observed_count"));
            } else {
                assert_eq!(calls.load(Ordering::SeqCst), 2);
                assert!(
                    output.contains("redfish_drive_inventory_observed_count{target=\"fixture\"} 2")
                );
                assert!(output.contains("redfish_drive_nvme_observed_count{target=\"fixture\"} 1"));
                assert!(output.contains("protocol_state=\"missing\""));
                assert!(output.contains("redfish_drive_capacity_bytes"));
            }
            task.abort();
        }
    }

    #[tokio::test]
    async fn cpu_profiles_follow_self_links_without_expand_or_hgx_requests() {
        for (profile, expected_model, has_sensors) in [
            (Profile::TyanB8037, "B8037T73X4-200PE4HR-L", false),
            (Profile::Asrockrack1u10e, "1U10E-ICX2", true),
            (Profile::Asrockrack1u12e, "SP2C741D32TM3", true),
        ] {
            let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen = paths.clone();
            let app = Router::new().fallback(get(move |uri: Uri| {
                let seen = seen.clone();
                async move {
                    seen.lock().expect("paths").push(uri.to_string());
                    let value = match uri.path() {
                        "/redfish/v1/Systems/Self" => json!({"Model":expected_model,"PowerState":"On","Status":{"Health":"OK"},"Processors":{"@odata.id":"/redfish/v1/Systems/Self/Processors"},"Memory":{"@odata.id":"/redfish/v1/Systems/Self/Memory"},"Storage":{"@odata.id":"/redfish/v1/Systems/Self/Storage"}}),
                        "/redfish/v1/Systems/Self/Processors" => json!({"Members":[{"@odata.id":"/redfish/v1/Systems/Self/Processors/CPU0"}]}),
                        "/redfish/v1/Systems/Self/Processors/CPU0" => json!({"ProcessorType":"CPU","Socket":"CPU0","Status":{"Health":"OK"}}),
                        "/redfish/v1/Systems/Self/Memory" => json!({"Members":[{"@odata.id":"/redfish/v1/Systems/Self/Memory/DIMM0"}]}),
                        "/redfish/v1/Systems/Self/Memory/DIMM0" => json!({"Name":"DIMM0","CapacityMiB":32768,"Status":{"Health":"OK"}}),
                        "/redfish/v1/Systems/Self/Storage" => json!({"Members":[]}),
                        "/redfish/v1/Managers/Self" => json!({"FirmwareVersion":"2.05.0","Model":"AMI"}),
                        "/redfish/v1/Chassis/Self" => if has_sensors {json!({"Status":{"Health":"OK"},"Sensors":{"@odata.id":"/redfish/v1/Chassis/Self/Sensors"},"Power":{"@odata.id":"/redfish/v1/Chassis/Self/Power"},"Thermal":{"@odata.id":"/redfish/v1/Chassis/Self/Thermal"}})} else {json!({"Status":{"Health":"OK"},"Power":{"@odata.id":"/redfish/v1/Chassis/Self/Power"}})},
                        "/redfish/v1/Chassis/Self/Power" if profile == Profile::Asrockrack1u12e => json!({
                            "PowerControl":[{"PowerConsumedWatts":null}],
                            "PowerSupplies":[
                                {"Name":"PWR_PSU2_PIN","PowerInputWatts":224},
                                {"Name":"PWR_PSU1_PIN","PowerInputWatts":216},
                                {"Name":"PWR_PSU1_POUT","PowerInputWatts":185}
                            ]
                        }),
                        "/redfish/v1/Chassis/Self/Power" => json!({"PowerControl":[{"PowerConsumedWatts":0}],"PowerSupplies":[{"Name":"PSU0_PIN","PowerInputWatts":360},{"Name":"PSU1_PIN","PowerInputWatts":370},{"Name":"PSU0_POUT","PowerInputWatts":330}]}),
                        "/redfish/v1/Chassis/Self/Thermal" => json!({"Fans":[{"Name":"FAN1","Reading":4400,"ReadingUnits":"RPM","Status":{"Health":"OK"}}],"Temperatures":[{"Name":"Inlet","ReadingCelsius":28,"PhysicalContext":"Intake"}]}),
                        "/redfish/v1/Chassis/Self/Sensors" => json!({"Members":[{"@odata.id":"/redfish/v1/Chassis/Self/Sensors/1"}]}),
                        "/redfish/v1/Chassis/Self/Sensors/1" => json!({"Name":"CPU Temp","ReadingType":"Temperature","ReadingUnits":"Cel","Reading":46,"Status":{"Health":"OK"}}),
                        _ => json!({"Members":[]}),
                    };
                    Json(value)
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let target = Target::mock_profile(&format!("http://{addr}/"), profile);
            assert_eq!(target.capabilities()["model"], profile.model());
            if profile == Profile::Asrockrack1u12e {
                assert_eq!(target.capabilities()["model"], "1U12E-EGS2-EVAC");
                assert_ne!(profile.model(), expected_model);
            }
            let result = collect("CPU-01", &target, &Semaphore::new(4)).await;
            assert!(result.up);
            let output = metrics::render("CPU-01", result, 0.1);
            assert!(output.contains("redfish_cpu_count{target=\"CPU-01\"} 1"));
            assert!(output.contains("redfish_memory_total_bytes{target=\"CPU-01\"} 34359738368"));
            assert!(output.contains(&format!("model=\"{}\"", profile.model())));
            if profile == Profile::Asrockrack1u12e {
                assert!(!output.contains("model=\"SP2C741D32TM3\""));
            }
            assert_eq!(
                output.contains("redfish_sensor_temperature_celsius"),
                has_sensors
            );
            assert_eq!(
                output.contains("redfish_chassis_power_watts"),
                profile != Profile::Asrockrack1u12e
            );
            assert!(output.contains("redfish_sensor_power_supply_entry_count"));
            if let Some(watts) = match profile {
                Profile::TyanB8037 => Some(730),
                Profile::Asrockrack1u12e => Some(440),
                _ => None,
            } {
                assert!(output.contains(&format!(
                    "redfish_chassis_input_power_watts{{target=\"CPU-01\"}} {watts}"
                )));
                assert!(output.contains(
                    "redfish_group_success{target=\"CPU-01\",group=\"chassis_input\"} 1"
                ));
            } else {
                assert!(!output.contains("redfish_chassis_input_power_watts"));
                assert!(!output.contains("group=\"chassis_input\""));
            }
            assert!(!output.contains("redfish_psu_"));
            assert!(!output.contains("group=\"gpu\""));
            assert_eq!(output.contains("redfish_fan_rpm"), has_sensors);
            let paths = paths.lock().expect("paths");
            assert!(paths
                .iter()
                .all(|p| !p.contains("$expand") && !p.contains("HGX")));
        }
    }

    #[tokio::test]
    async fn b300_powered_off_skips_hgx_fetches_without_errors() {
        let paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = paths.clone();
        let app = Router::new().fallback(move |req: axum::extract::Request| {
            let seen = seen.clone();
            async move {
                let path = req.uri().path().to_owned();
                seen.lock().expect("paths").push(path.clone());
                let body = match path.as_str() {
                    "/redfish/v1/Systems/System_0" => {
                        json!({"PowerState": "Off", "Status": {"Health": "OK"}})
                    }
                    "/redfish/v1/Systems/System_0/Storage" => {
                        json!({"Members": [], "Members@odata.count": 0})
                    }
                    "/redfish/v1/Systems/System_0/SimpleStorage" => {
                        json!({"Members": [], "Members@odata.count": 0})
                    }
                    "/redfish/v1/Chassis/BMC_0/Thermal" => {
                        json!({"Temperatures": [], "Fans": []})
                    }
                    "/redfish/v1/Chassis/BMC_0/Power" => json!({"PowerSupplies": []}),
                    _ => json!({"Members": [], "Members@odata.count": 0}),
                };
                Json(body).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut target = Target::mock(&format!("http://{addr}/"));
        target.gpu_memory_state = true;
        let result = collect("B200-01", &target, &Semaphore::new(4)).await;
        assert!(result.up);
        assert!(result.powered_off);
        assert_eq!(result.errors, 0);
        assert!(target.is_powered_off());
        assert!(!result.failed_groups.contains("gpu"));
        assert!(!result.failed_groups.contains("drives"));
        let rendered = metrics::render("B200-01", result, 0.1);
        assert!(rendered.contains("redfish_power_on{target=\"B200-01\"} 0\n"));
        assert!(rendered.contains("redfish_scrape_complete{target=\"B200-01\"} 1\n"));
        assert!(!rendered.contains("group=\"gpu\""));
        assert!(!rendered.contains("group=\"drives\""));
        assert!(!rendered.contains("group=\"chassis_input\""));
        assert!(paths
            .lock()
            .expect("paths")
            .iter()
            .all(|p| !p.contains("HGX")
                && !p.contains("Storage")
                && !p.contains("PCIeDevices")
                && !p.ends_with("/Power")));
        task.abort();
    }

    #[tokio::test]
    async fn b200_missing_telemetry_report_404_keeps_gpu_group_healthy() {
        let app = Router::new().fallback(move |req: axum::extract::Request| async move {
            let path = req.uri().path().to_owned();
            if path.contains("MetricReports/") {
                return StatusCode::NOT_FOUND.into_response();
            }
            let body = match path.as_str() {
                "/redfish/v1/Systems/System_0" => {
                    json!({"PowerState": "On", "Status": {"Health": "OK"}})
                }
                "/redfish/v1/Systems/System_0/Storage" => json!({
                    "Members@odata.count": 1,
                    "Members": [{"@odata.id": "/redfish/v1/Systems/System_0/Storage/StorageUnit_A", "StorageControllers": [{"SerialNumber": "NVME-A", "SupportedDeviceProtocols": ["NVMe"]}]}]
                }),
                "/redfish/v1/Systems/System_0/SimpleStorage" => json!({
                    "Members@odata.count": 1,
                    "Members": [{"Links": {"Storage": {"@odata.id": "/redfish/v1/Systems/System_0/Storage/StorageUnit_A"}}, "Devices": [{"Name": "NVMe", "CapacityBytes": 100, "Status": {"Health": "OK", "State": "Enabled"}}]}]
                }),
                "/redfish/v1/Chassis/BMC_0/Thermal" => {
                    json!({"Temperatures": [], "Fans": []})
                }
                "/redfish/v1/Chassis/BMC_0/Power" => json!({"PowerSupplies": []}),
                "/redfish/v1/Chassis/HGX_Chassis_0/EnvironmentMetrics" => {
                    json!({"PowerWatts": {"Reading": 2200.0}})
                }
                _ => json!({"Members": [], "Members@odata.count": 0}),
            };
            Json(body).into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut target = Target::mock(&format!("http://{addr}/"));
        target.gpu_memory_state = true;
        let mut inv = Vec::new();
        metrics::gpu_slots(&mut inv, 8);
        *target.gpu_memory_snapshot.lock().await = Some(crate::gpu_memory::Snapshot {
            observed_at: metrics::epoch(),
            complete: true,
            inventory: inv,
            ..Default::default()
        });
        let result = collect("B200-24", &target, &Semaphore::new(4)).await;
        assert!(result.up);
        assert_eq!(result.errors, 0);
        assert!(!result.failed_groups.contains("gpu"));
        let rendered = metrics::render("B200-24", result, 0.1);
        assert!(rendered.contains("redfish_scrape_complete{target=\"B200-24\"} 1\n"));
        assert!(rendered.contains("redfish_group_success{target=\"B200-24\",group=\"gpu\"} 1\n"));
        task.abort();
    }

    fn configured(profile: Profile) -> Target {
        Target::new(TargetConfig {
            address: "10.0.0.1".into(),
            credential_ref: None,
            username: "test".into(),
            password: "secret".into(),
            insecure_tls: true,
            profile,
            slow_drive_wear: false,
            gpu_memory_state: false,
        })
        .unwrap()
    }

    #[test]
    fn only_the_1u10e_profile_uses_ipmi() {
        for (profile, expected) in [
            (Profile::AsrockrackB3008u16x, false),
            (Profile::TyanB8037, false),
            (Profile::Asrockrack1u12e, false),
            (Profile::Asrockrack1u10e, true),
        ] {
            assert_eq!(configured(profile).ipmi_address.is_some(), expected);
        }
    }

    #[test]
    fn ipmi_backoff_spares_one_failure_then_grows_to_its_cap() {
        let mut state = IpmiState::default();
        state.note_failure();
        assert!(state.until.is_none());
        for expected in [900, 1800, 3600, 7200, 14_400, 14_400, 14_400] {
            state.note_failure();
            let wait = state.until.unwrap() - Instant::now();
            assert!(wait <= Duration::from_secs(expected));
            assert!(wait > Duration::from_secs(expected - 5));
        }
    }

    #[tokio::test]
    async fn ipmi_backoff_fails_only_the_input_group_and_emits_no_value() {
        let target = configured(Profile::Asrockrack1u10e);
        target.ipmi.lock().await.until = Some(Instant::now() + Duration::from_secs(60));
        let mut out = Collection {
            up: true,
            errors: 0,
            cpu_chassis_input: true,
            ..Collection::failed()
        };
        collect_ipmi_input_power("CPU", &target, &Semaphore::new(1), &mut out).await;
        assert!(out.samples.is_empty());
        assert_eq!(out.errors, 0);
        assert_eq!(out.failed_groups, ["chassis_input"].into());
        let rendered = metrics::render("CPU", out, 0.1);
        assert!(
            rendered.contains("redfish_group_success{target=\"CPU\",group=\"chassis_input\"} 0\n")
        );
        assert!(!rendered.contains("redfish_chassis_input_power_watts{"));
    }

    #[test]
    fn ipmi_input_power_marks_the_input_group_successful() {
        let mut out = Collection {
            up: true,
            errors: 0,
            cpu_chassis_input: true,
            ..Collection::failed()
        };
        metrics::ipmi_chassis_input_power(&mut out.samples, 248.);
        let rendered = metrics::render("CPU", out, 0.1);
        assert!(rendered.contains("redfish_chassis_input_power_watts{target=\"CPU\"} 248\n"));
        assert!(
            rendered.contains("redfish_group_success{target=\"CPU\",group=\"chassis_input\"} 1\n")
        );
    }
}
