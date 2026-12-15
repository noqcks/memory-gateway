/**
 * Thin Alchemy CLI launcher that reads `alchemyProfile` from the gitignored
 * `memory-gateway.config.json` (when neither `--profile` nor `ALCHEMY_PROFILE`
 * is explicitly passed) so no personal profile names live in `package.json`.
 */
import { spawnSync } from "node:child_process";
import path from "node:path";

import { loadGatewayConfig } from "../src/config.ts";

const args = process.argv.slice(2);
if (args.length === 0) {
  console.error("Usage: bun run scripts/alchemy-cli.ts <plan|deploy|destroy> [args...]");
  process.exit(1);
}

const hasProfileFlag = args.some((a) => a === "--profile" || a.startsWith("--profile="));
const cfg = loadGatewayConfig();
const finalArgs =
  !hasProfileFlag && cfg.alchemyProfile && cfg.alchemyProfile !== "default"
    ? [...args, "--profile", cfg.alchemyProfile]
    : args;

const alchemyBin = path.resolve(import.meta.dirname, "../node_modules/.bin/alchemy");
const res = spawnSync(alchemyBin, finalArgs, { stdio: "inherit" });
process.exit(res.status ?? 1);
