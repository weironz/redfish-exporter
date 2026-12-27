use super::{FetchError, Target};
use crate::{
    gpu_memory::{Floors, Gpu, Measurement, Round, COUNTERS},
    metrics,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use tokio::{
    sync::Semaphore,
    time::{self, Duration, Instant},
};

const PROCESSORS: &str = "/redfish/v1/Systems/HGX_Baseboard_0/Processors";
const MEMORY: &str = "/redfish/v1/Systems/HGX_Baseboard_0/Memory";
const REPORT: &str = "/redfish/v1/TelemetryService/MetricReports/HGX_MemoryMetrics_0";
const LIMIT: u8 = 43;
pub const DEFAULT_ROUND_DEADLINE_SECS: u64 = 180;
const ROUND_DEADLINE: Duration = Duration::from_secs(DEFAULT_ROUND_DEADLINE_SECS);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
struct Config {
    deadline: Duration,
    request_timeout: Duration,
    retry_delay: Duration,
    limit: u8,
}

const DEFAULT_CONFIG: Config = Config {
    deadline: ROUND_DEADLINE,
    request_timeout: REQUEST_TIMEOUT,
    retry_delay: RETRY_DELAY,
    limit: LIMIT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadError {
    Http(u16),
    Timeout,
    Transport,
    InvalidJson,
    TooLarge,
    Blocked,
    DeadlineExceeded,
    BudgetExhausted,
    Stopped,
}

impl ReadError {
    fn from_fetch(err: FetchError) -> Self {
        match err {
            FetchError::Http(code) => Self::Http(code),
            FetchError::Timeout => Self::Timeout,
            FetchError::Transport => Self::Transport,
            FetchError::InvalidJson => Self::InvalidJson,
            FetchError::TooLarge => Self::TooLarge,
        }
    }

    fn retryable(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Transport | Self::Http(500..=599)
        )
    }

    fn reason(self) -> String {
        match self {
            Self::Http(code) => format!("http_{code}"),
            Self::Timeout => "timeout".into(),
            Self::Transport => "transport".into(),
            Self::InvalidJson => "invalid_json".into(),
            Self::TooLarge => "body_too_large".into(),
            Self::Blocked => "blocked".into(),
            Self::DeadlineExceeded => "deadline_exceeded".into(),
            Self::BudgetExhausted => "budget_exhausted".into(),
            Self::Stopped => "stopped".into(),
        }
    }
}

struct Reader<'a> {
    target: &'a Target,
    inflight: &'a Semaphore,
    deadline: Instant,
    request_timeout: Duration,
    retry_delay: Duration,
    limit: u8,
    requests: u8,
    stopped: bool,
}

impl Reader<'_> {
    async fn read_once(&mut self, path: &str) -> Result<Value, ReadError> {
        if self.stopped {
            return Err(ReadError::Stopped);
        }
        if self.requests >= self.limit {
            return Err(ReadError::BudgetExhausted);
        }
        if self.deadline <= Instant::now() {
            self.stopped = true;
            return Err(ReadError::DeadlineExceeded);
        }
        self.requests += 1;
        // Queue behind a baseline scrape, but give it the fair mutex again
        // between reads. Time spent waiting counts against the total budget.
        let result = time::timeout_at(self.deadline, async {
            let _guard = self.target.scrape_lock.lock().await;
            if self.target.blocked().await.is_some() {
                return None;
            }
            let value = self
                .target
                .get_with_timeout(path, self.inflight, self.request_timeout)
                .await;
            if matches!(value, Err(FetchError::Http(403))) {
                self.target.note_forbidden().await;
            }
            Some(value)
        })
        .await;
        match result {
            Ok(Some(Ok(value))) => Ok(value),
            Ok(Some(Err(FetchError::Http(403)))) => {
                self.stopped = true;
                Err(ReadError::Http(403))
            }
            Ok(None) => {
                self.stopped = true;
                Err(ReadError::Blocked)
            }
            Err(_) => {
                self.stopped = true;
                Err(ReadError::DeadlineExceeded)
            }
            Ok(Some(Err(err))) => Err(ReadError::from_fetch(err)),
        }
    }

    async fn read(&mut self, path: &str) -> Result<Value, ReadError> {
        match self.read_once(path).await {
            Ok(value) => Ok(value),
            Err(err) if err.retryable() => {
                if self.stopped || self.requests >= self.limit {
                    return Err(err);
                }
                let now = Instant::now();
                if self.deadline <= now {
                    self.stopped = true;
                    return Err(err);
                }
                if !self.retry_delay.is_zero() {
                    let delay = self
                        .retry_delay
                        .min(self.deadline.saturating_duration_since(now));
                    if !delay.is_zero() {
                        time::sleep(delay).await;
                    }
                    if self.deadline <= Instant::now() {
                        self.stopped = true;
                        return Err(err);
                    }
                }
                match self.read_once(path).await {
                    Ok(value) => Ok(value),
                    Err(ReadError::BudgetExhausted | ReadError::Stopped) => Err(err),
                    Err(retry_err) => Err(retry_err),
                }
            }
            Err(err) => Err(err),
        }
    }
}

fn gpu_slot(id: &str) -> Option<&str> {
    if let Some(slot) = id.strip_prefix("GPU_") {
        if slot.len() == 1 && matches!(slot.as_bytes()[0], b'0'..=b'7') {
            return Some(id);
        }
    }
    if let Some(slot) = id.strip_prefix("GPU_SXM_") {
        if slot.len() == 1 && matches!(slot.as_bytes()[0], b'1'..=b'8') {
            return Some(id);
        }
    }
    None
}

