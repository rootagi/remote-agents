#!/usr/bin/env bash
set -euo pipefail

# Append a new version section to CHANGELOG.md (preserving all existing versions)
# or extract an existing version's section for GitHub Release notes.
#
# Usage:
#   ./scripts/append-changelog.sh <version> [YYYY-MM-DD]
#   ./scripts/append-changelog.sh --extract <version>

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CHANGELOG="${REPO_ROOT}/CHANGELOG.md"
REPO_URL="${REMOTE_AGENTS_REPO_URL:-https://github.com/rootagi/remote-agents}"

if [ $# -lt 1 ]; then
    echo "Usage: $0 [--extract] <version> [YYYY-MM-DD]" >&2
    exit 2
fi

EXTRACT_ONLY=0
if [ "$1" = "--extract" ]; then
    EXTRACT_ONLY=1
    shift
fi

RAW_VERSION="${1:?missing version (e.g. v0.2.0 or 0.2.0)}"
VERSION="${RAW_VERSION#v}"
TAG="v${VERSION}"
RELEASE_DATE="${2:-$(date -u +%Y-%m-%d)}"

python3 - "$CHANGELOG" "$VERSION" "$TAG" "$RELEASE_DATE" "$REPO_URL" "$EXTRACT_ONLY" <<'PY'
import os
import re
import subprocess
import sys

changelog_path, version, tag, release_date, repo_url, extract_only_str = sys.argv[1:]
extract_only = extract_only_str == "1"

if not os.path.exists(changelog_path):
    sys.stderr.write(f"error: {changelog_path} does not exist\n")
    sys.exit(1)

with open(changelog_path, "r", encoding="utf-8") as f:
    text = f.read()

section_re = re.compile(
    rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|^\[[^\]]+\]:|\Z)",
    re.MULTILINE | re.DOTALL,
)

if extract_only:
    m = section_re.search(text)
    if not m:
        sys.exit(1)
    sys.stdout.write(m.group(1).strip() + "\n")
    sys.exit(0)

# Idempotent: do nothing if version already recorded.
if section_re.search(text):
    sys.stderr.write(f"CHANGELOG.md already contains [{version}]; leaving unchanged.\n")
    sys.exit(0)

unreleased_re = re.compile(
    r"^(## \[Unreleased\]\n)(.*?)(?=^## \[|^\[[^\]]+\]:|\Z)",
    re.MULTILINE | re.DOTALL,
)
m_unrel = unreleased_re.search(text)
if not m_unrel:
    sys.stderr.write("error: could not find `## [Unreleased]` heading in CHANGELOG.md\n")
    sys.exit(1)

unrel_body = m_unrel.group(2).strip()

# Find previous released version heading in CHANGELOG.md (e.g. `## [0.1.0] - ...`)
prev_versions = re.findall(r"^## \[([^\]]+)\]", text[m_unrel.end():], re.MULTILINE)
prev_version = prev_versions[0] if prev_versions else None
prev_tag = f"v{prev_version}" if prev_version else None

def generate_from_git(prev_ref: str | None) -> str:
    rev_range = f"{prev_ref}..HEAD" if prev_ref else "HEAD"
    try:
        out = subprocess.check_output(
            ["git", "log", "--no-merges", "--pretty=format:%s (%h)", rev_range],
            text=True,
            stderr=subprocess.DEVNULL,
        )
    except subprocess.CalledProcessError:
        out = ""

    buckets = {
        "Added": [],
        "Fixed": [],
        "Changed": [],
        "Documentation": [],
        "Other": [],
    }
    for raw in out.splitlines():
        line = raw.strip()
        if not line or line.startswith("chore(changelog)") or line.startswith("chore(release)"):
            continue
        low = line.lower()
        if low.startswith("feat"):
            buckets["Added"].append(f"- {line}")
        elif low.startswith("fix"):
            buckets["Fixed"].append(f"- {line}")
        elif low.startswith(("refactor", "perf", "style", "build", "ci")):
            buckets["Changed"].append(f"- {line}")
        elif low.startswith("docs"):
            buckets["Documentation"].append(f"- {line}")
        else:
            buckets["Other"].append(f"- {line}")

    parts = []
    for heading, items in buckets.items():
        if items:
            parts.append(f"### {heading}\n" + "\n".join(items))
    if not parts:
        return "### Changed\n- Maintenance release."
    return "\n\n".join(parts)

new_body = unrel_body if unrel_body else generate_from_git(prev_tag)
new_section = f"## [Unreleased]\n\n## [{version}] - {release_date}\n\n{new_body}\n\n"

updated = text[: m_unrel.start()] + new_section + text[m_unrel.end() :]

# Update or insert comparison links at the bottom.
unrel_link_re = re.compile(r"^\[Unreleased\]: .*$", re.MULTILINE)
new_unrel_link = f"[Unreleased]: {repo_url}/compare/{tag}...HEAD"
if prev_tag:
    new_ver_link = f"[{version}]: {repo_url}/compare/{prev_tag}...{tag}"
else:
    new_ver_link = f"[{version}]: {repo_url}/releases/tag/{tag}"

if unrel_link_re.search(updated):
    updated = unrel_link_re.sub(f"{new_unrel_link}\n{new_ver_link}", updated, count=1)
else:
    updated = updated.rstrip() + f"\n\n{new_unrel_link}\n{new_ver_link}\n"

with open(changelog_path, "w", encoding="utf-8") as f:
    f.write(updated)

sys.stderr.write(f"Appended [{version}] - {release_date} to CHANGELOG.md.\n")
PY
