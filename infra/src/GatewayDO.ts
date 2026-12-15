/**
 * Thin Cloudflare Durable Object shim required by Cloudflare Containers.
 * Owns the single `PersonalMemoryContainer` lifecycle and proxies incoming HTTPS
 * requests directly to the Rust server listening on TCP port 8080.
 */
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import {
  HttpClientRequest,
  HttpServerRequest,
  HttpServerResponse,
} from "effect/http";

import { PersonalMemoryContainer } from "./MemoryContainer.ts";

export type ForwardableHttpMethod =
  | "GET"
  | "POST"
  | "PUT"
  | "DELETE"
  | "PATCH"
  | "HEAD"
  | "OPTIONS";

export interface ForwardableRequestInput {
  readonly method: string;
  readonly url: string;
  readonly headers: Readonly<Record<string, string | undefined>>;
}

const FORWARDED_HEADERS = [
  "authorization",
  "accept",
  "mcp-protocol-version",
  "mcp-session-id",
] as const;

/**
 * Builds the internal container HTTP request while strictly preserving
 * `Content-Type` across binary body attachment (Effect's `bodyUint8Array`
 * defaults to `application/octet-stream` if `contentType` is not passed).
 */
export function buildForwardedRequest(
  req: ForwardableRequestInput,
  body?: Uint8Array,
): HttpClientRequest.HttpClientRequest {
  const url = new URL(req.url, "http://container");
  let forwarded = HttpClientRequest.make(req.method as ForwardableHttpMethod)(
    `http://container${url.pathname}${url.search}`,
  );

  for (const headerName of FORWARDED_HEADERS) {
    const val = req.headers[headerName];
    if (typeof val === "string" && val.length > 0) {
      forwarded = HttpClientRequest.setHeader(forwarded, headerName, val);
    }
  }

  const contentType = req.headers["content-type"];
  if (body !== undefined) {
    forwarded = HttpClientRequest.bodyUint8Array(
      forwarded,
      body,
      typeof contentType === "string" && contentType.length > 0
        ? contentType
        : undefined,
    );
  } else if (typeof contentType === "string" && contentType.length > 0) {
    forwarded = HttpClientRequest.setHeader(
      forwarded,
      "content-type",
      contentType,
    );
  }

  return forwarded;
}

export class PersonalGatewayDO extends Cloudflare.DurableObject<PersonalGatewayDO>()(
  "PersonalGatewayDO",
  Effect.gen(function* () {
    const container = yield* PersonalMemoryContainer;

    return Effect.gen(function* () {
      const { fetch: containerFetch } = yield* container.getTcpPort(8080);

      return {
        fetch: Effect.gen(function* () {
          const req = yield* HttpServerRequest.HttpServerRequest;

          // Start the Rust memory-gateway container with outbound internet enabled
          // so it can talk to Cloudflare R2 over HTTPS (SigV4).
          yield* container.start({ enableInternet: true });

          const body =
            req.method !== "GET" && req.method !== "HEAD"
              ? new Uint8Array(yield* req.arrayBuffer)
              : undefined;

          const forwarded = buildForwardedRequest(
            {
              method: req.method,
              url: req.url,
              headers: req.headers,
            },
            body,
          );

          const resp = yield* containerFetch(forwarded);
          const respBytes = yield* resp.arrayBuffer;

          return HttpServerResponse.uint8Array(new Uint8Array(respBytes), {
            status: resp.status,
            headers: resp.headers,
          });
        }).pipe(
          Effect.catch(() =>
            Effect.succeed(
              HttpServerResponse.text("gateway upstream unavailable", {
                status: 502,
              }),
            ),
          ),
        ),
      };
    });
  }),
) {}
