# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo build                        # build
cargo run                          # start server (reads config.json)
cargo test                         # all tests
cargo test test_name -- --nocapture  # single test by name
cargo test --lib store::            # tests in a specific module
cargo test --test integration       # integration tests only
```

E2E tests require the server to be running (`cargo run`) in a separate terminal, then run `.\e2e_test.ps1`.

## Architecture

Eventful is an in-memory async event processing service built with Tokio and Axum. It models a bounded work queue with idempotency, retry backoff, and backpressure.

**Data flow:**

```
POST /events
  → IngestService (insert_if_absent + reserve_enqueue_if_needed)
  → mpsc channel (bounded, 429 on full)
  → dispatch_loop (Semaphore-limited worker spawning)
  → Handler (try_start_processing → simulate work → finish_processing)

Sweeper (periodic) → re-enqueues retry-ready and stale-queued events
```

**Layers:**

- `src/http/` — Axum routes and handlers; DTOs in `types.rs`
- `src/service/` — `IngestService` bridges HTTP and store; `dispatch_loop` owns the channel receiver and semaphore; `Handler` owns the processing lifecycle; `Sweeper` re-enqueues stranded events
- `src/store/memory.rs` — single authoritative `HashMap<String, EventRecord>` behind a `Mutex`; all state transitions happen here
- `src/domain/` — `Event`, `EventRecord`, `EventStatus` state machine (`Received → Processing → Completed | FailedRetry | Failed`)
- `src/telemetry/` — Prometheus metrics (`/metrics`) and `tracing`-based structured logging

**Key invariants:**

- **Idempotency** — `insert_if_absent` keyed on `event_id`; duplicate payloads detected via MD5 hash (→ 409)
- **Backpressure** — `try_send` on full channel returns `QueueFull` (→ 429); Sweeper recovers those events later
- **Bounded concurrency** — `Semaphore` caps simultaneous workers; `JoinSet` tracks them for graceful shutdown
- **Retry backoff** — `base_backoff_ms * 2^retries_used`, capped at 30 s; Sweeper detects `retry_time ≤ now`
- **Graceful shutdown** — `watch::channel` propagates the signal; dispatch loop drains up to `shutdown_timeout_ms` before aborting

## Configuration

Runtime knobs live in `config.json` (no rebuild needed):

| Key | Purpose |
|-----|---------|
| `worker_concurrency` | semaphore permits |
| `queue_capacity` | mpsc channel buffer |
| `base_backoff_ms` / `max_retries` | retry policy |
| `queue_stale_time_ms` | threshold for sweeper stale detection |
| `sweeper_interval_ms` | how often Sweeper runs |
| `shutdown_timeout_ms` | drain window before task abort |
| `address` / `trace_level` | server bind + log level |
