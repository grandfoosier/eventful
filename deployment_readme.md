# Eventful — AWS Deployment Guide

This document walks you through deploying Eventful on AWS using ECS Fargate, SQS,
CloudWatch, and CDK — following the 7-day plan. Everything that *can* be done ahead
of time is already in this repo; follow the steps below to wire it up to your account.

---

## Architecture

```
Internet
   │
   ▼
[ALB] ─────────────────────────── public subnets
   │
   ▼
[ECS Fargate Task]  ◄─── pulls image from ─── [ECR]
   │  (private subnets)
   ├── Axum HTTP server (port 3000)        ← handles ALB health checks + HTTP ingestion
   ├── SQS poll loop (Tokio task)          ← long-polls queue, dispatches to worker pool
   ├── Worker pool (bounded by Semaphore)  ← your existing concurrency logic
   └── /metrics endpoint (Prometheus)      ← scraped by CloudWatch agent or custom metric calls
         │
         ▼
    [CloudWatch Logs + Metrics]
         │
         ▼
    [SNS → Email alarms]

[SQS Queue] ──(failed × 3)──► [DLQ]
```

---

## Prerequisites

- AWS CLI installed and on your `$PATH` (`brew install awscli` / `apt install awscli`)
- Docker installed and running
- Node.js ≥ 18 (for CDK)
- Rust toolchain (stable)
- An AWS free-tier account

---

## Day 1 — AWS Account + IAM Setup

### 1.1 Create the account
Sign up at https://aws.amazon.com/free. Use a dedicated email address.
Enable MFA on the root account immediately (IAM → Security credentials).

### 1.2 Create a least-privilege IAM user for local dev

In the AWS Console → IAM → Users → Create user:
- Name: `eventful-dev`
- Attach these managed policies:
  - `AmazonECS_FullAccess`
  - `AmazonEC2ContainerRegistryFullAccess`
  - `AmazonSQSFullAccess`
  - `CloudWatchFullAccess`
  - `IAMFullAccess` (needed for CDK to create roles)
  - `AWSCloudFormationFullAccess` (needed for CDK)

Generate an access key for this user (Access key → CLI use case).

### 1.3 Configure the AWS CLI

```bash
aws configure
# AWS Access Key ID: <paste key>
# AWS Secret Access Key: <paste secret>
# Default region: us-east-1   (or your preferred region)
# Default output format: json
```

Verify it works:
```bash
aws sts get-caller-identity
# Should print your account ID and the eventful-dev user ARN
```

---

## Day 2 — Containerize and Push to ECR

### 2.1 Build your Docker image locally

The `Dockerfile` in the repo root uses a two-stage build:
- Stage 1: `rust:slim` — compiles the release binary
- Stage 2: `debian:bookworm-slim` — copies only the binary, runs as a non-root user

```bash
docker build -t eventful .
docker run --rm -p 3000:3000 eventful   # smoke test locally
curl http://localhost:3000/health        # should return 200
```

### 2.2 Create the ECR repository

```bash
aws ecr create-repository --repository-name eventful --region us-east-1
# Note the repositoryUri in the output, e.g.:
# 123456789012.dkr.ecr.us-east-1.amazonaws.com/eventful
```

### 2.3 Push the image

```bash
# Authenticate Docker to ECR (token valid for 12 hours)
aws ecr get-login-password --region us-east-1 \
  | docker login --username AWS --password-stdin \
    123456789012.dkr.ecr.us-east-1.amazonaws.com

# Tag and push
docker tag eventful:latest 123456789012.dkr.ecr.us-east-1.amazonaws.com/eventful:latest
docker push 123456789012.dkr.ecr.us-east-1.amazonaws.com/eventful:latest
```

Enable image scanning in the console: ECR → Repositories → eventful → Edit → enable
"Scan on push". Basic scanning is free.

---

## Day 3 — Deploy to ECS Fargate with CDK

### 3.1 Install CDK

```bash
npm install -g aws-cdk
```

### 3.2 Install CDK project dependencies

```bash
cd cdk
npm install
```

### 3.3 Bootstrap CDK (one-time per account/region)

CDK needs an S3 bucket and some IAM roles in your account to deploy stacks.

```bash
cdk bootstrap aws://YOUR_ACCOUNT_ID/us-east-1
```

### 3.4 Review the stack

