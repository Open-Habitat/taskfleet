#!/usr/bin/env bash
# Complete local release gate. Run only from the exact clean commit to release.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$repo_root"

require_command() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "local release validation prerequisite missing: $1" >&2
    exit 2
  }
}

for command in base64 cargo cargo-nextest cargo-deny gh git jq python3 rustc rustup shipshape tmux; do
  require_command "$command"
done

dist_bin="${DIST_BIN:-}"
if [[ -z "$dist_bin" ]]; then
  dist_bin="$(command -v dist || true)"
fi
[[ -n "$dist_bin" && -x "$dist_bin" ]] || {
  echo "local release validation prerequisite missing: cargo-dist 0.34.0 (set DIST_BIN to its dist executable)" >&2
  exit 2
}
[[ "$("$dist_bin" --version)" == "cargo-dist 0.34.0" ]] || {
  echo "local release validation requires cargo-dist 0.34.0: $dist_bin" >&2
  exit 2
}
rustup run stable cargo --version >/dev/null 2>&1 || {
  echo "local release validation prerequisite missing: stable Rust toolchain" >&2
  exit 2
}
# Pin every Rust/Cargo subprocess in this gate (including nested scripts and
# cargo subcommands) to rustup's current stable channel.
export RUSTUP_TOOLCHAIN=stable

validated_head="$(git rev-parse --verify HEAD)"
[[ "$validated_head" =~ ^[0-9a-f]{40}$ ]] || {
  echo "cannot resolve the release validation commit" >&2
  exit 2
}
test -z "$(git status --porcelain --untracked-files=all)" || {
  echo "local release validation requires a clean working tree" >&2
  exit 2
}

test_tmp=""
# A leaked test fixture may hold read-only directories (a Go module cache).
remove_test_tmp() {
  [[ -n "$test_tmp" && -d "$test_tmp" ]] || return 0
  chmod -R u+w "$test_tmp" 2>/dev/null || true
  rm -rf "$test_tmp"
}
trap remove_test_tmp EXIT

run() {
  printf '\n==> %s\n' "$*"
  "$@"
}

run ./scripts/shipshape-release.sh check-tool
run ./scripts/test-build-script-relocation.sh
run cargo fmt --all --check
run cargo clippy --locked --workspace --all-targets -- -D warnings
# Tests run under a private TMPDIR whose `.creating` is a read-only file. A
# test whose run state root resolves to the shared TMPDIR rather than its own
# tempdir would stage `.creating/pi-sessions/<id>` there and race every other
# test using the same fixed run id; the tripwire turns that rare collision
# into a deterministic failure on every gate run. Use the same physical
# spelling Git and tmux report and the state-root fixtures require. Keep it
# short because tests derive Unix socket paths from TMPDIR; if the physical
# caller path is too long, the tripwire lives under /tmp.
test_tmp_base="$(cd -- "${TMPDIR:-/tmp}" && pwd -P)"
(( ${#test_tmp_base} <= 24 )) || test_tmp_base="$(cd /tmp && pwd -P)"
test_tmp="$(mktemp -d "${test_tmp_base%/}/t.XXXXXX")"
: >"$test_tmp/.creating"
chmod 0400 "$test_tmp/.creating"
# Exercise the bump hook's Cargo test target with an operator trust default
# present. Check rather than update fixtures, so any leak fails the gate.
run env TMPDIR="$test_tmp" TASKFLEET_PI_TRUST_DEFAULT=no-approve \
  INSTA_UPDATE=no INSTA_FORCE_PASS=0 \
  cargo test --locked --release -p taskfleet --test envelope_snapshots
if [[ -z "${TASKFLEET_TEST_PREDECESSOR:-}" || -z "${TASKFLEET_TEST_PREDECESSOR_4:-}" ]]; then
  echo "note: 0.29.1 → 0.30 store qualification requires TASKFLEET_TEST_PREDECESSOR (published 0.28.1) and TASKFLEET_TEST_PREDECESSOR_4 (published 0.29.1)"
fi
run env TMPDIR="$test_tmp" cargo nextest run --locked --release --workspace
[[ -f "$test_tmp/.creating" && ! -L "$test_tmp/.creating" && ! -s "$test_tmp/.creating" ]] || {
  echo "a test replaced the shared \$TMPDIR/.creating tripwire; give it a private state root" >&2
  exit 1
}
run cargo test --locked --release --workspace --doc
printf '\n==> cargo doc --locked --workspace --no-deps\n'
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps
run cargo check --locked --workspace --all-targets
run cargo deny --locked check

run ./scripts/check-version-snapshots.sh
run ./scripts/check-canonical-identity.sh
run python3 ./scripts/validate-project-view.py
run ./scripts/test-project-view.sh
if find crates/taskfleet/tests/snapshots -name '*.snap.new' -print -quit | grep -q .; then
  echo "unreviewed insta snapshot changes remain (*.snap.new)" >&2
  exit 2
fi

run ./scripts/test-local-release-validation.sh
run ./scripts/test-shipshape-bump-hook.sh
run ./scripts/test-publish-crates.sh
run ./scripts/test-release-authorization.sh
run ./scripts/test-release-github-policy.sh
run ./scripts/test-distribution-topology.sh
run python3 ./scripts/test-macos-dist-isolation.py
run python3 ./scripts/release-workflow.py --check --dist "$dist_bin"
run ./scripts/test-shipshape-release.sh
run ./scripts/test-shipshape-release-current-protocol.sh
run ./scripts/verify-release-activation.sh
run ./scripts/publish-crates.sh package

run "$dist_bin" generate --check
dist_plan="$(mktemp "${TMPDIR:-/tmp}/taskfleet-dist-plan.XXXXXX.json")"
cleanup() {
  rm -f "$dist_plan"
  remove_test_tmp
}
trap cleanup EXIT
printf '\n==> %s plan --output-format=json\n' "$dist_bin"
"$dist_bin" plan --output-format=json >"$dist_plan"
run ./scripts/validate-distribution-topology.sh "$dist_plan"
run shipshape contract validate --json
shipshape audit --json | jq -e '[.data.gaps[] | select(.severity == "blocking")] | length == 0' >/dev/null || {
  echo "Shipshape reports blocking OSS readiness gaps" >&2
  exit 1
}

[[ "$(git rev-parse --verify HEAD)" == "$validated_head" ]] || {
  echo "HEAD changed during local release validation (expected $validated_head)" >&2
  exit 2
}
test -z "$(git status --porcelain --untracked-files=all)" || {
  echo "working tree changed during local release validation of $validated_head" >&2
  exit 2
}
printf '\nLocal release validation passed for %s\n' "$validated_head"