fn single_slot_family<'a>(slots: impl Iterator<Item = &'a str>) -> bool {
    let mut sxm = None;
    for slot in slots {
        let is_sxm = slot.starts_with("GPU_SXM_");
        match sxm {
            None => sxm = Some(is_sxm),
            Some(prev) if prev != is_sxm => return false,
            _ => {}
        }
    }
    true
}

fn expected_slots(members: &BTreeMap<String, Gpu>, advertised: &BTreeSet<&str>) -> [String; 8] {
    let is_sxm = members.keys().any(|k| k.starts_with("GPU_SXM_"))
        || advertised.iter().any(|k| k.starts_with("GPU_SXM_"));
    if is_sxm {
        std::array::from_fn(|i| format!("GPU_SXM_{}", i + 1))
    } else {
        std::array::from_fn(|i| format!("GPU_{i}"))
    }
}

fn count(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn time_seconds(s: &str) -> Option<f64> {
    let time = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    Some(time.timestamp() as f64 + f64::from(time.timestamp_subsec_nanos()) / 1e9)
}

fn report_counters(doc: &Value, now: f64) -> BTreeMap<String, [Option<Measurement>; 4]> {
    let mut out = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for row in doc["MetricValues"].as_array().into_iter().flatten() {
        let Some((id, path)) = row["MetricProperty"].as_str().and_then(|s| {
            s.strip_prefix(MEMORY)?
                .strip_prefix('/')?
                .split_once("_DRAM_0/MemoryMetrics#")
        }) else {
            continue;
        };
        let Some(id) = gpu_slot(id) else { continue };
        let Some(idx) = COUNTERS.iter().position(|(_, p)| *p == path) else {
            continue;
        };
        let Some(value) = count(&row["MetricValue"]) else {
            continue;
        };
        let Some(source_at) = row["Timestamp"].as_str().and_then(time_seconds) else {
            continue;
        };
        if !(-60.0..900.0).contains(&(now - source_at)) {
            continue;
        }
        let counters = out.entry(id.to_owned()).or_insert([None; 4]);
        // Ambiguous duplicate rows fall back to the direct resource.
        counters[idx] = seen
            .insert((id, idx))
            .then_some(Measurement { value, source_at });
    }
    out
}

fn direct_counters(doc: &Value, now: f64) -> [Option<Measurement>; 4] {
    std::array::from_fn(|i| {
        let value = count(doc.pointer(COUNTERS[i].1)?)?;
        Some(Measurement {
            value,
            source_at: now,
        })
    })
}

fn complete_members(doc: &Value, n: usize) -> bool {
    doc["Members"]
        .as_array()
        .is_some_and(|items| items.len() == n)
        && doc["Members@odata.nextLink"].is_null()
        && doc["Members@odata.count"]
            .as_u64()
            .is_none_or(|v| v == n as u64)
}

// Some B300 firmware advertises a non-GPU processor alongside the eight GPUs.
// Pagination and the reported count apply to the whole collection, not the GPU subset.
fn complete_processor_collection(doc: &Value) -> bool {
    doc["Members"]
        .as_array()
        .is_some_and(|members| members.len() <= 16 && complete_members(doc, members.len()))
}

fn identity(processor: &Value, id: &str) -> Option<String> {
    let uuid = processor["UUID"].as_str()?;
    let serial = processor["SerialNumber"].as_str()?;
    (processor["Id"] == id
        && !uuid.is_empty()
        && uuid.len() <= 128
        && !serial.is_empty()
        && serial.len() <= 128)
        .then(|| format!("{uuid}|{serial}"))
}

fn reset_marker(doc: &Value) -> Option<String> {
    let values: BTreeMap<_, _> = doc
        .as_object()?
        .iter()
        .filter(|(k, v)| k.ends_with("Count") && (v.is_i64() || v.is_u64()))
        .collect();
    (!values.is_empty()).then(|| serde_json::to_string(&values).expect("JSON map"))
}

fn warn_incomplete(
    name: &str,
    observed_memory_gpus: usize,
    observed_processor_gpus: usize,
    reader: &Reader<'_>,
    out: &Round,
) {
    let missing_gpus = if out.missing_slots.is_empty() {
        "none".to_owned()
    } else {
        out.missing_slots
            .iter()
            .map(|(slot, reason)| format!("{slot}:{reason}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let reasons = if out.reasons.is_empty() {
        "partial_slots".to_owned()
    } else {
        out.reasons.join(",")
    };
    tracing::warn!(
        target = name,
        observed_memory_gpus,
        observed_processor_gpus,
        requests = reader.requests,
        stopped = reader.stopped,
        missing_gpus = %missing_gpus,
        reasons = %reasons,
        "incomplete GPU memory round"
    );
}

async fn probe_power_state(
    target: &Target,
    inflight: &Semaphore,
    deadline: Instant,
    request_timeout: Duration,
) -> Result<bool, ReadError> {
    let result = time::timeout_at(deadline, async {
        let _guard = target.scrape_lock.lock().await;
        if target.blocked().await.is_some() {
            return None;
        }
        let value = target
            .get_with_timeout(target.system_path(), inflight, request_timeout)
            .await;
        if matches!(value, Err(FetchError::Http(403))) {
            target.note_forbidden().await;
        }
        Some(value)
    })
    .await;
    match result {
        Ok(Some(Ok(system))) => {
            let off = system["PowerState"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("Off"));
            target.set_powered_off(off);
            Ok(off)
        }
        Ok(Some(Err(FetchError::Http(403)))) => Err(ReadError::Http(403)),
        Ok(None) => Err(ReadError::Blocked),
        Err(_) => Err(ReadError::DeadlineExceeded),
        Ok(Some(Err(err))) => Err(ReadError::from_fetch(err)),
    }
}

#[cfg(test)]
pub async fn collect(name: &str, target: &Target, inflight: &Semaphore, floors: &Floors) -> Round {
    collect_with_config(name, target, inflight, floors, DEFAULT_CONFIG).await
}

pub async fn collect_with_deadline(
    name: &str,
    target: &Target,
    inflight: &Semaphore,
    floors: &Floors,
    deadline: Duration,
) -> Round {
    collect_with_config(
        name,
        target,
        inflight,
        floors,
        Config {
            deadline,
            ..DEFAULT_CONFIG
        },
    )
    .await
}

async fn collect_with_config(
    name: &str,
    target: &Target,
    inflight: &Semaphore,
    floors: &Floors,
    config: Config,
) -> Round {
    if target.is_powered_off() {
        tracing::debug!(
            target = name,
            "skipping GPU memory round while host PowerState is Off"
        );
        return Round {
            reasons: vec!["host_powered_off".into()],
            ..Round::default()
        };
    }
    let deadline = Instant::now() + config.deadline;
    let mut reader = Reader {
        target,
        inflight,
        deadline,
        request_timeout: config.request_timeout,
        retry_delay: config.retry_delay,
        limit: config.limit,
        requests: 0,
        stopped: false,
    };
    let mut out = Round::default();
    let mut slot_issues = BTreeMap::new();
    let mut round_reasons = Vec::new();
    if !target.power_state_known() {
        match probe_power_state(target, inflight, deadline, config.request_timeout).await {
            Ok(true) => {
                tracing::debug!(
                    target = name,
                    "skipping GPU memory round after probing host PowerState=Off"
                );
                return Round {
                    reasons: vec!["host_powered_off".into()],
                    ..Round::default()
                };
            }
            Ok(false) => {}
            Err(err) => {
                if matches!(
                    err,
                    ReadError::Http(403) | ReadError::Blocked | ReadError::DeadlineExceeded
                ) {
                    reader.stopped = true;
                }
                round_reasons.push(format!("power_probe:{}", err.reason()));
                for i in 0..8 {
                    slot_issues.insert(format!("GPU_{i}"), format!("power_probe:{}", err.reason()));
                }
                out.missing_slots = slot_issues;
                out.reasons = round_reasons;
                warn_incomplete(name, 0, 0, &reader, &out);
                return out;
            }
        }
    }
    let memory = match reader.read(&format!("{MEMORY}?$expand=*($levels=1)")).await {
        Ok(value) => value,
        Err(err) => {
            if err.retryable() {
                target.clear_power_state();
            }
            round_reasons.push(format!("memory_collection:{}", err.reason()));
            for i in 0..8 {
                slot_issues.insert(
                    format!("GPU_{i}"),
                    format!("memory_collection:{}", err.reason()),
                );
            }
            out.missing_slots = slot_issues;
            out.reasons = round_reasons;
            warn_incomplete(name, 0, 0, &reader, &out);
            return out;
        }
    };
    if !complete_members(&memory, 8) {
        round_reasons.push("memory_collection_incomplete".into());
    }
    let mut members = BTreeMap::new();
    let mut duplicate = BTreeSet::new();
    for entry in memory["Members"].as_array().into_iter().flatten().take(8) {
        let item = match entry["Id"].as_str() {
            Some(_) => entry.clone(),
            None => {
                let Some((path, slot)) = entry["@odata.id"].as_str().and_then(|p| {
                    let slot = p
                        .strip_prefix(MEMORY)?
                        .strip_prefix('/')?
                        .strip_suffix("_DRAM_0")
                        .and_then(gpu_slot)?;
                    Some((p, slot))
                }) else {
                    continue;
                };
                let item = match reader.read(path).await {
                    Ok(item) => item,
                    Err(err) => {
                        slot_issues
                            .entry(slot.to_owned())
                            .or_insert_with(|| format!("memory_member:{}", err.reason()));
                        continue;
                    }
                };
                // Expanded result must be the exact advertised slot.
                if item["Id"].as_str() != path.rsplit('/').next() {
                    slot_issues
                        .entry(slot.to_owned())
                        .or_insert_with(|| "memory_id_mismatch".into());
                    continue;
                }
                item
            }
        };
        let Some(id) = item["Id"]
            .as_str()
            .and_then(|v| v.strip_suffix("_DRAM_0"))
            .and_then(gpu_slot)
        else {
            continue;
        };
        let flags = Gpu {
            pending: item
                .pointer("/Oem/Nvidia/RowRemappingPending")
                .and_then(Value::as_bool),
            failed: item
                .pointer("/Oem/Nvidia/RowRemappingFailed")
                .and_then(Value::as_bool),
            ..Default::default()
        };
        if members.insert(id.to_owned(), flags).is_some() {
            duplicate.insert(id.to_owned());
        }
    }
    for id in duplicate {
        members.remove(&id);
        slot_issues.insert(id, "duplicate_memory_slot".into());
        if !round_reasons.iter().any(|r| r == "duplicate_memory_slot") {
            round_reasons.push("duplicate_memory_slot".into());
        }
    }
    if members.is_empty() {
        round_reasons.push("no_memory_members".into());
        for i in 0..8 {
            slot_issues
                .entry(format!("GPU_{i}"))
                .or_insert_with(|| "missing_memory_slot".into());
        }
        out.missing_slots = slot_issues;
        out.reasons = round_reasons;
        warn_incomplete(name, 0, 0, &reader, &out);
        return out;
    }

    let processors = match reader.read(PROCESSORS).await {
        Ok(doc) => Some(doc),
        Err(err) => {
            round_reasons.push(format!("processors_collection:{}", err.reason()));
            for id in members.keys() {
                slot_issues
                    .entry(id.clone())
                    .or_insert_with(|| format!("processors_collection:{}", err.reason()));
            }
            None
        }
    };
    let mut details = BTreeMap::new();
    let mut repeated = BTreeSet::new();
    let mut advertised = BTreeSet::new();
    if let Some(doc) = &processors {
        if !complete_processor_collection(doc) {
            round_reasons.push("processors_collection_incomplete".into());
        }
        for m in doc["Members"].as_array().into_iter().flatten().take(16) {
            let Some(id) = m["@odata.id"]
                .as_str()
                .and_then(|p| p.strip_prefix(PROCESSORS))
                .and_then(|p| p.strip_prefix('/'))
                .and_then(gpu_slot)
            else {
                continue;
            };
            if !advertised.insert(id) {
                repeated.insert(id);
                slot_issues.insert(id.to_owned(), "duplicate_processor_slot".into());
            }
        }
        if !repeated.is_empty() {
            round_reasons.push("duplicate_processor_slot".into());
        }
        for id in advertised.iter().filter(|id| !repeated.contains(*id)) {
            let path = format!("{PROCESSORS}/{id}");
            match reader.read(&path).await {
                Ok(processor) if processor["Id"] == *id => {
                    if processor["Status"]["State"].as_str().is_none() {
                        slot_issues
                            .entry((*id).to_owned())
                            .or_insert_with(|| "missing_status_state".into());
                    }
                    details.insert((*id).to_owned(), (path, processor));
                }
                Ok(_) => {
                    slot_issues
                        .entry((*id).to_owned())
                        .or_insert_with(|| "processor_id_mismatch".into());
                }
                Err(err) => {
                    slot_issues
                        .entry((*id).to_owned())
                        .or_insert_with(|| format!("processor:{}", err.reason()));
                }
            }
        }
    }
    if !advertised.is_empty() && repeated.is_empty() {
        metrics::gpu_slots(&mut out.inventory, advertised.len());
        let known: Vec<_> = details
            .values()
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        // Incomplete collection may expose slots, but not a false online total.
        if processors
            .as_ref()
            .is_some_and(complete_processor_collection)
        {
            metrics::gpu_details(&mut out.inventory, &known, advertised.len());
        }
    }
    let raw = reader
        .read(REPORT)
        .await
        .ok()
        .map(|doc| report_counters(&doc, metrics::epoch()))
        .unwrap_or_default();
    for (id, gpu) in &mut members {
        if gpu.pending.is_none() || gpu.failed.is_none() {
            slot_issues
                .entry(id.clone())
                .or_insert_with(|| "missing_remapping_flags".into());
        }
        let Some((path, processor)) = details.get(id) else {
            slot_issues
                .entry(id.clone())
                .or_insert_with(|| "missing_processor_detail".into());
            continue;
        };
        let Some(gpu_id) = identity(processor, id) else {
            slot_issues
                .entry(id.clone())
                .or_insert_with(|| "missing_identity".into());
            continue;
        };
        gpu.identity = Some(gpu_id.clone());
        gpu.counters = raw.get(id).copied().unwrap_or_default();
        // A report belongs to a slot, not necessarily the newly installed GPU.
        if floors.get(id).is_some_and(|(old, _)| *old != gpu_id) {
            gpu.counters = [None; 4];
        }
        if let Some((_, old)) = floors.get(id).filter(|(identity, _)| *identity == gpu_id) {
            for (m, floor) in gpu.counters.iter_mut().zip(old) {
                if m.zip(*floor).is_some_and(|(m, floor)| m.source_at <= floor) {
                    *m = None;
                }
            }
        }
        if gpu.counters.iter().any(Option::is_none) {
            match reader
                .read(&format!("{MEMORY}/{id}_DRAM_0/MemoryMetrics"))
                .await
            {
                Ok(doc) => {
                    let fresh = direct_counters(&doc, metrics::epoch());
                    // Keep one coherent source per GPU when the direct read is
                    // complete; otherwise replace only missing measurements.
                    if fresh.iter().all(Option::is_some) {
                        gpu.counters = fresh;
                    } else {
                        for (have, value) in gpu.counters.iter_mut().zip(fresh) {
                            *have = have.or(value);
                        }
                    }
                    if gpu.counters.iter().any(Option::is_none) {
                        slot_issues
                            .entry(id.clone())
                            .or_insert_with(|| "missing_memory_counters".into());
                    }
                }
                Err(err) => {
                    slot_issues
                        .entry(id.clone())
                        .or_insert_with(|| format!("memory_metrics:{}", err.reason()));
                }
            }
        }
        let expected = format!("{path}/Oem/Nvidia/ProcessorResetMetrics");
        if processor
            .pointer("/Oem/Nvidia/ProcessorResetMetrics/@odata.id")
            .and_then(Value::as_str)
            == Some(expected.as_str())
        {
            gpu.marker = reader
                .read(&expected)
                .await
                .ok()
                .as_ref()
                .and_then(reset_marker);
        }
    }
    if members.len() < 8 || advertised.len() < 8 {
        for slot in expected_slots(&members, &advertised) {
            if !members.contains_key(&slot) {
                slot_issues
                    .entry(slot)
                    .or_insert_with(|| "missing_memory_slot".into());
            } else if !advertised.contains(slot.as_str()) {
                slot_issues
                    .entry(slot)
                    .or_insert_with(|| "missing_processor_slot".into());
            }
        }
    }
    if reader.stopped && round_reasons.is_empty() && slot_issues.is_empty() {
        round_reasons.push("reader_stopped".into());
    }
    let all_status_present = details
        .values()
        .all(|(_, p)| p["Status"]["State"].as_str().is_some());
    let all_gpu_data_present = members.values().all(|g| {
        g.pending.is_some()
            && g.failed.is_some()
            && g.identity.is_some()
            && g.counters.iter().all(Option::is_some)
    });
    let same_slot_family = single_slot_family(
        members
            .keys()
            .map(String::as_str)
            .chain(advertised.iter().copied()),
    );
    out.complete = complete_members(&memory, 8)
        && members.len() == 8
        && advertised.len() == 8
        && repeated.is_empty()
        && same_slot_family
        && members.keys().eq(details.keys())
        && all_status_present
        && all_gpu_data_present
        && !reader.stopped
        && processors
            .as_ref()
            .is_some_and(complete_processor_collection);
    out.gpus = members;
    out.missing_slots = slot_issues;
    out.reasons = round_reasons;
    if !out.complete {
        warn_incomplete(name, out.gpus.len(), details.len(), &reader, &out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_stale_missing_future_and_duplicate_report_samples() {
        let path = format!("{MEMORY}/GPU_0_DRAM_0/MemoryMetrics#{}", COUNTERS[1].1);
        let row = |stamp| json!({"MetricProperty":path,"MetricValue":"7","Timestamp":stamp});
        let now = 1000.0;
        let fresh = row("1970-01-01T00:16:39Z");
        assert_eq!(
            report_counters(&json!({"MetricValues":[fresh]}), now)["GPU_0"][1]
                .unwrap()
                .value,
            7.0
        );
        assert!(report_counters(&json!({"MetricValues":[row("1970-01-01T00:01:40Z"),row("1970-01-01T00:18:00Z"),row("invalid"),row("1970-01-01T00:16:39")]}),now).is_empty());
        let result = report_counters(&json!({"MetricValues":[fresh.clone(),fresh]}), now);
        assert!(result["GPU_0"][1].is_none());
        let direct = direct_counters(
            &json!({"LifeTime":{"UncorrectableECCErrorCount":7,"CorrectableECCErrorCount":false}}),
            now,
        );
        assert!(direct[0].is_none());
        assert_eq!(direct[1].unwrap().source_at, now);
    }
    #[tokio::test]
    async fn reads_one_bounded_round_and_baseline_reuses_memory_reads() {
        use axum::{
            extract::{OriginalUri, State},
            routing::get,
            Json, Router,
        };
        use std::sync::{Arc, Mutex};
        async fn fixture(
            State(seen): State<Arc<Mutex<Vec<String>>>>,
            OriginalUri(uri): OriginalUri,
        ) -> Json<Value> {
            let path = uri.path();
            seen.lock().unwrap().push(path.to_owned());
            if path == MEMORY {
                return Json(
                    json!({"Members":(0..8).map(|i|json!({"@odata.id":format!("{MEMORY}/GPU_{i}_DRAM_0")})).collect::<Vec<_>>()}),
                );
            }
            if path == PROCESSORS {
                let mut members = (0..8)
                    .map(|i| json!({"@odata.id":format!("{PROCESSORS}/GPU_{i}")}))
                    .collect::<Vec<_>>();
                members.push(json!({"@odata.id":format!("{PROCESSORS}/OtherProcessor")}));
                return Json(json!({"Members":members,"Members@odata.count":9}));
            }
            if path == REPORT {
                return Json(json!({"MetricValues":[]}));
            }
            if path.starts_with(MEMORY) && path.ends_with("/MemoryMetrics") {
                return Json(
                    json!({"LifeTime":{"CorrectableECCErrorCount":1,"UncorrectableECCErrorCount":2},"Oem":{"Nvidia":{"RowRemapping":{"CorrectableRowRemappingCount":3,"UncorrectableRowRemappingCount":4}}}}),
                );
            }
            if path.starts_with(MEMORY) && path.ends_with("_DRAM_0") {
                return Json(
                    json!({"Id":path.rsplit('/').next(),"Oem":{"Nvidia":{"RowRemappingPending":false,"RowRemappingFailed":false}}}),
                );
            }
            if path.starts_with(PROCESSORS) && path.ends_with("/ProcessorResetMetrics") {
                return Json(json!({"ResetCount": 1}));
            }
            if let Some(id) = path
                .strip_prefix(PROCESSORS)
                .and_then(|p| p.strip_prefix('/'))
                .and_then(gpu_slot)
            {
                return Json(
                    json!({"Id":id,"UUID":format!("uuid-{id}"),"SerialNumber":format!("serial-{id}"),"Status":{"State":"Enabled"},"MemorySummary":{"TotalMemorySizeMiB":288000},"Oem":{"Nvidia":{"ProcessorResetMetrics":{"@odata.id":format!("{PROCESSORS}/{id}/Oem/Nvidia/ProcessorResetMetrics")}}}}),
                );
            }
            Json(json!({}))
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let router = Router::new()
            .fallback(get(fixture))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut t = Target::mock(&format!("http://{addr}/"));
        t.gpu_memory_state = true;
        t.set_powered_off(false);
        let inflight = Semaphore::new(4);
        let round = collect("bmc", &t, &inflight, &Floors::new()).await;
        assert!(round.complete);
        assert_eq!(seen.lock().unwrap().len(), 35);
        assert!(seen.lock().unwrap().len() <= usize::from(LIMIT));
        assert!(!seen
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.ends_with("/OtherProcessor")));
        assert_eq!(round.gpus.len(), 8);
        assert_eq!(
            round.gpus["GPU_0"].identity.as_deref(),
            Some("uuid-GPU_0|serial-GPU_0")
        );
        assert_eq!(
            round.gpus["GPU_0"].marker.as_deref(),
            Some("{\"ResetCount\":1}")
        );
        assert_eq!(round.gpus["GPU_0"].counters[3].unwrap().value, 4.0);
        *t.gpu_memory_snapshot.lock().await = Some(crate::gpu_memory::Snapshot {
            observed_at: metrics::epoch(),
            complete: round.complete,
            state: vec![],
            inventory: round.inventory,
            ..Default::default()
        });
        seen.lock().unwrap().clear();
        let _ = super::super::collect("bmc", &t, &inflight).await;
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|s| s == "/redfish/v1/Systems/System_0"));
        assert!(!seen
            .iter()
            .any(|s| s == REPORT || s.starts_with(PROCESSORS) || s.starts_with(MEMORY)));
        task.abort();
    }

    #[tokio::test]
    async fn retries_transient_5xx_and_timeout_once_and_bounds_persistent_failure() {
        use axum::{
            extract::{OriginalUri, State},
            http::StatusCode,
            response::IntoResponse,
            routing::get,
            Json, Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        #[derive(Clone, Copy)]
        enum Mode {
            Transient503,
            TransientTimeout,
            Persistent503,
            Forbidden,
        }

        struct MockState {
            mode: Mode,
            gpu4_hits: AtomicUsize,
            seen: Mutex<Vec<String>>,
        }

        async fn fixture(
            State(state): State<Arc<MockState>>,
            OriginalUri(uri): OriginalUri,
        ) -> impl IntoResponse {
            let path = uri.path();
            state.seen.lock().unwrap().push(path.to_owned());
            if path == format!("{PROCESSORS}/GPU_4") {
                let hit = state.gpu4_hits.fetch_add(1, Ordering::SeqCst);
                match state.mode {
                    Mode::Transient503 if hit == 0 => {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Mode::TransientTimeout if hit == 0 => {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        return StatusCode::OK.into_response();
                    }
                    Mode::Persistent503 => {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Mode::Forbidden => {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    _ => {}
                }
            }
            let body = if path == MEMORY {
                json!({"Members":(0..8).map(|i| json!({
                    "Id": format!("GPU_{i}_DRAM_0"),
                    "Oem": {"Nvidia": {"RowRemappingPending": false, "RowRemappingFailed": false}}
                })).collect::<Vec<_>>()})
            } else if path == PROCESSORS {
                json!({"Members":(0..8).map(|i| json!({"@odata.id": format!("{PROCESSORS}/GPU_{i}")})).collect::<Vec<_>>(),"Members@odata.count":8})
            } else if path == REPORT {
                json!({"MetricValues": []})
            } else if path.starts_with(MEMORY) && path.ends_with("/MemoryMetrics") {
                json!({"LifeTime":{"CorrectableECCErrorCount":1,"UncorrectableECCErrorCount":2},"Oem":{"Nvidia":{"RowRemapping":{"CorrectableRowRemappingCount":3,"UncorrectableRowRemappingCount":4}}}})
            } else if path.starts_with(PROCESSORS) && path.ends_with("/ProcessorResetMetrics") {
                json!({"ResetCount": 1})
            } else if let Some(id) = path
                .strip_prefix(PROCESSORS)
                .and_then(|p| p.strip_prefix('/'))
                .and_then(gpu_slot)
            {
                json!({"Id":id,"UUID":format!("uuid-{id}"),"SerialNumber":format!("serial-{id}"),"Status":{"State":"Enabled"},"MemorySummary":{"TotalMemorySizeMiB":288000},"Oem":{"Nvidia":{"ProcessorResetMetrics":{"@odata.id":format!("{PROCESSORS}/{id}/Oem/Nvidia/ProcessorResetMetrics")}}}})
            } else {
                json!({})
            };
            Json(body).into_response()
        }

        let fast_cfg = Config {
            deadline: Duration::from_secs(5),
            request_timeout: Duration::from_millis(50),
            retry_delay: Duration::from_millis(5),
            limit: LIMIT,
        };

        for mode in [Mode::Transient503, Mode::TransientTimeout] {
            let state = Arc::new(MockState {
                mode,
                gpu4_hits: AtomicUsize::new(0),
                seen: Mutex::new(Vec::new()),
            });
            let router = Router::new()
                .fallback(get(fixture))
                .with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let t = Target::mock(&format!("http://{addr}/"));
            let round =
                collect_with_config("B300-01", &t, &Semaphore::new(4), &Floors::new(), fast_cfg)
                    .await;
            assert!(round.complete);
            assert!(round.missing_slots.is_empty());
            assert_eq!(state.gpu4_hits.load(Ordering::SeqCst), 2);
            assert_eq!(
                round
                    .inventory
                    .iter()
                    .filter(|m| m.name() == "redfish_gpu_online")
                    .count(),
                8
            );
            assert!(round
                .inventory
                .iter()
                .any(|m| m.name() == "redfish_gpu_online_count"));
            task.abort();
        }

        // Persistent 503 retries at most once, leaves the other 7 cards online, and omits aggregates.
        let state = Arc::new(MockState {
            mode: Mode::Persistent503,
            gpu4_hits: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        });
        let router = Router::new()
            .fallback(get(fixture))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let t = Target::mock(&format!("http://{addr}/"));
        let round =
            collect_with_config("B300-01", &t, &Semaphore::new(4), &Floors::new(), fast_cfg).await;
        assert!(!round.complete);
        assert_eq!(state.gpu4_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            round.missing_slots.get("GPU_4").map(String::as_str),
            Some("processor:http_503")
        );
        assert_eq!(
            round
                .inventory
                .iter()
                .filter(|m| m.name() == "redfish_gpu_online")
                .count(),
            7
        );
        assert!(round
            .inventory
            .iter()
            .all(|m| m.name() != "redfish_gpu_online_count"));
        task.abort();

        // HTTP 403 must never retry and must stop the round + enter target backoff.
        let state = Arc::new(MockState {
            mode: Mode::Forbidden,
            gpu4_hits: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        });
        let router = Router::new()
            .fallback(get(fixture))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let t = Target::mock(&format!("http://{addr}/"));
        let round =
            collect_with_config("B300-01", &t, &Semaphore::new(4), &Floors::new(), fast_cfg).await;
        assert!(!round.complete);
        assert_eq!(state.gpu4_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            round.missing_slots.get("GPU_4").map(String::as_str),
            Some("processor:http_403")
        );
        assert_eq!(t.blocked().await, Some(true));
        task.abort();

        // Retry never exceeds remaining request quota.
        let state = Arc::new(MockState {
            mode: Mode::Persistent503,
            gpu4_hits: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        });
        let router = Router::new()
            .fallback(get(fixture))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let t = Target::mock(&format!("http://{addr}/"));
        t.set_powered_off(false);
        let quota_cfg = Config {
            limit: 7, // 1 MEMORY + 1 PROCESSORS + 5 GPU details (GPU_0..GPU_4), no room for GPU_4 retry
            ..fast_cfg
        };
        let round =
            collect_with_config("B300-01", &t, &Semaphore::new(4), &Floors::new(), quota_cfg).await;
        assert!(!round.complete);
        assert_eq!(state.seen.lock().unwrap().len(), 7);
        assert_eq!(state.gpu4_hits.load(Ordering::SeqCst), 1);
        task.abort();
    }

    #[tokio::test]
    async fn incomplete_or_missing_gpu_memory_snapshot_marks_gpu_group_failed() {
        use axum::{extract::OriginalUri, routing::get, Json, Router};
        let router = Router::new().fallback(get(|OriginalUri(uri): OriginalUri| async move {
            let body = match uri.path() {
                "/redfish/v1/Systems/System_0" => {
                    json!({"PowerState":"On","Status":{"HealthRollup":"OK"}})
                }
                "/redfish/v1/TelemetryService/MetricReports/HGX_PlatformEnvironmentMetrics_0" => {
                    json!({"MetricValues":[{"MetricProperty":"/HGX_GPU_0_TEMP_0","MetricValue":"51"}]})
                }
                _ => json!({"Members":[]}),
            };
            Json(body)
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut t = Target::mock(&format!("http://{addr}/"));
        t.gpu_memory_state = true;
        let inflight = Semaphore::new(4);

        // Missing snapshot -> group="gpu" must fail even though GPU temp report succeeded.
        let rendered = metrics::render(
            "B300-01",
            super::super::collect("B300-01", &t, &inflight).await,
            0.1,
        );
        assert!(rendered.contains("redfish_group_success{target=\"B300-01\",group=\"gpu\"} 0\n"));

        // Incomplete snapshot -> group="gpu" must still report 0 even with redfish_gpu_count=8.
        let mut partial_inv = Vec::new();
        metrics::gpu_slots(&mut partial_inv, 8);
        *t.gpu_memory_snapshot.lock().await = Some(crate::gpu_memory::Snapshot {
            observed_at: metrics::epoch(),
            complete: false,
            inventory: partial_inv.clone(),
            ..Default::default()
        });
        let rendered = metrics::render(
            "B300-01",
            super::super::collect("B300-01", &t, &inflight).await,
            0.1,
        );
        assert!(rendered.contains("redfish_gpu_count{target=\"B300-01\"} 8\n"));
        assert!(rendered.contains("redfish_group_success{target=\"B300-01\",group=\"gpu\"} 0\n"));

        // Complete fresh snapshot -> group="gpu" reports 1.
        *t.gpu_memory_snapshot.lock().await = Some(crate::gpu_memory::Snapshot {
            observed_at: metrics::epoch(),
            complete: true,
            inventory: partial_inv,
            ..Default::default()
        });
        let rendered = metrics::render(
            "B300-01",
            super::super::collect("B300-01", &t, &inflight).await,
            0.1,
        );
        assert!(rendered.contains("redfish_group_success{target=\"B300-01\",group=\"gpu\"} 1\n"));
        task.abort();
    }

    #[tokio::test]
    async fn powered_off_target_skips_gpu_memory_requests() {
        use axum::{Json, Router};
        use std::sync::Arc;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let router = Router::new().fallback(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        target.set_powered_off(true);
        let round = collect("B200-01", &target, &Semaphore::new(4), &Floors::default()).await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(round.reasons, vec!["host_powered_off"]);
        task.abort();
    }

    #[tokio::test]
    async fn unknown_power_state_probes_system_before_hgx_and_skips_when_off() {
        use axum::{extract::OriginalUri, routing::get, Json, Router};
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let router = Router::new().fallback(get(move |OriginalUri(uri): OriginalUri| {
            let log = log.clone();
            async move {
                let path = uri.path().to_owned();
                log.lock().unwrap().push(path.clone());
                if path == "/redfish/v1/Systems/System_0" {
                    return Json(json!({"PowerState": "Off", "Status": {"Health": "OK"}}));
                }
                panic!("unexpected HGX/non-system request while host is Off: {path}");
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        assert!(!target.power_state_known());

        // First round probes System_0 once, records PowerState=Off, and never touches HGX.
        let round = collect("B200-01", &target, &Semaphore::new(4), &Floors::default()).await;
        assert!(target.is_powered_off());
        assert_eq!(round.reasons, vec!["host_powered_off"]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["/redfish/v1/Systems/System_0".to_owned()]
        );

        // Subsequent round skips immediately with zero HTTP requests.
        let round2 = collect("B200-01", &target, &Semaphore::new(4), &Floors::default()).await;
        assert_eq!(round2.reasons, vec!["host_powered_off"]);
        assert_eq!(seen.lock().unwrap().len(), 1);
        task.abort();
    }

    #[tokio::test]
    async fn memory_timeout_clears_power_state_and_reprobes_next_round() {
        use axum::{
            extract::OriginalUri, http::StatusCode, response::IntoResponse, routing::get, Json,
            Router,
        };
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let router = Router::new().fallback(get(move |OriginalUri(uri): OriginalUri| {
            let log = log.clone();
            async move {
                let path = uri.path().to_owned();
                log.lock().unwrap().push(path.clone());
                if path == "/redfish/v1/Systems/System_0" {
                    return Json(json!({"PowerState": "Off"})).into_response();
                }
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        target.set_powered_off(false);
        let cfg = Config {
            deadline: Duration::from_secs(2),
            request_timeout: Duration::from_millis(50),
            retry_delay: Duration::from_millis(5),
            limit: LIMIT,
        };

        // First round fails on MEMORY (503) and clears cached power state.
        let round1 = collect_with_config(
            "B200-05",
            &target,
            &Semaphore::new(4),
            &Floors::default(),
            cfg,
        )
        .await;
        assert!(!round1.complete);
        assert!(!target.power_state_known());

        // Second round re-probes System_0, discovers PowerState=Off, and skips HGX.
        seen.lock().unwrap().clear();
        let round2 = collect_with_config(
            "B200-05",
            &target,
            &Semaphore::new(4),
            &Floors::default(),
            cfg,
        )
        .await;
        assert!(target.is_powered_off());
        assert_eq!(round2.reasons, vec!["host_powered_off"]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["/redfish/v1/Systems/System_0".to_owned()]
        );
        task.abort();
    }

    #[tokio::test]
    async fn b200_gpu_sxm_slots_complete_round_and_produce_online_count() {
        use axum::{
            extract::OriginalUri, http::StatusCode, response::IntoResponse, routing::get, Json,
            Router,
        };
        let router = Router::new().fallback(get(|OriginalUri(uri): OriginalUri| async move {
            let path = uri.path();
            if path == "/redfish/v1/Systems/System_0" {
                return Json(json!({"PowerState": "On"})).into_response();
            }
            if path == MEMORY {
                return Json(json!({
                    "Members": (1..=8).map(|i| json!({"@odata.id": format!("{MEMORY}/GPU_SXM_{i}_DRAM_0")})).collect::<Vec<_>>(),
                    "Members@odata.count": 8
                })).into_response();
            }
            if path == PROCESSORS {
                let mut members = vec![json!({"@odata.id": format!("{PROCESSORS}/FPGA_0")})];
                members.extend((1..=8).map(|i| json!({"@odata.id": format!("{PROCESSORS}/GPU_SXM_{i}")})));
                return Json(json!({"Members": members, "Members@odata.count": 9})).into_response();
            }
            if path == REPORT {
                return StatusCode::NOT_FOUND.into_response();
            }
            if path.starts_with(MEMORY) && path.ends_with("/MemoryMetrics") {
                return Json(json!({
                    "LifeTime": {"CorrectableECCErrorCount": 0, "UncorrectableECCErrorCount": 0},
                    "Oem": {"Nvidia": {"RowRemapping": {"CorrectableRowRemappingCount": 0, "UncorrectableRowRemappingCount": 0}}}
                })).into_response();
            }
            if path.starts_with(MEMORY) && path.ends_with("_DRAM_0") {
                return Json(json!({
                    "Id": path.rsplit('/').next(),
                    "Oem": {"Nvidia": {"RowRemappingPending": false, "RowRemappingFailed": false}}
                })).into_response();
            }
            if let Some(id) = path
                .strip_prefix(PROCESSORS)
                .and_then(|p| p.strip_prefix('/'))
                .and_then(gpu_slot)
            {
                return Json(json!({
                    "Id": id,
                    "UUID": format!("uuid-{id}"),
                    "SerialNumber": format!("serial-{id}"),
                    "Status": {"State": "Enabled"},
                    "MemorySummary": {"TotalMemorySizeMiB": 183359}
                })).into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let target = Target::mock(&format!("http://{addr}/"));
        let round = collect("B200-24", &target, &Semaphore::new(4), &Floors::new()).await;
        assert!(
            round.complete,
            "reasons={:?} missing={:?}",
            round.reasons, round.missing_slots
        );
        assert_eq!(round.gpus.len(), 8);
        assert!(round.gpus.contains_key("GPU_SXM_1"));
        assert!(round.gpus.contains_key("GPU_SXM_8"));
        assert!(round
            .inventory
            .iter()
            .any(|m| m.name() == "redfish_gpu_online_count"));
        task.abort();
    }
}
