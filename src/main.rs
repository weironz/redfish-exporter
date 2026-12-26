//! Standalone, read-only multi-model Redfish exporter.
mod bmc;
mod capabilities;
mod gpu_memory;
mod metrics;

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Semaphore;

const DEFAULT_MAX_INFLIGHT: usize = 4;
const MIN_MAX_INFLIGHT: usize = 1;
const MAX_MAX_INFLIGHT: usize = 64;

fn parse_max_inflight(raw: Option<&str>) -> Result<usize> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_MAX_INFLIGHT);
    };
    let value = raw
        .parse::<usize>()
        .context("invalid REDFISH_EXPORTER_MAX_INFLIGHT")?;
    if !(MIN_MAX_INFLIGHT..=MAX_MAX_INFLIGHT).contains(&value) {
        bail!("REDFISH_EXPORTER_MAX_INFLIGHT must be {MIN_MAX_INFLIGHT}..={MAX_MAX_INFLIGHT}");
    }
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetsFile {
    targets: HashMap<String, bmc::TargetConfig>,
}

#[derive(Clone)]
struct App {
    targets: Arc<HashMap<String, Arc<bmc::Target>>>,
    inflight: Arc<Semaphore>,
    slow_inflight: Arc<Semaphore>,
    slow_interval: Duration,
}

fn load_targets(
    path: &Path,
    enable_b300_drive_wear: bool,
) -> Result<HashMap<String, Arc<bmc::Target>>> {
    let metadata = std::fs::metadata(path).with_context(|| format!("targets file {path:?}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("targets file must not be readable by group or others");
        }
    }
    if metadata.len() > 256 * 1024 {
        bail!("targets file exceeds 256 KiB");
    }
    let file: TargetsFile = serde_json::from_slice(&std::fs::read(path)?)?;
    if file.targets.is_empty() || file.targets.len() > 256 {
        bail!("targets file must contain 1..=256 targets");
    }
    file.targets
        .into_iter()
        .map(|(name, config)| {
            if name.is_empty()
                || name.len() > 96
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                bail!("invalid target name");
            }
            let mut target = bmc::Target::new(config)?;
            if enable_b300_drive_wear {
                target.enable_b300_drive_wear();
            }
            Ok((name, Arc::new(target)))
        })
        .collect()
}

async fn healthz() -> &'static str {
    "ok\n"
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BindingCheck {
    target: String,
    address: String,
    profile: String,
    credential_ref: String,
    #[serde(default)]
    slow_drive_wear: bool,
}
/// Local config comparison only; deliberately never opens a BMC session.
async fn binding_check(State(app): State<App>, Json(check): Json<BindingCheck>) -> Json<bool> {
    Json(app.targets.get(&check.target).is_some_and(|target| {
        target.binding_matches(&check.address, &check.profile, &check.credential_ref)
            && (!check.slow_drive_wear || target.slow_drive_wear)
    }))
}
async fn capability(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> Response {
    match q.get("target").and_then(|alias| app.targets.get(alias)) {
        Some(target) => axum::Json(target.capabilities()).into_response(),
        None => (StatusCode::NOT_FOUND, "configured target alias required").into_response(),
    }
}

async fn refresh_drive_wear(
    name: String,
    target: Arc<bmc::Target>,
    admission: Arc<Semaphore>,
    interval: Duration,
) {
    // Dedupe queued and active batches without locking the fast scrape.
    let Ok(_target_slot) = target.slow_lock.try_lock() else {
        return;
    };
    if target
        .slow_due
        .lock()
        .await
        .is_some_and(|last| last.elapsed() < interval)
    {
        return;
    }
    // Wait outside the batch timeout and never hold the BMC lock in this queue.
    let Ok(_batch_slot) = admission.acquire().await else {
        return;
    };
    *target.slow_due.lock().await = Some(std::time::Instant::now());
    let result = tokio::time::timeout(
        Duration::from_secs(90),
        bmc::collect_drive_wear(&name, &target),
    )
    .await
    .unwrap_or_else(|_| {
        tracing::warn!(target = name, "slow Redfish drive wear batch timed out");
        bmc::Collection::failed()
    });
    *target.slow_snapshot.lock().await = Some(metrics::render_slow(&name, result));
}

async fn scrape(State(app): State<App>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(name) = q.get("target") else {
        return (StatusCode::BAD_REQUEST, "missing target").into_response();
    };
    let Some(target) = app.targets.get(name) else {
        return (StatusCode::NOT_FOUND, "unknown target").into_response();
    };
    // A slow prior scrape must never open a second BMC session for the same target.
    let Ok(_fast_guard) = target.fast_lock.try_lock() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "scrape already running").into_response();
    };
    let start = std::time::Instant::now();
    let result = match tokio::time::timeout(Duration::from_secs(140), async {
        let _guard = target.scrape_lock.lock().await;
        bmc::collect(name, target, &app.inflight).await
    })
    .await
    {
        Ok(result) => result,
        Err(_) => {
            target.note_timeout().await;
            bmc::Collection::failed()
        }
    };
    if target.slow_drive_wear
        && result.up
        && !result.blocked
        && !result.powered_off
        && !result.failed_groups.contains("drives")
    {
        tokio::spawn(refresh_drive_wear(
            name.clone(),
            Arc::clone(target),
            Arc::clone(&app.slow_inflight),
            app.slow_interval,
        ));
    }
    let body = metrics::render(name, result, start.elapsed().as_secs_f64());
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

