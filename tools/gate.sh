#!/usr/bin/env bash
# One named gate on the working tree, on Linux, with the cargo target outside the repo
# (AIRGAP_GATE_TARGET, default a folder per checkout in ~/airgap-gate-target):
# bash tools/gate.sh <gate>
# Gates: fmt, clippy, clippy-gpu, engine-test, engine-test-gpu, console-test, node-check,
# ui-test, directory, postgres-matrix, dependencies. ui-test needs Chromium or Google Chrome.
set -euo pipefail
cd "$(dirname "$0")/.."
# A non-login shell lacks rustup's PATH and would pick up an older system cargo.
export PATH="$HOME/.cargo/bin:$HOME/opt/node/bin:$PATH"
# Two checkouts that share a target can test each other's program.
target="${AIRGAP_GATE_TARGET:-$HOME/airgap-gate-target/$(pwd -P | sha256sum | cut -c 1-12)}"
echo "$(cargo --version); node $(node --version); $(python3 --version)"
case "${1:-}" in
  fmt)
    (cd engine && cargo fmt --check)
    (cd console && cargo fmt --check) ;;
  clippy)
    (cd engine && CARGO_TARGET_DIR="$target/engine" cargo clippy --offline --all-targets -- -D warnings)
    (cd console && CARGO_TARGET_DIR="$target/console" cargo clippy --offline --all-targets -- -D warnings) ;;
  clippy-gpu)
    cd engine && CARGO_TARGET_DIR="$target/engine-gpu" cargo clippy --offline --all-targets --features gpu -- -D warnings ;;
  engine-test)
    cd engine && CARGO_TARGET_DIR="$target/engine" cargo test --offline ;;
  engine-test-gpu)
    cd engine && CARGO_TARGET_DIR="$target/engine-gpu" cargo test --offline --features gpu ;;
  console-test)
    cd console && CARGO_TARGET_DIR="$target/console" cargo test --offline ;;
  postgres-matrix)
    : "${AIRGAP_TEST_POSTGRES_MATRIX:?Set AIRGAP_TEST_POSTGRES_MATRIX to the local PostgreSQL release matrix JSON}"
    cd console
    CARGO_TARGET_DIR="$target/console" cargo test --offline --bin airgap-console \
      sources::export::postgres::tests::matrix::postgres_release_matrix -- --ignored --exact --nocapture ;;
  directory)
    cd tools/airgap-directory
    export CARGO_TARGET_DIR="$target/directory"
    cargo fmt --check
    cargo clippy --offline --locked --all-targets -- -D warnings
    cargo test --offline --locked ;;
  dependencies)
    # Licenses follow the artifacts. Security and provenance checks still see
    # every locked platform dependency, including the inactive WASM graph.
    audit_manifest() {
      local manifest="$1" features="$2"
      shift 2
      local options=(--offline --locked --manifest-path "$manifest")
      if [[ -n "$features" ]]; then options+=(--features "$features"); fi
      cargo deny "${options[@]}" check advisories bans sources
      cargo deny "${options[@]}" "$@" check licenses
    }
    linux=(--target x86_64-unknown-linux-gnu --target x86_64-unknown-linux-musl)
    windows=(--target x86_64-pc-windows-msvc --target x86_64-pc-windows-gnu)
    audit_manifest console/Cargo.toml "" "${linux[@]}"
    audit_manifest engine/Cargo.toml "" "${linux[@]}"
    audit_manifest engine/Cargo.toml gpu --target x86_64-unknown-linux-gnu
    audit_manifest tools/airgap-directory/Cargo.toml "" "${linux[@]}" "${windows[@]}"
    audit_manifest tools/airgap-ntfs/Cargo.toml "" "${windows[@]}" ;;
  node-check)
    for f in console/assets/*.js console/ui-test/*.mjs; do node --check "$f"; echo "ok $f"; done
    node console/ui-test/docs-check.mjs ;;
  ui-test)
    # The page in headless Chromium, with the overview the console composes from its samples.
    command -v chromium >/dev/null 2>&1 || command -v chromium-browser >/dev/null 2>&1 || command -v google-chrome >/dev/null 2>&1 \
      || { echo "ui-test: Chromium is not installed (apt install chromium); the gate fails without it" >&2; exit 1; }
    # Node 20 has the WebSocket client the runner needs, but only behind this flag.
    node -e 'process.exit(typeof WebSocket === "undefined" ? 1 : 0)' || export NODE_OPTIONS="${NODE_OPTIONS:-} --experimental-websocket"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    (cd console && AIRGAP_UI_FIXTURE="$tmp/overview.json" AIRGAP_APPLICATION_UI="$tmp/application.json" AIRGAP_REPORTING_UI="$tmp/reporting.json" AIRGAP_START_UI="$tmp/start.json" \
      CARGO_TARGET_DIR="$target/console" cargo test --offline ui_fixture)
    for fixture in "$tmp/overview.json" "$tmp/application.json" "$tmp/reporting.json" "$tmp/start.json"; do
      [ -s "$fixture" ] || { echo "ui-test: the console wrote no fixture for $fixture" >&2; exit 1; }
    done
    # Exercise the guide examples locally as well as in both CI workflows.
    AIRGAP_UI_DOCS="${AIRGAP_UI_DOCS:-$tmp/guide}" \
      AIRGAP_PORTABLE_UI_BIN="$target/console/debug/airgap-console" AIRGAP_APPLICATION_UI="$tmp/application.json" AIRGAP_REPORTING_UI="$tmp/reporting.json" AIRGAP_START_UI="$tmp/start.json" \
      node console/ui-test/run.mjs "$tmp/overview.json" ;;
  *)
    echo "usage: tools/gate.sh fmt|clippy|clippy-gpu|engine-test|engine-test-gpu|console-test|node-check|ui-test|directory|postgres-matrix|dependencies" >&2
    exit 2 ;;
esac
