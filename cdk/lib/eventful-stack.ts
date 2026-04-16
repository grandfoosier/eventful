import * as cdk from "aws-cdk-lib";
import { Duration, RemovalPolicy } from "aws-cdk-lib";
import * as ec2 from "aws-cdk-lib/aws-ec2";
import * as ecr from "aws-cdk-lib/aws-ecr";
import * as ecs from "aws-cdk-lib/aws-ecs";
import * as ecsPatterns from "aws-cdk-lib/aws-ecs-patterns";
import * as iam from "aws-cdk-lib/aws-iam";
import * as logs from "aws-cdk-lib/aws-logs";
import * as cloudwatch from "aws-cdk-lib/aws-cloudwatch";
import * as cloudwatchActions from "aws-cdk-lib/aws-cloudwatch-actions";
import * as sns from "aws-cdk-lib/aws-sns";
import * as snsSubscriptions from "aws-cdk-lib/aws-sns-subscriptions";
import * as sqs from "aws-cdk-lib/aws-sqs";
import { Construct } from "constructs";

export interface EventfulStackProps extends cdk.StackProps {
  /** Email address to receive CloudWatch alarm notifications */
  alarmEmail?: string;
  /** Number of Fargate tasks to run initially */
  desiredCount?: number;
}

export class EventfulStack extends cdk.Stack {
  constructor(scope: Construct, id: string, props: EventfulStackProps = {}) {
    super(scope, id, props);

    // ── 1. ECR Repository ────────────────────────────────────────────────────
    // This is where your Docker image lives. Push to this before deploying.
    const repository = new ecr.Repository(this, "EventfulRepo", {
      repositoryName: "eventful",
      removalPolicy: RemovalPolicy.DESTROY, // safe for dev; use RETAIN in prod
      imageScanOnPush: true,                // free CVE scanning on every push
      lifecycleRules: [
        {
          maxImageCount: 10, // keep only the 10 most recent images
          description: "Keep last 10 images",
        },
      ],
    });

    // ── 2. SQS Queue + Dead-Letter Queue ─────────────────────────────────────
    const dlq = new sqs.Queue(this, "EventfulDLQ", {
      queueName: "eventful-dlq",
      retentionPeriod: Duration.days(14), // keep failed messages for 2 weeks
    });

    const queue = new sqs.Queue(this, "EventfulQueue", {
      queueName: "eventful-queue",
      visibilityTimeout: Duration.seconds(30), // must be >= your processing time
      deadLetterQueue: {
        queue: dlq,
        maxReceiveCount: 3, // move to DLQ after 3 failed attempts
      },
    });

    // ── 3. VPC ───────────────────────────────────────────────────────────────
    // 2 AZs, public + private subnets. ALB goes in public, Fargate in private.
    const vpc = new ec2.Vpc(this, "EventfulVpc", {
      maxAzs: 2,
      natGateways: 1, // 1 NAT GW is enough for dev; costs ~$32/month
    });

    // ── 4. ECS Cluster ───────────────────────────────────────────────────────
    const cluster = new ecs.Cluster(this, "EventfulCluster", {
      vpc,
      containerInsights: true, // enables per-task CPU/memory in CloudWatch
    });

    // ── 5. IAM Roles ─────────────────────────────────────────────────────────

    // Task execution role — used by ECS/Fargate to pull image + write logs.
    const executionRole = new iam.Role(this, "EventfulExecutionRole", {
      assumedBy: new iam.ServicePrincipal("ecs-tasks.amazonaws.com"),
      managedPolicies: [
        iam.ManagedPolicy.fromAwsManagedPolicyName(
          "service-role/AmazonECSTaskExecutionRolePolicy"
        ),
      ],
    });

    // Task role — used by your Rust binary at runtime.
    const taskRole = new iam.Role(this, "EventfulTaskRole", {
      assumedBy: new iam.ServicePrincipal("ecs-tasks.amazonaws.com"),
    });

    // Least-privilege SQS access — only actions your code actually calls.
    queue.grantConsumeMessages(taskRole);

    // Custom CloudWatch metrics (e.g. processing latency histograms).
    taskRole.addToPolicy(
      new iam.PolicyStatement({
        actions: ["cloudwatch:PutMetricData"],
        resources: ["*"], // CloudWatch metrics don't support resource-level scoping
      })
    );

    // ── 6. CloudWatch Log Group ──────────────────────────────────────────────
    const logGroup = new logs.LogGroup(this, "EventfulLogs", {
      logGroupName: "/ecs/eventful",
      retention: logs.RetentionDays.ONE_MONTH,
      removalPolicy: RemovalPolicy.DESTROY,
    });

    // ── 7. Fargate Task Definition ───────────────────────────────────────────
    const taskDefinition = new ecs.FargateTaskDefinition(
      this,
      "EventfulTaskDef",
      {
        taskRole,
        executionRole,
        cpu: 256,        // 0.25 vCPU — enough for a lean Rust service
        memoryLimitMiB: 512,
      }
    );

    taskDefinition.addContainer("eventful", {
      image: ecs.ContainerImage.fromEcrRepository(repository, "latest"),
      logging: ecs.LogDrivers.awsLogs({
        streamPrefix: "eventful",
        logGroup,
      }),
      environment: {
        // Non-secret config. Secrets go in AWS Secrets Manager and use secrets: {} below.
        RUST_LOG: "info",
        SQS_QUEUE_URL: queue.queueUrl,
        SQS_MAX_MESSAGES: "10",
        SQS_VISIBILITY_TIMEOUT_SECS: "30",
        SQS_WAIT_TIME_SECS: "20",
        SQS_CONCURRENCY_LIMIT: "10",
      },
      portMappings: [{ containerPort: 3000 }],
      healthCheck: {
        command: ["CMD-SHELL", "curl -f http://localhost:3000/healthz || exit 1"],
        interval: Duration.seconds(30),
        timeout: Duration.seconds(5),
        retries: 3,
        startPeriod: Duration.seconds(10),
      },
    });

    // ── 8. ALB + Fargate Service ─────────────────────────────────────────────
    // ApplicationLoadBalancedFargateService wires up the ALB, target group,
    // listener, security groups, and health checks in one construct.
    const fargateService = new ecsPatterns.ApplicationLoadBalancedFargateService(
      this,
      "EventfulService",
      {
        cluster,
        taskDefinition,
        desiredCount: props.desiredCount ?? 1,
        publicLoadBalancer: true,
        assignPublicIp: false, // tasks stay in private subnets
        listenerPort: 80,
        healthCheckGracePeriod: Duration.seconds(30),
      }
    );

    // Tighten health check on the target group.
    fargateService.targetGroup.configureHealthCheck({
      path: "/healthz",
      interval: Duration.seconds(30),
      healthyHttpCodes: "200",
    });

    // ── 9. Auto-scaling based on SQS queue depth ─────────────────────────────
    const scaling = fargateService.service.autoScaleTaskCount({
      minCapacity: 1,
      maxCapacity: 5,
    });

    scaling.scaleOnMetric("ScaleOnQueueDepth", {
      metric: queue.metricApproximateNumberOfMessagesVisible({
        period: Duration.minutes(1),
      }),
      scalingSteps: [
        { upper: 0, change: -1 },   // scale in when queue is empty
        { lower: 10, change: +1 },  // scale out when 10+ messages waiting
        { lower: 50, change: +2 },  // scale out faster at 50+ messages
      ],
      adjustmentType:
        cdk.aws_applicationautoscaling.AdjustmentType.CHANGE_IN_CAPACITY,
    });

    // ── 10. CloudWatch Alarms ─────────────────────────────────────────────────
    const alarmTopic = new sns.Topic(this, "EventfulAlarms", {
      displayName: "Eventful Alarm Notifications",
    });

    if (props.alarmEmail) {
      alarmTopic.addSubscription(
        new snsSubscriptions.EmailSubscription(props.alarmEmail)
      );
    }

    // DLQ depth > 0 means something is failing repeatedly.
    const dlqAlarm = new cloudwatch.Alarm(this, "DLQDepthAlarm", {
      alarmName: "eventful-dlq-depth",
      alarmDescription:
        "Messages in the DLQ — events are failing after 3 attempts",
      metric: dlq.metricApproximateNumberOfMessagesVisible({
        period: Duration.minutes(1),
      }),
      threshold: 0,
      comparisonOperator:
        cloudwatch.ComparisonOperator.GREATER_THAN_THRESHOLD,
      evaluationPeriods: 1,
      treatMissingData: cloudwatch.TreatMissingData.NOT_BREACHING,
    });
    dlqAlarm.addAlarmAction(new cloudwatchActions.SnsAction(alarmTopic));

    // Queue depth sustained high → service is falling behind.
    const queueDepthAlarm = new cloudwatch.Alarm(this, "QueueDepthAlarm", {
      alarmName: "eventful-queue-depth-high",
      alarmDescription: "Queue depth sustained > 100 for 5 minutes",
      metric: queue.metricApproximateNumberOfMessagesVisible({
        period: Duration.minutes(1),
      }),
      threshold: 100,
      comparisonOperator:
        cloudwatch.ComparisonOperator.GREATER_THAN_THRESHOLD,
      evaluationPeriods: 5,
      treatMissingData: cloudwatch.TreatMissingData.NOT_BREACHING,
    });
    queueDepthAlarm.addAlarmAction(new cloudwatchActions.SnsAction(alarmTopic));

    // ── 11. Outputs ───────────────────────────────────────────────────────────
    new cdk.CfnOutput(this, "LoadBalancerDNS", {
      value: fargateService.loadBalancer.loadBalancerDnsName,
      description: "ALB DNS — hit this to reach your service",
    });

    new cdk.CfnOutput(this, "EcrRepositoryUri", {
      value: repository.repositoryUri,
      description: "ECR URI — use this in your docker push / GitHub Actions",
    });

    new cdk.CfnOutput(this, "SqsQueueUrl", {
      value: queue.queueUrl,
      description: "SQS Queue URL — set as SQS_QUEUE_URL env var",
    });
  }
}