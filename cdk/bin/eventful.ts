#!/usr/bin/env node
import * as cdk from "aws-cdk-lib";
import { EventfulStack } from "../lib/eventful-stack";

const app = new cdk.App();

new EventfulStack(app, "EventfulStack", {
  env: {
    account: process.env.CDK_DEFAULT_ACCOUNT,
    region: process.env.CDK_DEFAULT_REGION ?? "us-east-1",
  },
  // Uncomment to receive alarm emails:
  // alarmEmail: "you@example.com",
  desiredCount: 1,
});