async fn slow_metrics(
    State(app): State<App>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(target) = q.get("target").and_then(|name| app.targets.get(name)) else {
        return (StatusCode::NOT_FOUND, "configured target alias required").into_response();
    };
    if !target.slow_drive_wear {
        return (StatusCode::NOT_FOUND, "slow group disabled").into_response();
    }
    let body = target
        .slow_snapshot
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| {
            "# TYPE redfish_group_success gauge\nredfish_group_success{group=\"drive_wear\"} 0\n"
                .into()
        });
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

async fn gpu_memory_metrics(
    State(app): State<App>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(target) = q.get("target").and_then(|alias| app.targets.get(alias)) else {
        return (StatusCode::NOT_FOUND, "configured target alias required").into_response();
    };
    if !target.gpu_memory_state {
        return (StatusCode::NOT_FOUND, "GPU memory state disabled").into_response();
    }
    let state = target.gpu_memory_snapshot.lock().await;
    let Some(snapshot) = state.as_ref().filter(|s| s.fresh(metrics::epoch())) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "GPU memory snapshot not ready",
        )
            .into_response();
    };
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics::render_gpu_memory(&snapshot.state),
    )
        .into_response()
}

const MIN_GPU_MEMORY_DEADLINE_SECS: u64 = 30;
const MAX_GPU_MEMORY_DEADLINE_SECS: u64 = 240;

fn parse_gpu_memory_deadline(raw: Option<&str>, interval_secs: u64) -> Result<Duration> {
    let secs = match raw {
        Some(raw) => raw
            .parse::<u64>()
            .context("invalid REDFISH_EXPORTER_GPU_MEMORY_DEADLINE_SECS")?,
        None => bmc::gpu_memory::DEFAULT_ROUND_DEADLINE_SECS,
    };
    let upper = MAX_GPU_MEMORY_DEADLINE_SECS.min(interval_secs.saturating_sub(60));
    if !(MIN_GPU_MEMORY_DEADLINE_SECS..=upper).contains(&secs) {
        bail!(
            "REDFISH_EXPORTER_GPU_MEMORY_DEADLINE_SECS must be {MIN_GPU_MEMORY_DEADLINE_SECS}..={upper}"
        );
    }
    Ok(Duration::from_secs(secs))
}

