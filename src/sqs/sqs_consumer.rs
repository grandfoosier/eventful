// src/sqs_consumer.rs
//
// Drop this file into your src/ directory and wire it into main.rs.
// See the README for integration instructions.

use aws_sdk_sqs::{Client as SqsClient, Error as SqsError};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::{error, info, instrument, warn};

use crate::ingest::IngestService;

/// Configuration loaded from environment variables.
/// Set these in your ECS task definition (or .env for local dev).
pub struct SqsConsumerConfig {
    /// Full SQS queue URL, e.g.
    /// https://sqs.us-east-1.amazonaws.com/123456789/eventful-queue
    pub queue_url: String,

    /// Max messages to receive per poll (1–10).
    pub max_messages: i32,

    /// Seconds SQS hides a message after receipt.
    /// Must be longer than your worst-case processing time.
    pub visibility_timeout_secs: i32,

    /// Seconds to hold a long-poll connection open (0–20).
    pub wait_time_secs: i32,

    /// Max concurrent in-flight messages across all Tokio tasks.
    pub concurrency_limit: usize,
}

impl SqsConsumerConfig {
    /// Reads config from environment. Panics on startup if required vars
    /// are missing — better to crash early than silently do nothing.
    pub fn from_env() -> Self {
        Self {
            queue_url: std::env::var("SQS_QUEUE_URL")
                .expect("SQS_QUEUE_URL must be set"),
            max_messages: std::env::var("SQS_MAX_MESSAGES")
                .unwrap_or_else(|_| "10".into())
                .parse()
                .expect("SQS_MAX_MESSAGES must be an integer 1–10"),
            visibility_timeout_secs: std::env::var("SQS_VISIBILITY_TIMEOUT_SECS")
                .unwrap_or_else(|_| "30".into())
                .parse()
                .expect("SQS_VISIBILITY_TIMEOUT_SECS must be an integer"),
            wait_time_secs: std::env::var("SQS_WAIT_TIME_SECS")
                .unwrap_or_else(|_| "20".into())
                .parse()
                .expect("SQS_WAIT_TIME_SECS must be an integer 0–20"),
            concurrency_limit: std::env::var("SQS_CONCURRENCY_LIMIT")
                .unwrap_or_else(|_| "10".into())
                .parse()
                .expect("SQS_CONCURRENCY_LIMIT must be a positive integer"),
        }
    }
}

/// Runs forever, polling SQS and dispatching messages to `handler`.
///
/// Shutdown: when `shutdown` is cancelled (e.g. via a CancellationToken),
/// the loop exits cleanly after the current batch finishes.
///
/// # Example wiring in main.rs
/// ```rust
/// let sqs_config = aws_config::load_from_env().await;
/// let sqs_client = SqsClient::new(&sqs_config);
/// let consumer_cfg = SqsConsumerConfig::from_env();
///
/// let shutdown = CancellationToken::new();
/// let shutdown_clone = shutdown.clone();
///
/// tokio::spawn(async move {
///     run_consumer(sqs_client, consumer_cfg, shutdown_clone, |msg| async move {
///         // your existing event processing logic here
///         process_event(msg).await
///     })
///     .await;
/// });
/// ```
#[instrument(skip_all)]
pub async fn run_consumer<H, Fut>(
    client: SqsClient,
    config: SqsConsumerConfig,
    ingest: IngestService,
    shutdown: tokio_util::sync::CancellationToken,
    handler: H,
) where
    H: Fn(IngestService, String) -> Fut + Send + Sync + 'static + Clone,
    Fut: std::future::Future<Output = Result<(), anyhow::Error>> + Send + 'static,
{
    // Re-use your existing semaphore pattern for bounded concurrency.
    let semaphore = Arc::new(Semaphore::new(config.concurrency_limit));
    let client = Arc::new(client);

    info!(
        queue_url = %config.queue_url,
        concurrency_limit = config.concurrency_limit,
        "SQS consumer started"
    );

    loop {
        if shutdown.is_cancelled() {
            info!("SQS consumer shutdown signal received, draining...");
            // Wait for all in-flight permits to be returned (i.e. all tasks done).
            let _ = semaphore
                .acquire_many(config.concurrency_limit as u32)
                .await;
            info!("SQS consumer drained cleanly");
            return;
        }

        let messages = match poll_messages(&client, &config).await {
            Ok(msgs) => msgs,
            Err(e) => {
                error!(error = %e, "SQS ReceiveMessage failed; backing off 5s");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };

        if messages.is_empty() {
            // Long poll returned empty — normal when queue is idle.
            continue;
        }

        for message in messages {
            let body = match message.body() {
                Some(b) => b.to_string(),
                None => {
                    warn!(
                        message_id = ?message.message_id(),
                        "Received SQS message with no body; skipping"
                    );
                    continue;
                }
            };

            let receipt_handle = match message.receipt_handle() {
                Some(r) => r.to_string(),
                None => {
                    warn!("SQS message missing receipt handle; cannot delete");
                    continue;
                }
            };

            let permit = semaphore.clone().acquire_owned().await.unwrap();
            let client_clone = client.clone();
            let queue_url = config.queue_url.clone();
            let handler_clone = handler.clone();
            let ingest = ingest.clone();

            tokio::spawn(async move {
                let _permit = permit; // dropped when task finishes, freeing the slot

                match handler_clone(ingest, body).await {
                    Ok(()) => {
                        // Only delete after successful processing.
                        // On failure, visibility timeout expires and SQS redelivers.
                        if let Err(e) =
                            delete_message(&client_clone, &queue_url, &receipt_handle).await
                        {
                            error!(
                                error = %e,
                                receipt_handle = %receipt_handle,
                                "Failed to delete SQS message after successful processing"
                            );
                        }
                    }
                    Err(e) => {
                        // Leave the message alone — SQS will redeliver after
                        // visibility_timeout_secs. After maxReceiveCount failures,
                        // SQS moves it to the DLQ automatically.
                        warn!(
                            error = %e,
                            "Event processing failed; message will be redelivered by SQS"
                        );
                    }
                }
            });
        }
    }
}

async fn poll_messages(
    client: &SqsClient,
    config: &SqsConsumerConfig,
) -> Result<Vec<aws_sdk_sqs::types::Message>, SqsError> {
    let resp = client
        .receive_message()
        .queue_url(&config.queue_url)
        .max_number_of_messages(config.max_messages)
        .visibility_timeout(config.visibility_timeout_secs)
        .wait_time_seconds(config.wait_time_secs)
        .send()
        .await?;

    Ok(resp.messages.unwrap_or_default())
}

async fn delete_message(
    client: &SqsClient,
    queue_url: &str,
    receipt_handle: &str,
) -> Result<(), SqsError> {
    client
        .delete_message()
        .queue_url(queue_url)
        .receipt_handle(receipt_handle)
        .send()
        .await?;
    Ok(())
}
