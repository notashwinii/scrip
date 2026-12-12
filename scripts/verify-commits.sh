#!/usr/bin/env bash
set -euo pipefail

FORBIDDEN_REGEX='(co-authored-by:.*(\bai\b|bot|assistant|copilot)|generated (with|by) )'
CONVENTIONAL_REGEX='^(feat|fix|perf|refactor|test|docs|build|ci|chore|revert)(\([a-z0-9_-]+\))?!?: .{3,72}$'

check_text() {
  local label="$1"
  local content="$2"
  if printf '%s\n' "$content" | grep -Eiq "$FORBIDDEN_REGEX"; then
    echo "ERROR: $label contains forbidden AI/tool mention or attribution." >&2
    exit 1
  fi
}

if [[ -n "${PR_TITLE:-}" ]]; then
  check_text "PR title" "$PR_TITLE"
  if ! printf '%s\n' "$PR_TITLE" | grep -Eq "$CONVENTIONAL_REGEX"; then
    echo "ERROR: PR title must follow Conventional Commits: $PR_TITLE" >&2
    exit 1
  fi
fi

if [[ -n "${PR_BODY:-}" ]]; then
  check_text "PR body" "$PR_BODY"
fi

RANGE="${1:-HEAD~1..HEAD}"
if ! git rev-parse --verify HEAD~1 >/dev/null 2>&1; then
  RANGE="HEAD"
fi

for sha in $(git rev-list "$RANGE"); do
  msg="$(git log -n 1 --format=%B "$sha")"
  subj="$(git log -n 1 --format=%s "$sha")"
  check_text "Commit $sha" "$msg"
  if ! printf '%s\n' "$subj" | grep -Eq "$CONVENTIONAL_REGEX" \
     && ! printf '%s\n' "$subj" | grep -Eq '^(Merge |Revert ")'; then
    echo "ERROR: Commit $sha subject fails Conventional Commits: $subj" >&2
    exit 1
  fi
done

echo "Hygiene check passed."
