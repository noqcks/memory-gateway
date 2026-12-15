/**
 * Offline regression checks for Alchemy stack construction and config loading.
 *
 * Verifies:
 * 1. `loadGatewayConfig()` loads generic open-source defaults when no config
 *    file is present, reads `memory-gateway.config.json` overrides (such as
 *    `customDomain`, `alchemyProfile`, `workerName`, `bucketName`, `stackName`),
 *    and lets environment variables override config-file values.
 * 2. Evaluating the Alchemy stack with local state and placeholder config
 *    succeeds without throwing plan-time Durable Object runtime errors (such as
 *    eager `getByName(...)` during Worker binding discovery) and returns only
 *    real provisioned infra outputs (`bucketName` and `workerUrl`).
 *
 * Guardrails enforced by this test:
 * - Zero Cloudflare or external network calls (HttpClient fails closed).
 * - Zero access to `~/.alchemy` profiles or credentials (`ALCHEMY_HOME` + state
 *   isolated to an empty temporary directory, cleaned up on exit).
 */
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { buildStack } from "alchemy/Alchemist/Operations";
import { authRegistryLayer } from "alchemy/Alchemist/AuthRegistry";
import { AlchemyContext } from "alchemy/AlchemyContext";
import { ArtifactStore, createArtifactStore } from "alchemy/Artifacts";
import { CredentialsStoreLive } from "alchemy/Auth/Credentials";
import { ProfileStoreLive } from "alchemy/Auth/Profile";
import * as Interaction from "alchemy/Interaction";
import { PlatformServices } from "alchemy/Util/PlatformServices";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as HttpClient from "effect/http/HttpClient";
import * as Layer from "effect/Layer";

import { loadGatewayConfig } from "../src/config.ts";

const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), "memory-gateway-plan-test-"));
const emptyAlchemyHome = path.join(tempRoot, "alchemy-home");
const tempDotAlchemy = path.join(tempRoot, ".alchemy");
fs.mkdirSync(emptyAlchemyHome, { recursive: true });

const envKeys = [
  "ALCHEMY_HOME",
  "ALCHEMY_PROFILE",
  "MEMORY_GATEWAY_CONFIG",
  "MEMORY_GATEWAY_URL",
  "MEMORY_STATE_STORE",
  "MEMORY_CUSTOM_DOMAIN",
  "MEMORY_ENABLE_OBSERVABILITY",
  "MEMORY_STACK_NAME",
  "MEMORY_WORKER_NAME",
  "MEMORY_BUCKET_NAME",
  "MEMORY_STATE_WORKER_NAME",
  "PERSONAL_CF_ACCOUNT_ID",
  "R2_ACCESS_KEY_ID",
  "R2_SECRET_ACCESS_KEY",
  "MEMORY_TOKENS_JSON",
] as const;

const previousEnv: Record<string, string | undefined> = {};
for (const key of envKeys) {
  previousEnv[key] = process.env[key];
}

