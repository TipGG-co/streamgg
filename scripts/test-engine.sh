#!/usr/bin/env bash
# The engine's tests as CI runs them on macOS. The integration tests record in real time, and a
# hosted Mac can stall for most of a second, so each may take three attempts: a stall passes the
# next time, a real fault fails all three. A retry shows as a warning on the run.
#
#   scripts/test-engine.sh                 every test
#   scripts/test-engine.sh native_media    only the integration tests named
set -euo pipefail
cd "$(dirname "$0")/.."

if [ $# -eq 0 ]; then
  cargo test -p streamgg-engine --lib
  cargo test -p streamgg-engine --doc
  for file in crates/streamgg-engine/tests/*.rs; do
    set -- "$@" "$(basename "$file" .rs)"
  done
fi

for name in "$@"; do
  cargo test -p streamgg-engine --test "$name" --no-run
  for attempt in 1 2 3; do
    if cargo test -p streamgg-engine --test "$name"; then continue 2; fi
    echo "::warning::$name failed on attempt $attempt of 3"
  done
  echo "$name failed three times" >&2
  exit 1
done
