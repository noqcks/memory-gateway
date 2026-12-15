/**
 * Loads user-specific deployment settings from the gitignored root
 * `memory-gateway.config.json` file (copy from `memory-gateway.config.example.json`),
 * falling back to generic open-source defaults.
 *
 * Environment variables always override config-file values. Set
 * `MEMORY_GATEWAY_CONFIG=none` (used in tests) to ignore any local config file.
 */
import fs from "node:fs";
import path from "node:path";

export interface GatewayDeployConfig {
  readonly gatewayUrl: string;
  readonly customDomain: string | undefined;
  readonly alchemyProfile: string;
  readonly stateStore: "local" | "cloudflare";
  readonly stackName: string;
  readonly workerName: string;
  readonly bucketName: string;
  readonly stateWorkerName: string;
  readonly enableObservability: boolean;
}

interface RawConfigFile {
  gatewayUrl?: string;
  customDomain?: string;
  alchemyProfile?: string;
  stateStore?: string;
  stackName?: string;
  workerName?: string;
  bucketName?: string;
  stateWorkerName?: string;
  enableObservability?: boolean;
}

const DEFAULTS: GatewayDeployConfig = {
  gatewayUrl: "https://memory-gateway.example.workers.dev",
  customDomain: undefined,
  alchemyProfile: "default",
  stateStore: "local",
  stackName: "MemoryGateway",
  workerName: "memory-gateway",
  bucketName: "memory-gateway-store",
  stateWorkerName: "memory-gateway-state",
  enableObservability: false,
};

function readConfigFile(): RawConfigFile {
  const overridePath = process.env.MEMORY_GATEWAY_CONFIG?.trim();
  if (overridePath === "none") {
    return {};
  }
  const configPath = overridePath
    ? path.resolve(overridePath)
    : path.resolve(import.meta.dirname, "../..", "memory-gateway.config.json");

  if (!fs.existsSync(configPath)) {
    return {};
  }
  const parsed = JSON.parse(fs.readFileSync(configPath, "utf8")) as unknown;
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new Error(`Invalid JSON object in ${configPath}`);
  }
  return parsed as RawConfigFile;
}

function nonEmpty(val: string | undefined): string | undefined {
  const trimmed = val?.trim();
  return trimmed && trimmed.length > 0 ? trimmed : undefined;
}

export function loadGatewayConfig(): GatewayDeployConfig {
  const file = readConfigFile();

  // Explicit env var wins (including empty string to force workers.dev-only).
  const customDomain =
    process.env.MEMORY_CUSTOM_DOMAIN !== undefined
      ? nonEmpty(process.env.MEMORY_CUSTOM_DOMAIN)
      : nonEmpty(file.customDomain);

  const rawState =
    nonEmpty(process.env.MEMORY_STATE_STORE) ??
    nonEmpty(file.stateStore) ??
    DEFAULTS.stateStore;
  const stateStore: "local" | "cloudflare" =
    rawState === "cloudflare" ? "cloudflare" : "local";

  const enableObservability =
    process.env.MEMORY_ENABLE_OBSERVABILITY !== undefined
      ? process.env.MEMORY_ENABLE_OBSERVABILITY === "true"
      : Boolean(file.enableObservability ?? DEFAULTS.enableObservability);

  return {
    gatewayUrl:
      nonEmpty(process.env.MEMORY_GATEWAY_URL) ??
      nonEmpty(file.gatewayUrl) ??
      DEFAULTS.gatewayUrl,
    customDomain,
    alchemyProfile:
      nonEmpty(process.env.ALCHEMY_PROFILE) ??
      nonEmpty(file.alchemyProfile) ??
      DEFAULTS.alchemyProfile,
    stateStore,
    stackName:
      nonEmpty(process.env.MEMORY_STACK_NAME) ??
      nonEmpty(file.stackName) ??
      DEFAULTS.stackName,
    workerName:
      nonEmpty(process.env.MEMORY_WORKER_NAME) ??
      nonEmpty(file.workerName) ??
      DEFAULTS.workerName,
    bucketName:
      nonEmpty(process.env.MEMORY_BUCKET_NAME) ??
      nonEmpty(file.bucketName) ??
      DEFAULTS.bucketName,
    stateWorkerName:
      nonEmpty(process.env.MEMORY_STATE_WORKER_NAME) ??
      nonEmpty(file.stateWorkerName) ??
      DEFAULTS.stateWorkerName,
    enableObservability,
  };
}
