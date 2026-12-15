/**
 * Alchemy Infrastructure-as-Code stack for `memory-gateway`.
 *
 * Deployment settings (stack name, worker name, R2 bucket name, optional custom
 * domain, state mode, and Alchemy profile) are loaded from the gitignored
 * `memory-gateway.config.json` at the repo root (copy from
 * `memory-gateway.config.example.json`) with environment variable overrides.
 */
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";

import { loadGatewayConfig } from "./src/config.ts";
import { GATEWAY_R2_BUCKET_NAME } from "./src/MemoryContainer.ts";
import PersonalMemoryGatewayWorker from "./src/Worker.ts";

const cfg = loadGatewayConfig();
const useLocalState = cfg.stateStore === "local";
const pinnedAccountId = process.env.PERSONAL_CF_ACCOUNT_ID?.trim() || undefined;

const stateLayer = useLocalState
  ? Alchemy.localState()
  : Cloudflare.state({
      ...(pinnedAccountId ? { accountId: pinnedAccountId } : {}),
      workerName: cfg.stateWorkerName,
      observability: { enabled: false },
    });

export default Alchemy.Stack(
  cfg.stackName,
  {
    providers: Cloudflare.providers(),
    state: stateLayer,
  },
  Effect.gen(function* () {
    // Private R2 bucket storing immutable append-only Parquet files:
    //   events/project=<project_id>/dt=YYYY-MM-DD/<ts>_<ulid>.parquet
    //   notes/project=<project_id>/<ts>_<ulid>.parquet
    const bucket = yield* Cloudflare.R2.Bucket("PersonalMemoryBucket", {
      name: GATEWAY_R2_BUCKET_NAME,
    });

    const worker = yield* PersonalMemoryGatewayWorker;

    return {
      bucketName: bucket.bucketName,
      workerUrl: worker.url,
    };
  }),
);
