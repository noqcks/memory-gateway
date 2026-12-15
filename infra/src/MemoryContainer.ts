/**
 * Alchemy Container declaration for the Rust `memory-gateway` server.
 *
 * Design notes:
 * - Uses `basic` instance type (0.25 vCPU, 1 GiB RAM, 4 GB disk) by default for
 *   cost-efficient single-developer DuckDB queries, with `maxInstances: 1` to
 *   respect DuckDB's single-writer cache lock.
 * - Injects runtime secrets strictly via Effect `Config.Redacted(...)` at deploy
 *   time; zero credentials are stored in source control.
 * - Requires `PERSONAL_CF_ACCOUNT_ID` explicitly so R2 endpoint targeting is
 *   never ambiguous across Cloudflare accounts.
 */
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";

import { loadGatewayConfig } from "./config.ts";

const cfg = loadGatewayConfig();

export const GATEWAY_R2_BUCKET_NAME = cfg.bucketName;

export class PersonalMemoryContainer extends Cloudflare.Container<PersonalMemoryContainer>()(
  "PersonalMemoryContainer",
  Effect.gen(function* () {
    const accountId = yield* Config.NonEmptyString("PERSONAL_CF_ACCOUNT_ID");
    const r2AccessKeyId = yield* Config.Redacted("R2_ACCESS_KEY_ID");
    const r2SecretAccessKey = yield* Config.Redacted("R2_SECRET_ACCESS_KEY");
    const memoryTokensJson = yield* Config.Redacted("MEMORY_TOKENS_JSON");

    return {
      // Builds the root Rust multi-stage Dockerfile (`linux/amd64` on deploy).
      context: `${import.meta.dirname}/../..`,
      dockerfile: "Dockerfile",
      maxInstances: 1,
      instanceType: "basic" as const,
      ...(cfg.enableObservability
        ? { observability: { logs: { enabled: true } } }
        : {}),
      env: {
        BIND_ADDR: "0.0.0.0:8080",
        DUCKDB_BIN: "/usr/local/bin/duckdb",
        CACHE_DB_PATH: "/var/cache/memory-gateway/cache.duckdb",
        MAX_BODY_BYTES: "2097152",
        QUERY_TIMEOUT_MS: "5000",
        MAX_QUERY_ROWS: "200",
        R2_ENDPOINT: `https://${accountId}.r2.cloudflarestorage.com`,
        R2_BUCKET: GATEWAY_R2_BUCKET_NAME,
        R2_REGION: "auto",
        R2_ACCESS_KEY_ID: r2AccessKeyId,
        R2_SECRET_ACCESS_KEY: r2SecretAccessKey,
        MEMORY_TOKENS_JSON: memoryTokensJson,
      },
    };
  }),
) {}