```bash
cdk diff   # shows what will be created
```

Expected resources: VPC, 2 subnets, NAT gateway, ECR repo (already exists — CDK
will adopt it), ECS cluster, Fargate task def, ALB, SQS queue + DLQ, IAM roles,
CloudWatch log group, alarms, SNS topic.

### 3.5 Deploy

```bash
cdk deploy
# Type 'y' when prompted about IAM changes
```

Deployment takes 5–10 minutes (mostly waiting for the ALB to provision).

### 3.6 Smoke test

```bash
# CDK prints the ALB DNS as an output — copy it
curl http://YOUR-ALB-DNS.us-east-1.elb.amazonaws.com/healthz
# → 200 OK
```

---

## Day 4 — Add the SQS Consumer to Your Service

### 4.1 Add dependencies to Cargo.toml

Copy the contents of `Cargo.additions.toml` into the `[dependencies]` section of
your existing `Cargo.toml`.

### 4.2 Add the SQS consumer module

Copy `src/sqs_consumer.rs` into your project's `src/` directory.

Add this line to `src/main.rs` (or `src/lib.rs`):

```rust
mod sqs_consumer;
use sqs_consumer::{SqsConsumerConfig, run_consumer};
```

### 4.3 Wire it into your main function

Add this to your `main` (or wherever you spawn your Tokio runtime tasks):

```rust
// Load AWS config from the environment.
// On Fargate, credentials come from the task IAM role automatically.
// Locally, they come from ~/.aws/credentials.
let aws_cfg = aws_config::load_from_env().await;
let sqs_client = aws_sdk_sqs::Client::new(&aws_cfg);
let consumer_cfg = SqsConsumerConfig::from_env();

// Use your existing CancellationToken for graceful shutdown.
let shutdown_token = /* your existing token */;
let shutdown_clone = shutdown_token.clone();

tokio::spawn(async move {
    run_consumer(sqs_client, consumer_cfg, shutdown_clone, |body| async move {
        // ── Replace this with your actual event processing logic ──────────
        // `body` is the raw SQS message body string (typically JSON).
        // Parse it, validate it, run your existing handler, return Ok/Err.
        //
        // On Ok(()), sqs_consumer.rs will delete the message from SQS.
        // On Err(_), it leaves the message — SQS redelivers after the
        // visibility timeout, up to maxReceiveCount (3) times, then DLQ.
        tracing::info!(%body, "Received SQS event");
        Ok(())
    })
    .await;
});
```

### 4.4 Set the SQS_QUEUE_URL environment variable locally

```bash
export SQS_QUEUE_URL="https://sqs.us-east-1.amazonaws.com/123456789012/eventful-queue"
cargo run
```

