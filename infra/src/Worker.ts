/**
 * Edge Cloudflare Worker entrypoint for `memory-gateway`.
 *
 * Custom domain is optional and configured via `customDomain` in
 * `memory-gateway.config.json` (or `MEMORY_CUSTOM_DOMAIN`):
 * - Unset: deploys on `*.workers.dev` with zero DNS changes.
 * - Set (e.g. `memory.example.com`, once the zone is active in Cloudflare DNS):
 *   attaches a native Cloudflare Worker Custom Domain + edge TLS.
 */
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import { HttpServerRequest, HttpServerResponse } from "effect/http";

import { loadGatewayConfig } from "./config.ts";
import { PersonalGatewayDO } from "./GatewayDO.ts";

const cfg = loadGatewayConfig();

export default Cloudflare.Worker(
  "PersonalMemoryGatewayWorker",
  {
    name: cfg.workerName,
    main: import.meta.url,
    ...(cfg.customDomain ? { domain: cfg.customDomain } : {}),
  },
  Effect.gen(function* () {
    const gatewayNamespace = yield* PersonalGatewayDO;

    return {
      fetch: Effect.gen(function* () {
        const req = yield* HttpServerRequest.HttpServerRequest;
        // Resolve the DO stub at request time; the underlying namespace is
        // intentionally undefined during Alchemy plan-time binding discovery.
        const primary = gatewayNamespace.getByName("primary");
        return yield* primary.fetch(req);
      }).pipe(
        Effect.catch(() =>
          Effect.succeed(
            HttpServerResponse.text("gateway unavailable", { status: 502 }),
          ),
        ),
      ),
    };
  }),
);