fn start_gpu_memory(app: &App, max_inflight: usize) -> Result<()> {
    let mut opted_in: Vec<_> = app
        .targets
        .iter()
        .filter(|(_, target)| target.gpu_memory_state)
        .collect();
    if opted_in.is_empty() {
        return Ok(());
    }
    opted_in.sort_unstable_by_key(|(name, _)| *name);
    for (_, target) in &opted_in {
        if app
            .targets
            .values()
            .filter(|other| other.address() == target.address())
            .count()
            != 1
        {
            bail!("GPU memory state requires one alias per BMC");
        }
    }
    let path = std::env::var_os("REDFISH_EXPORTER_GPU_MEMORY_STATE_FILE")
        .context("GPU memory opt-in requires REDFISH_EXPORTER_GPU_MEMORY_STATE_FILE")?;
    let interval = std::env::var("REDFISH_EXPORTER_GPU_MEMORY_INTERVAL_SECS")
        .unwrap_or_else(|_| "300".into())
        .parse::<u64>()
        .context("invalid GPU memory polling interval")?;
    if !(300..=480).contains(&interval) {
        bail!("GPU memory polling interval must be 300..=480 seconds");
    }
    let deadline = match std::env::var("REDFISH_EXPORTER_GPU_MEMORY_DEADLINE_SECS") {
        Ok(raw) => parse_gpu_memory_deadline(Some(&raw), interval)?,
        Err(std::env::VarError::NotPresent) => parse_gpu_memory_deadline(None, interval)?,
        Err(err) => return Err(err).context("invalid REDFISH_EXPORTER_GPU_MEMORY_DEADLINE_SECS"),
    };
    let tracker = Arc::new(Mutex::new(gpu_memory::Tracker::load(path.into())?));
    // One schedule per target. Stagger all devices; cap concurrent background
    // rounds at half of max_inflight (min 2) so baseline scrapes always keep
    // headroom while large fleets avoid starvation.
    let admission = Arc::new(Semaphore::new((max_inflight / 2).max(2)));
    let count = opted_in.len() as u64;
    for (i, (name, target)) in opted_in.into_iter().enumerate() {
        let name = name.clone();
        let target = Arc::clone(target);
        let inflight = Arc::clone(&app.inflight);
        let admission = Arc::clone(&admission);
        let tracker = Arc::clone(&tracker);
        tokio::spawn(async move {
            use tokio::time::{self, Instant, MissedTickBehavior};
            let delay = Duration::from_secs(i as u64 * interval / count);
            let mut ticker =
                time::interval_at(Instant::now() + delay, Duration::from_secs(interval));
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                // Do not pile up overdue rounds under load.
                let Ok(permit) = time::timeout(Duration::from_secs(30), admission.acquire()).await
                else {
                    continue;
                };
                let Ok(_permit) = permit else { return };
                let t = Arc::clone(&tracker);
                let address = target.address().to_owned();
                let floor_address = address.clone();
                let floors = tokio::task::spawn_blocking(move || {
                    t.lock().map(|state| state.floors(&floor_address)).ok()
                })
                .await
                .ok()
                .flatten();
                let Some(floors) = floors else {
                    *target.gpu_memory_snapshot.lock().await = None;
                    continue;
                };
                let round = bmc::gpu_memory::collect_with_deadline(
                    &name, &target, &inflight, &floors, deadline,
                )
                .await;
                let round_complete = round.complete;
                let now = metrics::epoch();
                let t = Arc::clone(&tracker);
                let host = name.clone();
                let result = tokio::task::spawn_blocking(move || {
                    t.lock()
                        .map_err(|_| anyhow::anyhow!("GPU baseline lock poisoned"))?
                        .apply(&host, &address, round, now)
                })
                .await;
                let mut slot = target.gpu_memory_snapshot.lock().await;
                *slot = match result {
                    Ok(Ok(snapshot)) => {
                        if round_complete && !snapshot.complete {
                            tracing::warn!(
                                target = name,
                                "GPU memory round became incomplete during baseline update"
                            );
                        }
                        Some(snapshot.merge_incomplete(slot.as_ref(), now))
                    }
                    _ => {
                        tracing::warn!(target = name, "GPU memory snapshot persistence failed");
                        None
                    }
                };
            }
        });
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!(
            "redfish-exporter v{} ({})",
            env!("CARGO_PKG_VERSION"),
            std::env::var("REDFISH_EXPORTER_BUILD_SHA").unwrap_or_else(|_| "unknown".into())
        );
        return Ok(());
    }
    tracing_subscriber::fmt::init();
    let path = std::env::var("REDFISH_EXPORTER_TARGETS_FILE")
        .unwrap_or_else(|_| "/run/secrets/redfish-targets.json".into());
    let bind: SocketAddr = std::env::var("REDFISH_EXPORTER_BIND")
        .unwrap_or_else(|_| "127.0.0.1:19626".into())
        .parse()
        .context("invalid REDFISH_EXPORTER_BIND")?;
    if !bind.ip().is_loopback() {
        bail!("exporter must bind to loopback");
    }
    let enable_b300_drive_wear = std::env::var("REDFISH_EXPORTER_B300_DRIVE_WEAR")
        .unwrap_or_else(|_| "false".into())
        .parse::<bool>()
        .context("invalid REDFISH_EXPORTER_B300_DRIVE_WEAR")?;
    let max_inflight = match std::env::var("REDFISH_EXPORTER_MAX_INFLIGHT") {
        Ok(raw) => parse_max_inflight(Some(&raw))?,
        Err(std::env::VarError::NotPresent) => DEFAULT_MAX_INFLIGHT,
        Err(err) => return Err(err).context("invalid REDFISH_EXPORTER_MAX_INFLIGHT"),
    };
    let slow_interval = if enable_b300_drive_wear { 7200 } else { 1800 };
    let app = App {
        targets: Arc::new(load_targets(Path::new(&path), enable_b300_drive_wear)?),
        inflight: Arc::new(Semaphore::new(max_inflight)),
        slow_inflight: Arc::new(Semaphore::new(1)),
        slow_interval: Duration::from_secs(slow_interval),
    };
    start_gpu_memory(&app, max_inflight)?;
    tracing::info!(
        targets = app.targets.len(),
        %bind,
        max_inflight,
        "read-only Redfish exporter starting"
    );
    let listener = tokio::net::TcpListener::bind(bind).await?;
    axum::serve(
        listener,
        Router::new()
            .route("/healthz", get(healthz))
            .route("/capabilities", get(capability))
            .route("/binding-check", post(binding_check))
            .route("/metrics", get(scrape))
            .route("/slow-metrics", get(slow_metrics))
            .route("/gpu-memory-metrics", get(gpu_memory_metrics))
            .layer(axum::extract::DefaultBodyLimit::max(4096))
            .with_state(app),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn queued_wear_batch_does_not_lock_bmc_or_start_its_cadence() {
        let target = Arc::new(
            bmc::Target::new(
                serde_json::from_value(serde_json::json!({
                    "address":"10.0.0.1", "username":"fixture", "password":"fixture",
                    "slow_drive_wear":true
                }))
                .unwrap(),
            )
            .unwrap(),
        );
        let slot = Arc::new(Semaphore::new(0));
        let worker = tokio::spawn(refresh_drive_wear(
            "fixture".into(),
            target.clone(),
            slot.clone(),
            Duration::from_secs(7200),
        ));
        tokio::task::yield_now().await;
        assert!(target.slow_lock.try_lock().is_err());
        assert!(target.scrape_lock.try_lock().is_ok());
        assert!(target.slow_due.lock().await.is_none());
        slot.close();
        worker.await.unwrap();
        assert!(target.slow_snapshot.lock().await.is_none());
    }

    #[tokio::test]
    async fn slow_endpoint_is_cache_only_even_when_bmc_lock_is_held() {
        let target = Arc::new(bmc::Target::new(serde_json::from_value(serde_json::json!({
            "address":"10.0.0.1","username":"fixture","password":"fixture", "slow_drive_wear":true
        })).unwrap()).unwrap());
        let _guard = target.scrape_lock.lock().await;
        let app = App {
            targets: Arc::new(HashMap::from([("fixture".into(), target.clone())])),
            inflight: Arc::new(Semaphore::new(1)),
            slow_inflight: Arc::new(Semaphore::new(1)),
            slow_interval: Duration::from_secs(1800),
        };
        let response = tokio::time::timeout(
            Duration::from_millis(100),
            slow_metrics(
                State(app),
                Query(HashMap::from([("target".into(), "fixture".into())])),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(target.slow_due.lock().await.is_none());
    }
    #[tokio::test]
    async fn gpu_memory_endpoint_is_cache_only_and_expired_state_is_unavailable() {
        let t = Arc::new(bmc::Target::new(serde_json::from_value(serde_json::json!({
            "address":"10.0.0.1","username":"fixture","password":"fixture","gpu_memory_state":true
        })).unwrap()).unwrap());
        let _guard = t.scrape_lock.lock().await;
        let app = App {
            targets: Arc::new(HashMap::from([("fixture".into(), t.clone())])),
            inflight: Arc::new(Semaphore::new(1)),
            slow_inflight: Arc::new(Semaphore::new(1)),
            slow_interval: Duration::from_secs(1800),
        };
        let query = || Query(HashMap::from([("target".into(), "fixture".into())]));
        assert_eq!(
            gpu_memory_metrics(State(app.clone()), query())
                .await
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let snapshot = |observed_at| gpu_memory::Snapshot {
            observed_at,
            complete: true,
            state: vec![],
            inventory: vec![],
            ..Default::default()
        };
        *t.gpu_memory_snapshot.lock().await = Some(snapshot(metrics::epoch()));
        let response = tokio::time::timeout(
            Duration::from_millis(100),
            gpu_memory_metrics(State(app.clone()), query()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        *t.gpu_memory_snapshot.lock().await = Some(snapshot(metrics::epoch() - 601.0));
        assert_eq!(
            gpu_memory_metrics(State(app), query()).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn binding_check_is_exact_fail_closed_and_never_probes_bmc() {
        let target = bmc::Target::new(
            serde_json::from_value(serde_json::json!({
                "address":"10.0.0.1","username":"fixture","password":"fixture-only",
                "credential_ref":"rack-a","profile":"tyan_b8037"
            }))
            .unwrap(),
        )
        .unwrap();
        let app = App {
            targets: Arc::new(HashMap::from([("cpu-a".into(), Arc::new(target))])),
            inflight: Arc::new(Semaphore::new(1)),
            slow_inflight: Arc::new(Semaphore::new(1)),
            slow_interval: Duration::from_secs(1800),
        };
        let check = || BindingCheck {
            target: "cpu-a".into(),
            address: "10.0.0.1".into(),
            profile: "tyan_b8037".into(),
            credential_ref: "rack-a".into(),
            slow_drive_wear: false,
        };
        assert!(binding_check(State(app.clone()), Json(check())).await.0);
        let mut wrong = check();
        wrong.address = "10.0.0.2".into();
        assert!(!binding_check(State(app.clone()), Json(wrong)).await.0);
        let mut wrong = check();
        wrong.credential_ref = "rack-b".into();
        assert!(!binding_check(State(app.clone()), Json(wrong)).await.0);
        let mut wrong = check();
        wrong.profile = "asrockrack_1u10e".into();
        assert!(!binding_check(State(app.clone()), Json(wrong)).await.0);
        let mut wrong = check();
        wrong.target = "cpu-b".into();
        assert!(!binding_check(State(app), Json(wrong)).await.0);
    }

    #[test]
    fn max_inflight_env_defaults_and_enforces_bounds() {
        assert_eq!(parse_max_inflight(None).unwrap(), 4);
        assert_eq!(parse_max_inflight(Some("1")).unwrap(), 1);
        assert_eq!(parse_max_inflight(Some("12")).unwrap(), 12);
        assert_eq!(parse_max_inflight(Some("64")).unwrap(), 64);
        for invalid in ["", "0", "65", "-1", "abc"] {
            assert!(
                parse_max_inflight(Some(invalid)).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }

    #[test]
    fn gpu_memory_deadline_env_defaults_and_enforces_bounds() {
        assert_eq!(
            parse_gpu_memory_deadline(None, 300).unwrap(),
            Duration::from_secs(180)
        );
        assert_eq!(
            parse_gpu_memory_deadline(Some("30"), 300).unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(
            parse_gpu_memory_deadline(Some("240"), 300).unwrap(),
            Duration::from_secs(240)
        );
        for invalid in ["", "0", "29", "241", "abc"] {
            assert!(
                parse_gpu_memory_deadline(Some(invalid), 300).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }
}
