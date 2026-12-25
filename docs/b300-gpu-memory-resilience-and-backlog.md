# B300 GPU Memory Resilience & Follow-up Optimization Backlog

## Background

On B300 fleets with `gpu_memory_state: true` enabled (e.g. Datazone 32-node B300 fleet running `v0.2.8` / `1a72187`), intermittent missing GPU metrics caused Prometheus/VictoriaMetrics `StaleNaN`:

1. `bmc::gpu_memory::collect` serialized 27–35 Redfish GETs per round over the shared global `inflight` semaphore (`4`) and per-BMC `scrape_lock` with a `4s` per-GET timeout and no retry on transient timeout/5xx/transport errors.
2. `metrics::gpu_details` returned early whenever `details.len() != expected`, dropping `redfish_gpu_online` for all 7 healthy GPUs when a single card (e.g. `GPU_4`) timed out.
3. Missing `details.get(id)` skipped that GPU's ECC/row-remap counters, and `main.rs` unconditionally overwrote `gpu_memory_snapshot` even on incomplete rounds while `redfish_group_success{group="gpu"}` silently remained `1` with no warning logs.

## Landed in v0.2.9 (PR #10)

- **Transient retry & relaxed timeout (`src/bmc/gpu_memory.rs`)**: per-GET timeout relaxed from `4s` to `8s` (round deadline `60s`, request cap `43`); automatic 1-time retry (`200ms` delay, releasing `scrape_lock` between attempts) on `Timeout`, `Transport`, and HTTP `5xx` within remaining deadline/quota. HTTP `403` never retries and immediately triggers backoff.
- **Per-GPU online independence (`src/metrics.rs`)**: `metrics::gpu_details` emits `redfish_gpu_online{gpu="GPU_x"}` for every observed card with valid `Status.State`, while emitting `redfish_gpu_online_count` and `redfish_gpu_memory_total_bytes` only when all `expected` GPUs are complete.
- **Incomplete round observability & snapshot protection (`src/bmc/gpu_memory.rs`, `src/gpu_memory.rs`, `src/bmc.rs`, `src/main.rs`)**: structured `tracing::warn!` on `!round.complete` with `target` and per-slot `missing_gpus`; `redfish_group_success{group="gpu"}=0` when the snapshot is missing, expired, or incomplete; `Snapshot::merge_incomplete` retains still-fresh (`< 600s`) per-GPU inventory without fabricating aggregate totals, renewing expiry, inheriting old ECC counters across GPU identity replacement, or hiding `gpu_memory_state_scrape_success=0`.
- **Configurable global inflight limit (`src/main.rs`, `README.md`)**: `REDFISH_EXPORTER_MAX_INFLIGHT` (`1..=64`, default `4`).

## Follow-up Optimization Backlog

### High Priority

1. **Configurable `gpu_memory` background admission concurrency & skip observability (`src/main.rs`)**
   - **Current state**: `admission` in `start_gpu_memory` is hardcoded to `Semaphore::new(2)` with a `10s` `acquire` timeout. Across 32 B300 targets staggered over `300s` (1 start every `9.375s`), two slow rounds (up to `60s` deadline each) can cause the third target to silently `continue` and skip an entire `300s` cycle without any `tracing::warn!`. Two consecutive skips exceed `MAX_AGE` (`600s`), causing `/gpu-memory-metrics` to return HTTP `503` and `/metrics` to lose GPU inventory.
   - **Recommended fix**: emit `tracing::warn!` whenever a round is skipped due to `admission` saturation; make background admission concurrency configurable (e.g. `REDFISH_EXPORTER_GPU_MEMORY_CONCURRENCY`, default `2`) and relax the `acquire` wait timeout to `20s–30s`.

2. **Avoid `gpu_memory` head-of-line blocking against active `/metrics` scrapes (`src/main.rs`, `src/bmc/gpu_memory.rs`)**
   - **Current state**: `/metrics` holds `target.scrape_lock` for the full baseline scrape (up to `140s`). When a `gpu_memory` round triggers on the same BMC during a baseline scrape, it holds one of the two global `admission` permits while blocked on `scrape_lock`, consuming its `60s` round deadline and delaying queued rounds for other B300 hosts.
   - **Recommended fix**: check whether `target.fast_lock` is currently held before acquiring `admission` / starting the round deadline, and back off briefly until the baseline scrape completes.

3. **Explicit TCP `connect_timeout` on the Redfish HTTP client (`src/bmc.rs`)**
   - **Current state**: `reqwest::Client::builder()` sets only `.timeout(15s)` without `.connect_timeout(...)`. Unreachable or packet-dropping BMCs hold global `inflight` permits for the full `8s` or `15s` request timeout during TCP connection establishment.
   - **Recommended fix**: configure `.connect_timeout(Duration::from_secs(3))` (or `4s`) so unreachable BMCs fail fast and free `inflight` slots promptly.

### Medium Priority

4. **Opportunistic `$expand=*($levels=1)` on `HGX_Baseboard_0/Processors` with safe fallback (`src/bmc/gpu_memory.rs`)**
   - **Current state**: `MEMORY` already uses `?$expand=*($levels=1)` with per-member fallback, whereas `PROCESSORS` always executes `1 + 8` sequential GETs.
   - **Recommended fix**: after verifying B300 BMC firmware behavior on an authorized canary, request `PROCESSORS?$expand=*($levels=1)` and validate expanded `Id` / fields with automatic fallback to per-GPU GETs when unexpanded, cutting up to 8 sequential GETs per round.

5. **Bounded 1-time retry for transient `5xx` / transport errors on baseline `/metrics` scrapes (`src/bmc.rs`)**
   - **Current state**: `Collection::fetch_group` fails a group immediately on a single transient `5xx` or transport error (e.g. `HGX_PlatformEnvironmentMetrics_0` or `Chassis/BMC_0/Power`).
   - **Recommended fix**: allow at most 1 bounded retry within `MAX_REQUESTS_PER_SCRAPE` for non-403 HTTP `5xx` and transport errors on baseline scrapes without retrying `403` or `4xx`.

6. **Self-observability metrics for `gpu_memory` scheduling & retries (`src/gpu_memory.rs`, `src/main.rs`)**
   - **Current state**: incomplete rounds log `tracing::warn!` and flip `redfish_group_success{group="gpu"}` to `0`, but Prometheus metrics do not expose round duration, retry count, or `admission` skips.
   - **Recommended fix**: expose lightweight metrics (e.g. `gpu_memory_state_round_duration_seconds`, retry/skip counters) to guide tuning of `REDFISH_EXPORTER_MAX_INFLIGHT` and admission concurrency.

### Low Priority

7. **Reduce baseline persistence lock hold time at larger fleet scale (`src/gpu_memory.rs`)**
   - **Current state**: every round with an accepted counter observation rewrites and double-`fsync`s the full JSON baseline file while holding the global `tracker` mutex (~1 write every `9s` for 32 B300s).
   - **Recommended fix**: acceptable at 32 nodes (tens of KiB), but if scaling to 100+ B300s or slower storage, consider decoupling disk `fsync` from read-only `floors()` access or batching flushes safely.
