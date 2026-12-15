/**
 * Regression tests for `GatewayDO` request forwarding.
 *
 * Verifies that `buildForwardedRequest` preserves `Content-Type` on POST/JSON
 * requests (preventing Effect's `bodyUint8Array` default `application/octet-stream`
 * override that caused HTTP 415 from Axum's `Json<T>` extractor), forwards
 * required MCP/auth headers, and drops unrelated headers.
 */
import assert from "node:assert/strict";

import { buildForwardedRequest } from "../src/GatewayDO.ts";

const enc = new TextEncoder();

// 1. POST /v1/search with application/json and `{}` must preserve Content-Type
{
  const body = enc.encode("{}");
  const req = buildForwardedRequest(
    {
      method: "POST",
      url: "https://personal-memory-gateway.example.workers.dev/v1/search",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer synthetic-test-token",
        cookie: "should-not-be-forwarded=1",
      },
    },
    body,
  );

  assert.equal(req.method, "POST");
  assert.equal(req.url, "http://container/v1/search");
  assert.equal(
    req.headers["content-type"],
    "application/json",
    "POST JSON request must preserve Content-Type: application/json",
  );
  assert.equal(req.headers["authorization"], "Bearer synthetic-test-token");
  assert.equal(req.headers["cookie"], undefined);
  assert.equal(req.body._tag, "Uint8Array");
  if (req.body._tag === "Uint8Array") {
    assert.equal(req.body.contentType, "application/json");
    assert.deepEqual(req.body.body, body);
  }
}

// 2. POST /mcp with charset + Streamable HTTP MCP headers must preserve all of them
{
  const body = enc.encode('{"jsonrpc":"2.0","id":1,"method":"ping"}');
  const req = buildForwardedRequest(
    {
      method: "POST",
      url: "/mcp?trace=synthetic",
      headers: {
        "content-type": "application/json; charset=utf-8",
        accept: "application/json, text/event-stream",
        "mcp-protocol-version": "2025-03-26",
        "mcp-session-id": "synthetic-session-1",
      },
    },
    body,
  );

  assert.equal(req.url, "http://container/mcp?trace=synthetic");
  assert.equal(req.headers["content-type"], "application/json; charset=utf-8");
  assert.equal(req.headers["accept"], "application/json, text/event-stream");
  assert.equal(req.headers["mcp-protocol-version"], "2025-03-26");
  assert.equal(req.headers["mcp-session-id"], "synthetic-session-1");
}

// 3. GET /v1/sessions/test forwards auth with empty body
{
  const req = buildForwardedRequest({
    method: "GET",
    url: "/v1/sessions/test?limit=10",
    headers: {
      authorization: "Bearer synthetic-read-token",
    },
  });

  assert.equal(req.method, "GET");
  assert.equal(req.url, "http://container/v1/sessions/test?limit=10");
  assert.equal(req.headers["authorization"], "Bearer synthetic-read-token");
  assert.equal(req.body._tag, "Empty");
}

console.log("PASS: GatewayDO request forwarding preserves Content-Type and MCP/auth headers");
