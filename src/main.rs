use anyhow::Result;
use aws_sdk_sqs::Client as SqsClient;
use axum::serve;
use serde::Deserialize;
use serde_json;
use std::{fs, sync::Arc};
use tokio::{net::TcpListener, signal, sync::{mpsc, watch}};
use tokio_util::sync::CancellationToken;

use eventful::http::{handlers::HttpState, routes::build_router};
use eventful::service::{dispatch_loop, IngestResult, IngestService, sweeper::Sweeper};
use eventful::sqs::{run_consumer, SqsConsumerConfig};
use eventful::store::MemoryStore;
use eventful::telemetry::{logging::init_tracing, Telemetry};

#[derive(Debug, Deserialize)]
#[serde(default)]
struct Config {
    address: String,
    worker_concurrency: usize,
    base_backoff_ms: u64,
    max_retries: u32,
    queue_capacity: usize,
    queue_stale_time_ms: u64,
    burst_size: usize,
    sweeper_interval_ms: u64,
    shutdown_timeout_ms: u64,
    trace_level: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            address: "127.0.0.1:3000".to_string(),
            worker_concurrency: 8,
            base_backoff_ms: 100,
            max_retries: 5,
            queue_capacity: 1024,
            queue_stale_time_ms: 3000,
            burst_size: 128,
            sweeper_interval_ms: 1000,
            shutdown_timeout_ms: 10000,
            trace_level: "info".into(),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let content = fs::read_to_string("config.json")?;
    let config: Config = serde_json::from_str(&content)?;

    init_tracing(config.trace_level, false);
    let telemetry = Telemetry::new();
    let store = MemoryStore::new(
        config.base_backoff_ms, 
        config.max_retries,
        config.queue_stale_time_ms,
        config.burst_size
    );
    let (tx, rx) = mpsc::channel::<String>(config.queue_capacity);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Dispatch loop setup
    tracing::info!(%config.address, "starting background processing");
    tokio::spawn({
        let store = store.clone();
        let shutdown_rx = shutdown_rx.clone();
        let telemetry = telemetry.clone();
        async move { 
            dispatch_loop(
                store, 
                rx, 
                config.worker_concurrency, 
                config.shutdown_timeout_ms, 
                shutdown_rx,
                telemetry,
            ).await
        }
    });

    // Sweeper setup
    let ingest_service = IngestService::new(store.clone(), tx, shutdown_tx.clone(), telemetry.clone());
    let sweeper = Sweeper::new(
        store.clone(),
        ingest_service.clone(),
        config.sweeper_interval_ms,
    );

    tracing::info!(%config.address, "starting queue sweeper");
    tokio::spawn({
        let shutdown_rx = shutdown_rx.clone();
        async move { sweeper.run(shutdown_rx).await; }
    });

    // SQS consumer setup — only started when SQS_QUEUE_URL is set
    let sqs_shutdown = CancellationToken::new();
    if std::env::var("SQS_QUEUE_URL").is_ok() {
        let sqs_config = aws_config::load_from_env().await;
        let sqs_client = SqsClient::new(&sqs_config);
        let consumer_cfg = SqsConsumerConfig::from_env();
        let ingest_clone = ingest_service.clone();
        let shutdown_clone = sqs_shutdown.clone();

        tracing::info!(%config.address, "starting SQS consumer");
        tokio::spawn(async move {
            run_consumer(sqs_client, consumer_cfg, ingest_clone, shutdown_clone, |ingest, msg| async move {
                let event = serde_json::from_str::<eventful::domain::Event>(&msg)
                    .map_err(|e| anyhow::anyhow!("failed to parse SQS message as Event: {}", e))?;
                let (_, ingest_result) = ingest.ingest(event).await;
                match ingest_result {
                    IngestResult::Ok(_) => Ok(()),
                    IngestResult::StoreError(e) | IngestResult::QueueError(e) => Err(anyhow::anyhow!(e)),
                    IngestResult::QueueFull => Err(anyhow::anyhow!("queue is full")),
                }
            })
            .await;
        });
    } else {
        tracing::info!("SQS_QUEUE_URL not set, skipping SQS consumer");
    }

    // axum bind and serve
    let app_state = HttpState {
        ingest: ingest_service.clone(),
        store: ingest_service.store.clone(),
        telemetry: telemetry.clone(),
    };
    let router = build_router(Arc::new(app_state));
    let listener = TcpListener::bind(&config.address).await?;
    let mut shutdown_rx_server = shutdown_rx.clone();

    tracing::info!(%config.address, "starting http server");
    serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = ctrl_c_signal() => {
                    let _ = shutdown_tx.send(true);
                    sqs_shutdown.cancel();
                },
                _ = async { while !*shutdown_rx_server.borrow() {
                    if shutdown_rx_server.changed().await.is_err() { break; } // sender dropped
                }} => {
                    sqs_shutdown.cancel();
                }
            }
        })
    .await?;

    Ok(())
}

async fn ctrl_c_signal() {
    signal::ctrl_c()
        .await
        .expect("failed to install Ctrl+C handler");
    // Optional: Add logging or cleanup code here
    tracing::info!("Received Ctrl+C, starting graceful shutdown...");
}
