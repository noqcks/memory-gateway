# Cloudflare Setup & Cost Guide (`memory-gateway`)

## 1. Local Configuration File (`memory-gateway.config.json`)

User-specific deployment settings live in a **gitignored** `memory-gateway.config.json` at the repo root so the repository stays generic and safe to open source:

```bash
cp memory-gateway.config.example.json memory-gateway.config.json
```

| Field | Default | Purpose |
| :--- | :--- | :--- |
| `gatewayUrl` | `https://memory-gateway.example.workers.dev` | Your deployed Worker URL (or custom domain URL), read by bootstrap scripts. |
| `customDomain` | `""` | Optional Cloudflare Worker Custom Domain (e.g. `memory.example.com`). Leave empty to deploy on `*.workers.dev` with zero DNS changes. |
| `alchemyProfile` | `"default"` | Named Alchemy profile (`bunx alchemy profile create <name>`) used automatically by `cd infra && bun run plan/deploy/destroy`. |
| `stateStore` | `"local"` | `"local"` (`Alchemy.localState()`, zero Secrets Store needed) or `"cloudflare"` (`Cloudflare.state()`). |
| `stackName` | `"MemoryGateway"` | Alchemy stack name. |
| `workerName` | `"memory-gateway"` | Cloudflare Worker script name. |
| `bucketName` | `"memory-gateway-store"` | Private Cloudflare R2 bucket name. |
| `stateWorkerName` | `"memory-gateway-state"` | Isolated Alchemy state Worker name (used only when `stateStore: "cloudflare"`). |
| `enableObservability` | `false` | Opt-in Container logs (`false` avoids requiring `Workers Observability` token permissions). |

Environment variables (`MEMORY_STATE_STORE`, `MEMORY_CUSTOM_DOMAIN`, `MEMORY_GATEWAY_URL`, `ALCHEMY_PROFILE`, `MEMORY_ENABLE_OBSERVABILITY`, etc.) override config-file values.

---

## 2. Cloudflare Resources Provisioned

1. **Cloudflare R2 Bucket** (`bucketName`): Strictly private (no `r2.dev` public URL, no public custom domain).
2. **Cloudflare Container Application** (`PersonalMemoryContainer`): Built from the root Chainguard multi-stage `Dockerfile` (`linux/amd64`, DuckDB `v2.0.1` SHA-256 verified, `--locked` `Cargo.lock` build, `instanceType: "basic"`, `maxInstances: 1`, scales to zero when idle).
3. **Cloudflare Durable Object Namespace** (`PersonalGatewayDO`): Single `"primary"` instance owning container lifecycle and TCP `:8080` proxying.
4. **Cloudflare Worker** (`workerName`): Routes HTTPS traffic to `PersonalGatewayDO` on `*.workers.dev` or your optional `customDomain`.

---

## 3. Least-Privilege Permissions

Keep **deploy-time** and **runtime** credentials strictly separated:

### A. Deploy-Time Cloudflare API Token (in your Alchemy profile)
- `Account > Account Settings: Read`
- `Account > Workers Scripts: Edit`
- `Account > Workers R2 Storage: Edit`
- `Account > Cloudchamber / Containers: Edit`
- *(Only if `stateStore: "cloudflare"`):* `Account > Secrets Store: Edit`
- *(Only if binding `customDomain` on an active Cloudflare Zone):* `Zone > Zone: Read`, `Zone > DNS: Edit`, `Zone > Workers Routes: Edit` scoped strictly to that zone.

### B. Runtime R2 S3 API Token (Container secret via `Config.Redacted`)
- `Object Read & Write` scoped **strictly to your single memory R2 bucket**.

### C. Per-Harness Gateway Bearer Tokens (SHA-256 hashes in `MEMORY_TOKENS_JSON`)
Mint separate 256-bit tokens per harness/environment (`antigravity-local`, `claude-local`, `claude-cloud`, `codex-local`, `memory-admin-sync`)—keep `sync:admin` off daily coding tokens.

---

## 4. Expected Cloudflare Cost

| Component | Pricing Basis | Light Use (≤25 awake hrs/mo) | Daily Use (8 hrs/day × 30d) |
| :--- | :--- | :--- | :--- |
| **Workers Paid Plan (required for Containers)** | Flat base (includes 10M reqs, 25 GiB-hr RAM, 375 vCPU-min, 200 GB-hr disk) | **\$5.00 / mo** | **\$5.00 / mo** |
| **1 × `basic` Container** (0.25 vCPU, 1 GiB RAM, 4 GB disk) | Scales to zero when idle | **\$0.00 overage** | **~\$2.15–\$2.65 overage** |
| **R2 Bucket** | Free tier: 10 GB-mo, 1M Class A, 10M Class B, \$0 egress | **\$0.00** | **\$0.00** |
| **Durable Object** | Included in Workers Paid base allowance for single-developer volume | **\$0.00** | **\$0.00** |
| **Total (Cloudflare)** | *(Excludes LLM subscriptions/API usage)* | **~\$5.00 / mo** | **~\$7.15–\$7.65 / mo** |

---

## 5. Deployment Sequence

1. Enable **Workers Paid** and **R2** in your target Cloudflare account.
2. Create an isolated Alchemy profile (`bunx alchemy profile create <name> && bunx alchemy profile edit --profile <name> --add Cloudflare`) and copy `memory-gateway.config.example.json` → `memory-gateway.config.json`.
3. Verify the Chainguard container build locally: `docker build --platform linux/amd64 -t memory-gateway:check .`
4. Run `./harness/scripts/connect-personal-memory.sh` (or `cd infra && bun run plan` then `bun run deploy`) with your `PERSONAL_CF_ACCOUNT_ID` and bucket-scoped R2 S3 credentials.
5. Once verified on `*.workers.dev`, optionally set `"customDomain": "memory.example.com"` in `memory-gateway.config.json` (after the domain’s zone is active in Cloudflare DNS) and re-run `cd infra && bun run deploy`.