try {
  // 1. Verify config-file loading & env-var precedence with a temp config file
  const tempCfgPath = path.join(tempRoot, "custom.config.json");
  fs.writeFileSync(
    tempCfgPath,
    JSON.stringify({
      gatewayUrl: "https://memory.example.org",
      customDomain: "memory.example.org",
      alchemyProfile: "custom-profile",
      stateStore: "cloudflare",
      stackName: "CustomMemoryStack",
      workerName: "custom-memory-worker",
      bucketName: "custom-memory-bucket",
      stateWorkerName: "custom-memory-state",
      enableObservability: true,
    }),
  );

  for (const key of envKeys) delete process.env[key];
  process.env.MEMORY_GATEWAY_CONFIG = tempCfgPath;
  const fromFile = loadGatewayConfig();
  assert.equal(fromFile.gatewayUrl, "https://memory.example.org");
  assert.equal(fromFile.customDomain, "memory.example.org");
  assert.equal(fromFile.alchemyProfile, "custom-profile");
  assert.equal(fromFile.stateStore, "cloudflare");
  assert.equal(fromFile.stackName, "CustomMemoryStack");
  assert.equal(fromFile.workerName, "custom-memory-worker");
  assert.equal(fromFile.bucketName, "custom-memory-bucket");
  assert.equal(fromFile.stateWorkerName, "custom-memory-state");
  assert.equal(fromFile.enableObservability, true);

  // Explicit empty MEMORY_CUSTOM_DOMAIN overrides file customDomain back to workers.dev
  process.env.MEMORY_CUSTOM_DOMAIN = "";
  process.env.MEMORY_STATE_STORE = "local";
  const overridden = loadGatewayConfig();
  assert.equal(overridden.customDomain, undefined);
  assert.equal(overridden.stateStore, "local");

  // 2. Verify full Alchemy stack evaluation with generic defaults (no local config file)
  for (const key of envKeys) delete process.env[key];
  process.env.ALCHEMY_HOME = emptyAlchemyHome;
  process.env.MEMORY_GATEWAY_CONFIG = "none";
  process.env.MEMORY_STATE_STORE = "local";
  process.env.PERSONAL_CF_ACCOUNT_ID = "00000000000000000000000000000000";
  process.env.R2_ACCESS_KEY_ID = "placeholder-r2-access-key-id";
  process.env.R2_SECRET_ACCESS_KEY = "placeholder-r2-secret-access-key";
  process.env.MEMORY_TOKENS_JSON = "[]";

  const OfflineHttpClient = Layer.succeed(
    HttpClient.HttpClient,
    HttpClient.make((req) =>
      Effect.die(
        new Error(
          `Offline regression test blocked unexpected HTTP request: ${req.method} ${req.url}`,
        ),
      ),
    ),
  );

  const IsolatedAlchemyContext = Layer.succeed(AlchemyContext, {
    dotAlchemy: tempDotAlchemy,
    dev: false,
    adopt: false,
    updateStateStore: false,
  });

  const offlineRuntimeLayer = Layer.mergeAll(
    Layer.mergeAll(IsolatedAlchemyContext, ProfileStoreLive, CredentialsStoreLive).pipe(
      Layer.provideMerge(PlatformServices),
    ),
    OfflineHttpClient,
    ConfigProvider.layer(ConfigProvider.fromEnv()),
    Layer.succeed(ArtifactStore, createArtifactStore()),
    Interaction.layerNonInteractive(),
    authRegistryLayer,
  );

  const { default: MemoryGatewayStack } = await import("../alchemy.run.ts");

  const { stack } = await Effect.runPromise(
    buildStack(MemoryGatewayStack, { stage: "offline-plan-regression" }).pipe(
      Effect.provide(offlineRuntimeLayer),
      Effect.scoped,
    ),
  );

  assert.equal(stack.name, "MemoryGateway");
  assert.deepEqual(
    Object.keys(stack.output).sort(),
    ["bucketName", "workerUrl"],
    "Alchemy stack output should return only provisioned infra outputs",
  );

  const resourceKeys = Object.keys(stack.resources);
  const bucketKey = resourceKeys.find((k) => k.includes("PersonalMemoryBucket"));
  const workerKey = resourceKeys.find((k) => k.includes("PersonalMemoryGatewayWorker"));
  const containerKey = resourceKeys.find((k) => k.includes("PersonalMemoryContainer"));

  assert.ok(bucketKey, `Expected bucket in resources, got: ${resourceKeys.join(", ")}`);
  assert.ok(workerKey, `Expected worker in resources, got: ${resourceKeys.join(", ")}`);
  assert.ok(containerKey, `Expected container in resources, got: ${resourceKeys.join(", ")}`);

  const bucketResource = stack.resources[bucketKey] as { Props?: Record<string, unknown> };
  assert.equal(bucketResource.Props?.name, "memory-gateway-store");

  const workerResource = stack.resources[workerKey] as { Props?: Record<string, unknown> };
  assert.equal(workerResource.Props?.name, "memory-gateway");
  assert.equal(workerResource.Props?.domain, undefined);

  const containerResource = stack.resources[containerKey] as { Props?: Record<string, unknown> };
  assert.equal(containerResource.Props?.instanceType, "basic");
  assert.equal(containerResource.Props?.maxInstances, 1);
  assert.equal(containerResource.Props?.observability, undefined);

  // Verify the Durable Object namespace binding was registered on the Worker without throwing.
  const allBindings = Object.values(stack.bindings).flat();
  const bindingJson = JSON.stringify(allBindings);
  assert.ok(
    bindingJson.includes("PersonalGatewayDO") && bindingJson.includes("durable_object_namespace"),
    `Expected PersonalGatewayDO durable_object_namespace binding, got: ${bindingJson}`,
  );

  console.log(
    `PASS: offline config loader + MemoryGateway stack build verified (${resourceKeys.length} resources, infra-only outputs, zero HTTP calls)`,
  );
} finally {
  for (const key of envKeys) {
    const v = previousEnv[key];
    if (v === undefined) delete process.env[key];
    else process.env[key] = v;
  }
  fs.rmSync(tempRoot, { recursive: true, force: true });
}
