#!/usr/bin/env bash
# Installs the repository's git hooks by COPYING them into .git/hooks from the current checkout.
#
# Hooks are deliberately not wired via `core.hooksPath` into the tracked tree: that would make
# `git checkout <someone's PR branch>` execute whatever hook files that branch contains. Run this
# only from a checkout you trust (e.g. main), and re-run it after the hooks change.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Undo the old setup that pointed git at the tracked hooks directory.
if [[ "$(git -C "$ROOT_DIR" config --get core.hooksPath || true)" == "scripts/git-hooks" ]]; then
  git -C "$ROOT_DIR" config --unset core.hooksPath
fi

HOOKS_DIR="$(git -C "$ROOT_DIR" rev-parse --git-path hooks)"
case "$HOOKS_DIR" in /*) ;; *) HOOKS_DIR="$ROOT_DIR/$HOOKS_DIR" ;; esac

mkdir -p "$HOOKS_DIR"
for hook in "$ROOT_DIR"/scripts/git-hooks/*; do
  name="$(basename "$hook")"
  install -m 0755 "$hook" "$HOOKS_DIR/$name"
  echo "installed $name -> $HOOKS_DIR/$name"
done