For local testing without real AWS credentials, you can use
[LocalStack](https://localstack.cloud) or just skip to testing on Fargate directly.

### 4.5 Send a test message

```bash
aws sqs send-message \
  --queue-url $SQS_QUEUE_URL \
  --message-body '{"event_type": "test", "payload": "hello from CLI"}'
```

Watch your service logs — you should see the message body logged.

---

## Day 5 — Observability

The CDK stack already sets up:
- **CloudWatch Logs** — all `tracing::` output lands in `/ecs/eventful` automatically
  (via the `awslogs` log driver in the task definition)
- **DLQ depth alarm** — fires when any message reaches the DLQ
- **Queue depth alarm** — fires when 100+ messages sit unprocessed for 5 minutes
- **Container Insights** — per-task CPU and memory in CloudWatch

### 5.1 View logs

```bash
aws logs tail /ecs/eventful --follow
```

Or in the console: CloudWatch → Log groups → /ecs/eventful

### 5.2 Set up your alarm email (optional)

In `cdk/bin/eventful.ts`, uncomment and set:
```typescript
alarmEmail: "you@example.com",
```
Then `cdk deploy` again. You'll get a confirmation email from SNS — click the link.

### 5.3 Publishing custom metrics from Rust (optional)

If you want to publish your existing Prometheus histograms (e.g. processing latency)
as CloudWatch custom metrics, use the `aws-sdk-cloudwatch` crate:

```rust
use aws_sdk_cloudwatch::{Client as CwClient, types::{MetricDatum, StandardUnit}};

async fn publish_latency(client: &CwClient, duration_ms: f64) {
    client.put_metric_data()
        .namespace("Eventful")
        .metric_data(
            MetricDatum::builder()
                .metric_name("ProcessingLatencyMs")
                .value(duration_ms)
                .unit(StandardUnit::Milliseconds)
                .build()
        )
        .send()
        .await
        .ok(); // don't let metric publishing crash the main path
}
```

---

## Day 6 — Infrastructure as Code (You're already here)

The CDK stack in `cdk/` IS your IaC. The Day 6 exercise is to:

1. **Tear down the manually-created resources** (if you created any by clicking in the console)
2. **Prove the stack deploys from scratch:**
   ```bash
   cdk destroy   # tears down everything
   cdk deploy    # rebuilds from code
   ```
3. **Commit the CDK code** — this is what signals cloud maturity on your resume.

The stack is fully self-contained: VPC, networking, security groups, IAM, ECS,
SQS, CloudWatch, alarms — all reproducible with one command.

---

## Day 7 — GitHub Actions CI/CD

The workflow in `.github/workflows/deploy.yml` automates:
- `cargo build --release` and `cargo test` on every push
- Docker build and push to ECR (tagged with commit SHA + `latest`)
- `aws ecs update-service --force-new-deployment` to roll out the new image
- Waits for the deployment to stabilize before marking the run green

### 7.1 Add secrets to your GitHub repo

Settings → Secrets and variables → Actions → New repository secret:

| Secret name | Value |
|---|---|
| `AWS_ACCESS_KEY_ID` | From your `eventful-dev` IAM user |
| `AWS_SECRET_ACCESS_KEY` | From your `eventful-dev` IAM user |
| `AWS_ACCOUNT_ID` | Your 12-digit account number |
| `AWS_REGION` | `us-east-1` |

### 7.2 Update service/cluster names

In `.github/workflows/deploy.yml`, update `ECS_CLUSTER` and `ECS_SERVICE` to match
the actual names CDK created. Run this to find them:

```bash
aws ecs list-clusters
aws ecs list-services --cluster <cluster-name>
```

### 7.3 Push to main

```bash
git add .
git commit -m "Add AWS deployment: ECS Fargate, SQS consumer, CDK, CI/CD"
git push origin main
```

Watch the Actions tab in GitHub — the pipeline should go green in ~5 minutes.

---

## Cost Estimate

| Service | Free tier | Likely cost |
|---|---|---|
| ECR | 500 MB/month | $0 (your image is well under 500 MB) |
| ECS Fargate | 750 vCPU-hours/month | $0 at 1 task, light usage |
| SQS | 1M requests/month | $0 |
| CloudWatch Logs | 5 GB/month | $0 |
| ALB | 750 hours/month | $0 for the first year |
| NAT Gateway | Not in free tier | ~$1/day (**tear this down daily**) |

**Tear down each day to avoid NAT Gateway charges:**
```bash
cdk destroy
```

Realistic weekly spend: **$0–5**.

---

## Resume Bullet

> Deployed event-driven Rust service on AWS (ECS Fargate + SQS) with ALB ingress,
> at-least-once message delivery, DLQ-based failure handling, and CloudWatch
> observability; provisioned entire stack as code with AWS CDK.

---

## Interview Talking Points

**"How does your service handle failures?"**
SQS visibility timeout means in-flight messages reappear if processing crashes.
After 3 failures the message moves to the DLQ. A CloudWatch alarm fires on any
DLQ depth > 0. Inside the process, your Tokio semaphore bounds concurrency so one
slow event doesn't starve the rest.

**"How do you scale it?"**
Two tiers: inside the process, the semaphore caps concurrent Tokio tasks.
At the infrastructure level, ECS auto-scaling watches SQS queue depth and adds
Fargate tasks when messages back up. Scale-in happens when the queue drains.

**"How is it secured?"**
Fargate tasks have no public IP — they're in private subnets and only receive
traffic from the ALB's security group. The task IAM role has least-privilege SQS
permissions scoped to the specific queue ARN. No credentials are stored in the
container or environment — credentials come from the IAM role via the Fargate
metadata endpoint.

**"How do you deploy changes?"**
GitHub Actions builds the Rust binary, builds the Docker image tagged with the
commit SHA, pushes to ECR, and forces a new ECS deployment. ECS does a rolling
update — new tasks come up and pass health checks before old ones are drained.
