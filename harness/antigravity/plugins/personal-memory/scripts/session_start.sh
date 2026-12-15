#!/bin/sh
# Antigravity SessionStart hook for personal-memory.
# Strictly offline and credential-free: derives a canonical `project_id` from
# `git remote get-url origin` (normalized `owner--repo`, surviving renamed
# checkouts, worktrees, and cloud sandboxes), falling back to workspace folder
# basename or `global`. Emits strict protojson `injectSteps`.
set -eu

exec python3 -c '
import json, os, re, subprocess, sys

try:
    payload = json.load(sys.stdin)
except Exception:
    payload = {}

def normalize_slug(raw: str) -> str:
    s = raw.strip().lower()
    s = re.sub(r"[^a-z0-9_-]+", "-", s)
    s = re.sub(r"-{3,}", "--", s)
    s = s.strip("-_")
    # Enforce gateway validate_project_id: starts with [a-z0-9], max 64 chars
    s = re.sub(r"^[^a-z0-9]+", "", s)
    return s[:64].rstrip("-_") or "global"

def slug_from_git_remote(directory: str) -> str | None:
    try:
        res = subprocess.run(
            ["git", "-C", directory, "remote", "get-url", "origin"],
            capture_output=True,
            text=True,
            timeout=2,
        )
        if res.returncode != 0:
            return None
        url = res.stdout.strip()
        if not url:
            return None
        # Strip trailing .git and trailing slashes
        url = re.sub(r"/+$", "", url)
        url = re.sub(r"\.git$", "", url)
        # Handle SCP-style (git@github.com:owner/repo) and URL-style (https://host/owner/repo)
        if "://" in url:
            path_part = re.sub(r"^[a-z0-9+.-]+://[^/]+/", "", url, flags=re.I)
        elif ":" in url:
            path_part = url.split(":", 1)[1]
        else:
            path_part = url
        parts = [p for p in path_part.strip("/").split("/") if p]
        if not parts:
            return None
        return normalize_slug("--".join(parts))
    except Exception:
        return None

workspace_paths = payload.get("workspacePaths") or []
cwd = payload.get("cwd") or ""
target = workspace_paths[0] if workspace_paths else cwd

slug = "global"
source = "default"
if target and os.path.exists(target):
    remote_slug = slug_from_git_remote(target)
    if remote_slug:
        slug = remote_slug
        source = "git-origin"
    else:
        slug = normalize_slug(os.path.basename(os.path.normpath(target)))
        source = "dir-basename"
elif target:
    slug = normalize_slug(os.path.basename(os.path.normpath(target)))
    source = "dir-basename"

msg = (
    f"[personal-memory] Derived project_id=\"{slug}\" (from {source}). "
    "If the personal-memory MCP tools are available, load active project memory "
    "before substantive work via memory_query: (1) full active_notes for "
    f"project_id IN (\x27{slug}\x27, \x27global\x27), and (2) a lightweight cross-project "
    "topic index (SELECT project_id, topic, note_id FROM active_notes ORDER BY ts DESC LIMIT 100) "
    "to spot related multi-repo or umbrella notes. "
    "At task/PR completion, persist durable decisions with memory_save_note "
    "(passing supersedes_id when updating an existing topic)."
)

out = {
    "injectSteps": [
        {
            "systemMessage": {
                "systemMessage": msg
            }
        }
    ]
}
sys.stdout.write(json.dumps(out))
'
