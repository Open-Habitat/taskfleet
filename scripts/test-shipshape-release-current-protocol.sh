#!/usr/bin/env bash
# Real-engine protocol gate for the current published Shipshape build admitted by
# scripts/shipshape-release.sh. The engine itself performs plan/cut/resume against
# a disposable bare origin; only external build/publish/network tools are stubbed.
# Public metadata and artifacts are read-only; no public ref is written and no registry is contacted.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
fixture_branch=main
branch_args=()
case "$#:${1:-}" in
  0:) ;;
  1:--named)
    fixture_branch=maintenance/fixture
    branch_args=(--branch "$fixture_branch")
    ;;
  *) echo "usage: $0 [--named]" >&2; exit 2 ;;
esac
fixture_ref="refs/heads/$fixture_branch"
expected_version="$(shipshape version --json | jq -er .data.version)"
expected_commit="$(shipshape version --json | jq -er .data.commit)"
# The nested isolated Cargo target can grow beyond a small tmpfs. Default to
# disk-backed scratch; an explicit TMPDIR still controls placement.
fixture_parent="${TMPDIR:-/var/tmp}"
tmp="$(mktemp -d "$fixture_parent/shipshape-current-protocol.XXXXXX")"
cleanup() {
  status=$?
  if [[ "$status" -ne 0 && "${KEEP_FAILED_FIXTURE:-0}" == 1 ]]; then
    failed="$fixture_parent/shipshape-current-protocol-failed"
    rm -rf "$failed"
    mv "$tmp" "$failed"
    echo "failed protocol fixture preserved at $failed" >&2
  else
    rm -rf "$tmp"
  fi
}
trap cleanup EXIT
mkdir -p "$tmp/bin" "$tmp/home" "$tmp/cargo"
# Capture the canonical published metadata and artifact before isolating network.
formula_json="$(gh api repos/jarimustonen/homebrew-shipshape/contents/Formula/shipshape.rb)"
release_json="$(gh api "repos/jarimustonen/ossctl/releases/tags/v$expected_version")"
tag_json="$(gh api "repos/jarimustonen/ossctl/git/ref/tags/v$expected_version")"
tag_oid="$(jq -r .object.sha <<<"$tag_json")"
commit_json="$(gh api "repos/jarimustonen/ossctl/git/tags/$tag_oid")"
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) platform=x86_64-unknown-linux-musl ;;
  Linux:aarch64|Linux:arm64) platform=aarch64-unknown-linux-musl ;;
  Darwin:arm64) platform=aarch64-apple-darwin ;;
  *) echo "no published Shipshape artifact for this platform" >&2; exit 1 ;;
esac
archive="shipshape-$platform.tar.xz"
gh release download "v$expected_version" -R jarimustonen/ossctl --pattern "$archive" -D "$tmp"


real_git="$(command -v git)"
real_shipshape="$(command -v shipshape)"
version_json="$($real_shipshape version --json)"
jq -e --arg version "$expected_version" --arg commit "$expected_commit" '
  .schema_version == 1 and .data.schema_version == 1 and
  .data.version == $version and .data.commit == $commit
' <<<"$version_json" >/dev/null || {
  echo "test requires the current shipshape commit $expected_commit" >&2
  exit 1
}

test -z "$(git -C "$repo_root" status --porcelain)" || {
  echo "real shipshape protocol test requires a clean source tree" >&2
  exit 1
}

for tool in bash jq sed awk grep mktemp rm mkdir chmod mv dirname pwd sleep tar base64 uname shasum cmp cp xz; do
  tool_path="$(command -v "$tool")" || { echo "test prerequisite missing: $tool" >&2; exit 1; }
  ln -s "$tool_path" "$tmp/bin/$tool"
done
# Never put rustup proxies in the isolated PATH: with an isolated HOME they can
# select/update a global toolchain. Pin this test to the already-installed stable
# toolchain's real binaries instead.
toolchain_bin="$(dirname "$(rustup which --toolchain stable cargo)")"
for tool in cargo rustc rustdoc; do
  test -x "$toolchain_bin/$tool" || { echo "active toolchain is missing $tool" >&2; exit 1; }
  ln -s "$toolchain_bin/$tool" "$tmp/bin/$tool"
done
# The bump hook resolves stable Cargo itself to avoid ambient offload wrappers.
# Support that read-only lookup without giving the fixture a real rustup proxy.
cat >"$tmp/bin/rustup" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == 'which --toolchain stable cargo' ]] || {
  echo "rustup fixture: unexpected arguments: $*" >&2
  exit 96
}
printf '%s\n' "$FIXTURE_STABLE_CARGO"
STUB
chmod +x "$tmp/bin/rustup"
ln -s "$real_shipshape" "$tmp/bin/shipshape"
cat >"$tmp/bin/dist" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$DIST_STUB_LOG"
case "$*" in
  --version) printf '%s\n' 'cargo-dist 0.34.0' ;;
  'plan --output-format=json') printf '%s\n' '{"releases":[]}' ;;
  build) mkdir -p target/distrib ;;
  *) echo "dist fixture: unexpected arguments: $*" >&2; exit 96 ;;
esac
STUB
chmod +x "$tmp/bin/dist"

cat >"$tmp/bin/git" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$GIT_STUB_LOG"
case "$*" in
  "remote get-url origin"|"remote get-url --push --all origin")
    printf '%s\n' 'git@github.com:Open-Habitat/taskfleet.git'
    ;;
  "ls-remote --refs -- git@github.com:Open-Habitat/taskfleet.git "*)
    exec "$REAL_GIT" ls-remote --refs -- "$FIXTURE_ORIGIN" "${@:5}"
    ;;
  "ls-remote -- git@github.com:Open-Habitat/taskfleet.git "*)
    exec "$REAL_GIT" ls-remote -- "$FIXTURE_ORIGIN" "${@:4}"
    ;;
  "push origin refs/tags/v"*|"push --no-follow-tags origin refs/tags/v"*)
    printf '%s\n' "$*" >>"$TAG_PUSH_LOG"
    if [[ "${ALLOW_TAG_PUSH:-0}" == 1 ]]; then
      expected_push="push origin refs/tags/$EXPECTED_TAG:refs/tags/$EXPECTED_TAG"
      if [[ "$FIXTURE_BRANCH_REF" != refs/heads/main ]]; then
        expected_push="push --no-follow-tags origin refs/tags/$EXPECTED_TAG:refs/tags/$EXPECTED_TAG"
      fi
      [[ "$*" == "$expected_push" ]] || {
        echo "refusing unexpected fixture tag push: $*" >&2
        exit 97
      }
      actual_origin="$($REAL_GIT remote get-url origin)"
      [[ "$actual_origin" == "$FIXTURE_ORIGIN" ]] || {
        echo "refusing tag push to non-fixture origin: $actual_origin" >&2
        exit 97
      }
      [[ "$($REAL_GIT rev-parse --verify "refs/tags/$EXPECTED_TAG^{commit}")" == "$EXPECTED_BUMP_COMMIT" ]] || {
        echo "refusing fixture tag push whose target is not the bump commit" >&2
        exit 97
      }
      exec "$REAL_GIT" "$@"
    fi
    # Exercise Git's actual hook decision with the engine's exact argv. A
    # future --no-verify must push into the local origin and fail this test,
    # rather than being hidden by a stub that invokes the hook manually.
    set +e
    "$REAL_GIT" "$@"
    push_status=$?
    set -e
    push_ref="${!#}"
    if [[ "$push_status" -eq 0 || -n "$("$REAL_GIT" ls-remote --tags origin "${push_ref#*:}")" ]]; then
      echo "fixture engine bypassed the pre-push hold" >&2
      exit 97
    fi
    marker="$SHIPSHAPE_PRETAG_MARKER"
    test -s "$marker" || { echo "fixture engine push did not invoke hook" >&2; exit 97; }
    # The fixture's real remote is a local bare repo. Only the recorded
    # coordinate is normalized so the production wrapper can inspect it.
    [[ "$(sed -n '1p' "$marker")" == origin && "$(sed -n '2p' "$marker")" == "$FIXTURE_ORIGIN" ]] || exit 97
    sed '2c\git@github.com:Open-Habitat/taskfleet.git' "$marker" >"$marker.normalized"
    mv "$marker.normalized" "$marker"
    exit 1
    ;;
  "push origin HEAD:$FIXTURE_BRANCH_REF"|push\ */probe.git\ refs/tags/v0.0.0-shipshape-pretag-probe)
    exec "$REAL_GIT" "$@"
    ;;
  push\ *)
    echo "git protocol stub: unexpected push form: $*" >&2
    exit 97
    ;;
  *) exec "$REAL_GIT" "$@" ;;
esac
STUB
chmod +x "$tmp/bin/git"

cat >"$tmp/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"$GH_STUB_LOG"
if [[ "$*" == 'api repos/jarimustonen/homebrew-shipshape/contents/Formula/shipshape.rb' ]]; then
  printf '%s\n' "$FORMULA_JSON"
  exit 0
fi
if [[ "$*" == "api repos/jarimustonen/ossctl/releases/tags/v$EXPECTED_VERSION" ]]; then printf '%s\n' "$RELEASE_JSON"; exit 0; fi
if [[ "$*" == "api repos/jarimustonen/ossctl/git/ref/tags/v$EXPECTED_VERSION" ]]; then printf '%s\n' "$TAG_JSON"; exit 0; fi
if [[ "$*" == "api repos/jarimustonen/ossctl/git/tags/$TAG_OID" ]]; then printf '%s\n' "$COMMIT_JSON"; exit 0; fi
if [[ "$1" == release && "$2" == download ]]; then cp "$FIXTURE_ARCHIVE" "${!#}/$ARCHIVE_NAME"; exit 0; fi
if [[ "$*" == '--version' ]]; then
  printf '%s\n' 'gh version 2.79.0 (fixture)'
  exit 0
fi
if [[ "$*" == 'repo view Open-Habitat/taskfleet --json nameWithOwner -q .nameWithOwner' ]]; then
  printf '%s\n' Open-Habitat/taskfleet
  exit 0
fi
if [[ "$*" == run\ list* ]]; then
  if [[ "${GH_MODE:-pretag}" == pretag ]]; then
    echo reached-exact-sha-ci-gate >&2
    exit 42
  fi
  case "$*" in
    "run list --workflow release.yml --branch $EXPECTED_TAG --event push --json databaseId,status,conclusion,headBranch,headSha,url --limit 20"|\
    "run list --workflow publish-crates.yml --branch $EXPECTED_TAG --event push --json databaseId,status,conclusion,headBranch,headSha,url --limit 20") ;;
    *) echo "gh protocol stub: unexpected delegated run list: $*" >&2; exit 98 ;;
  esac
  remote_sha="$($REAL_GIT --git-dir="$FIXTURE_ORIGIN" rev-parse "refs/tags/$EXPECTED_TAG^{commit}")"
  [[ "$remote_sha" == "$EXPECTED_BUMP_COMMIT" ]] || {
    echo "gh protocol stub: fixture remote tag does not resolve to expected bump commit" >&2
    exit 98
  }
  jq -n --arg branch "$EXPECTED_TAG" --arg sha "$EXPECTED_BUMP_COMMIT" \
    '[{databaseId:9001,status:"completed",conclusion:"failure",headBranch:$branch,headSha:$sha,url:"https://example.invalid/actions/9001"}]'
  exit 0
fi
if [[ "$*" == 'run view 9001 --json status,conclusion,url,jobs' && "${GH_MODE:-pretag}" != pretag ]]; then
  printf '%s\n' '{"status":"completed","conclusion":"failure","url":"https://example.invalid/actions/9001","jobs":[{"name":"fixture delegated publish","status":"completed","conclusion":"failure"}]}'
  exit 0
fi
echo "gh protocol stub: unexpected arguments: $*" >&2
exit 98
STUB
chmod +x "$tmp/bin/gh"

git init --bare -q "$tmp/origin.git"
git --git-dir="$tmp/origin.git" symbolic-ref HEAD refs/heads/main
git -C "$repo_root" push -q "$tmp/origin.git" HEAD:refs/heads/main
git clone -q --branch main "$tmp/origin.git" "$tmp/repo"
git -C "$tmp/repo" config user.name protocol-test
git -C "$tmp/repo" config user.email protocol-test@example.invalid
# Canonical activation is simulated only inside the disposable fixture; no
# public tag or registry is reachable.
jq '.activation = "ready" | .repository = "Open-Habitat/taskfleet"' \
  "$tmp/repo/release/taskfleet-release.json" >"$tmp/topology.json"
mv "$tmp/topology.json" "$tmp/repo/release/taskfleet-release.json"
jq '.activation = "ready" | .source_repository.current = "Open-Habitat/taskfleet" |
  .cargo_dist.trigger = "tag-push" | .cargo_dist.pr_run_mode = "skip" |
  .cargo_dist.tap_secret_state = "active-proven-r10" |
  .cargo_dist.activation_gate = "scripts/verify-release-tag-authorization.sh" |
  .cargo_dist.authorization = "wrapper-ref-exact-tag-main-local-validation"' \
  "$tmp/repo/release/taskfleet-distribution.json" >"$tmp/distribution.json"
mv "$tmp/distribution.json" "$tmp/repo/release/taskfleet-distribution.json"
sed -i.bak 's/^dispatch-releases = true$/dispatch-releases = false/' "$tmp/repo/dist-workspace.toml"
rm "$tmp/repo/dist-workspace.toml.bak"
# Own the simulated next release's input inside the fixture. Production HEAD may
# legitimately have an empty Unreleased section immediately after finalization.
cat >"$tmp/repo/CHANGELOG.md" <<'CHANGELOG'
# Changelog

<!-- oss-changelog:unreleased-start -->
## [Unreleased]

### Fixed

- Exercise the isolated Shipshape held-tag protocol.
<!-- oss-changelog:unreleased-end -->
CHANGELOG
cat >"$tmp/repo/scripts/validate-local-release.sh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$(git rev-parse HEAD)" >>"$LOCAL_VALIDATION_LOG"
echo reached-exact-commit-local-validation >&2
exit 42
STUB
chmod +x "$tmp/repo/scripts/validate-local-release.sh"
# The outer test is already exercising this engine. Prevent nested fixture
# recursion when the wrapper's production cut invokes this test before tag push.
printf '#!/usr/bin/env bash\nexit 0\n' >"$tmp/repo/scripts/test-shipshape-release-current-protocol.sh"
chmod +x "$tmp/repo/scripts/test-shipshape-release-current-protocol.sh"
grep -F 'https://github.com/Open-Habitat/taskfleet' "$tmp/repo/Cargo.toml" >/dev/null
git -C "$tmp/repo" add release/taskfleet-release.json release/taskfleet-distribution.json \
  dist-workspace.toml Cargo.toml CHANGELOG.md .github/workflows/release.yml \
  scripts/validate-local-release.sh scripts/test-shipshape-release-current-protocol.sh
git -C "$tmp/repo" commit -qm 'fixture: activate isolated release topology'
if [[ "$fixture_branch" != main ]]; then
  git -C "$tmp/repo" switch -qc "$fixture_branch"
fi
git -C "$tmp/repo" push -q origin "HEAD:$fixture_ref"
main_tip="$(git --git-dir="$tmp/origin.git" rev-parse refs/heads/main)"

run_env=(
  env -i
  HOME="$tmp/home"
  CARGO_HOME="$tmp/cargo"
  FIXTURE_STABLE_CARGO="$tmp/bin/cargo"
  TMPDIR="$tmp"
  PATH="$tmp/bin:/usr/bin:/bin"
  REAL_GIT="$real_git"
  FORMULA_JSON="$formula_json" RELEASE_JSON="$release_json" TAG_JSON="$tag_json" COMMIT_JSON="$commit_json"
  EXPECTED_VERSION="$expected_version" TAG_OID="$tag_oid" FIXTURE_ARCHIVE="$tmp/$archive" ARCHIVE_NAME="$archive"
  DIST_STUB_LOG="$tmp/dist.log"
  GIT_STUB_LOG="$tmp/git.log"
  TAG_PUSH_LOG="$tmp/tag-push.log"
  FIXTURE_ORIGIN="$tmp/origin.git"
  FIXTURE_BRANCH_REF="$fixture_ref"
  GH_STUB_LOG="$tmp/gh.log"
  LOCAL_VALIDATION_LOG="$tmp/local-validation.log"
  GIT_CONFIG_GLOBAL=/dev/null
  GIT_CONFIG_NOSYSTEM=1
  GIT_TERMINAL_PROMPT=0
)

(
  cd "$tmp/repo"
  "${run_env[@]}" shipshape contract show --json --require-approved |
    jq -e '(.data.targets | length > 0) and
      (.data.targets | all(.adapter == "cargo-publish-ci" or .adapter == "cargo-dist"))' >/dev/null || {
      echo "refusing real protocol cut: every publish target must be delegated to CI" >&2
      exit 1
    }
  "${run_env[@]}" ./scripts/shipshape-release.sh plan minor "${branch_args[@]}" >"$tmp/plan.json"
)
plan_id="$(jq -er '.data.plan_id' "$tmp/plan.json")"
jq -e --arg named "${branch_args[1]:-}" '
  .schema_version == 1 and .data.bump.level == "minor" and
  .data.release_branch == (if $named == "" then null else $named end) and
  (.data.bump.from_version | type == "string") and
  (.data.bump.to_version | type == "string") and
  .data.bump.from_version != .data.bump.to_version
' "$tmp/plan.json" >/dev/null

# Prove the engine, not the wrapper's JSON extraction, is the seal authority.
plan_file="$tmp/repo/.git/ossctl/plans/$plan_id.json"
cp "$plan_file" "$tmp/plan.original.json"
jq '.plan.bump.level = "major"' "$plan_file" >"$tmp/plan.tampered.json"
mv "$tmp/plan.tampered.json" "$plan_file"
set +e
(
  cd "$tmp/repo"
  "${run_env[@]}" shipshape release cut --plan "$plan_id" --bump major --json
) >"$tmp/tamper.stdout" 2>"$tmp/tamper.stderr"
tamper_status=$?
set -e
[[ "$tamper_status" -ne 0 ]] || { echo "shipshape accepted a plan with an invalid seal" >&2; exit 1; }
mv "$tmp/plan.original.json" "$plan_file"
(
  cd "$tmp/repo"
  "${run_env[@]}" shipshape release list --json |
    jq -e '.data.in_flight_count == 0 and (.data.unreadable | length) == 0' >/dev/null
)

if [[ "$fixture_branch" != main ]]; then
  # Make both branch tips equal so only the seal, not a HEAD mismatch, can
  # prevent a named plan from being used on main.
  git -C "$tmp/repo" push -q origin HEAD:refs/heads/main
  git -C "$tmp/repo" switch -q main
  git -C "$tmp/repo" merge -q --ff-only origin/main
  main_tip="$(git -C "$tmp/repo" rev-parse HEAD)"
  if (cd "$tmp/repo"; "${run_env[@]}" ./scripts/shipshape-release.sh cut "$plan_id") \
      >"$tmp/wrong-cut.stdout" 2>"$tmp/wrong-cut.stderr"; then
    echo "wrapper accepted a named plan on main" >&2; exit 1
  fi
  grep -F 'release branch does not match the Shipshape plan or journal' "$tmp/wrong-cut.stderr" >/dev/null
  test ! -s "$tmp/tag-push.log"
  git -C "$tmp/repo" switch -q "$fixture_branch"
fi

set +e
(
  cd "$tmp/repo"
  "${run_env[@]}" ./scripts/shipshape-release.sh cut "$plan_id" "${branch_args[@]}"
) >"$tmp/cut.stdout" 2>"$tmp/cut.stderr"
status=$?
set -e
[[ "$status" -eq 1 ]] || {
  echo "real shipshape cut did not stop at isolated local validation (status=$status)" >&2
  cat "$tmp/cut.stderr" >&2
  exit 1
}
if ! grep -F reached-exact-commit-local-validation "$tmp/cut.stderr" >/dev/null; then
  echo "real shipshape cut did not reach exact-commit local validation" >&2
  echo "--- cut stderr ---" >&2
  cat "$tmp/cut.stderr" >&2
  exit 1
fi

(
  cd "$tmp/repo"
  "${run_env[@]}" shipshape release list --json >"$tmp/list.json"
)
run_id="$(jq -er --arg plan "$plan_id" '
  [.data.runs[] | select(.plan_id == $plan and .in_flight)] |
  if length == 1 then .[0].run_id else error("expected one held run") end
' "$tmp/list.json")"
(
  cd "$tmp/repo"
  "${run_env[@]}" shipshape release show "$run_id" --json >"$tmp/show.json"
)
tag="$(jq -er '.data.state.tags | keys | if length == 1 then .[0] else error("one tag required") end' "$tmp/show.json")"
bump_commit="$(jq -er '.data.state.bump.commit' "$tmp/show.json")"
[[ "$(cat "$tmp/local-validation.log")" == "$bump_commit" ]] || {
  echo "real protocol test did not validate the exact bump commit" >&2
  cat "$tmp/local-validation.log" >&2
  exit 1
}
! grep -F 'run list' "$tmp/gh.log" >/dev/null || {
  echo "real protocol test queried a remote test gate instead of validating locally" >&2
  cat "$tmp/gh.log" >&2
  exit 1
}
grep -F 'cut_args=(release cut --plan "$plan_id" --json)' "$repo_root/scripts/shipshape-release.sh" >/dev/null || {
  echo "wrapper duplicated Shipshape's stored bump input instead of delegating it" >&2
  exit 1
}
[[ "$(wc -l <"$tmp/tag-push.log" | tr -d ' ')" == 1 ]] || {
  echo "expected exactly one held release-tag push attempt" >&2
  cat "$tmp/tag-push.log" >&2
  exit 1
}
jq -e --arg tag "$tag" '
  .data.state.status == "in_progress" and .data.state.current_phase == null and
  [.data.state.phases[] | {phase,outcome}] == [
    {phase:"bump",outcome:"ok"},{phase:"dry_run",outcome:"ok"},
    {phase:"build",outcome:"ok"},{phase:"publish",outcome:"ok"},
    {phase:"tag",outcome:"failed"}
  ] and
  .data.state.tags[$tag].created_local == true and
  .data.state.tags[$tag].pushed_remote == false and
  .data.state.tags[$tag].github_release == false and
  .data.state.tags[$tag].github_release_delegated == false and
  .data.last_seq == .data.state.applied_seq and
  [.data.recent_events[-3:][] | {kind,phase,tag,outcome}] == [
    {kind:"phase_entered",phase:"tag",tag:null,outcome:null},
    {kind:"tag_created_local",phase:null,tag:$tag,outcome:null},
    {kind:"phase_completed",phase:"tag",tag:null,outcome:"failed"}
  ]
' "$tmp/show.json" >/dev/null
[[ "$(git -C "$tmp/repo" rev-parse "$tag^{commit}")" == "$bump_commit" ]]
test -z "$(git -C "$tmp/repo" ls-remote --tags origin "refs/tags/$tag" "refs/tags/$tag^{}")"
test -s "$tmp/repo/.git/shipshape-held-tags/$run_id.json"

if [[ "$fixture_branch" != main ]]; then
  # The journal binding is checked before resume or destination verification.
  for verb in resume verify; do
    if (cd "$tmp/repo"; "${run_env[@]}" ./scripts/shipshape-release.sh "$verb" "$run_id") \
        >"$tmp/wrong-$verb.stdout" 2>"$tmp/wrong-$verb.stderr"; then
      echo "wrapper accepted a named run without --branch on $verb" >&2; exit 1
    fi
    grep -F 'release branch does not match the Shipshape plan or journal' "$tmp/wrong-$verb.stderr" >/dev/null
  done
fi

# Intake filings can land while a cut is held. Rewind the disposable
# origin to the pre-bump state the cut started from and replay that race through
# the wrapper's resume: commits touching only issues/ are merged with the bump
# commit and the merge is validated; any other change is refused before
# validation. The release tag stays on the journalled bump commit throughout.
bump_parent="$(git -C "$tmp/repo" rev-parse "$bump_commit^1")"
git clone -q "$tmp/origin.git" "$tmp/intake"
git -C "$tmp/intake" config user.name intake-test
git -C "$tmp/intake" config user.email intake-test@example.invalid
# Point the fixture release branch at a new commit on <parent> touching <path>.
fixture_origin_commit() {
  local parent="$1" path="$2"
  git -C "$tmp/intake" fetch -q origin '+refs/heads/*:refs/remotes/origin/*'
  git -C "$tmp/intake" checkout -q --detach "$parent"
  mkdir -p "$tmp/intake/$(dirname "$path")"
  printf 'fixture %s\n' "$path" >>"$tmp/intake/$path"
  git -C "$tmp/intake" add "$path"
  git -C "$tmp/intake" commit -qm "fixture: change $path"
  git -C "$tmp/intake" push -q -f origin "HEAD:$fixture_ref"
  git -C "$tmp/intake" rev-parse HEAD
}
wrapper_resume() {
  set +e
  (
    cd "$tmp/repo"
    "${run_env[@]}" ./scripts/shipshape-release.sh resume "$run_id" "${branch_args[@]}"
  ) >"$tmp/intake-resume.stdout" 2>"$tmp/intake-resume.stderr"
  intake_status=$?
  set -e
}
assert_refused_outside_issues() {
  local origin_tip="$1" validations
  validations="$(wc -l <"$tmp/local-validation.log")"
  wrapper_resume
  [[ "$intake_status" -eq 1 ]] &&
    grep -F 'with changes outside issues/; reconcile deliberately' "$tmp/intake-resume.stderr" >/dev/null || {
    echo "wrapper did not refuse a non-issue commit on origin/$fixture_branch (status=$intake_status)" >&2
    cat "$tmp/intake-resume.stderr" >&2
    exit 1
  }
  [[ "$(wc -l <"$tmp/local-validation.log")" == "$validations" ]] || {
    echo "a non-issue commit on origin/$fixture_branch reached local validation" >&2
    exit 1
  }
  [[ "$(git --git-dir="$tmp/origin.git" rev-parse "$fixture_ref")" == "$origin_tip" ]] || {
    echo "wrapper moved origin/$fixture_branch after refusing a non-issue commit" >&2
    exit 1
  }
}
assert_validated_branch() {
  local expected="$1"
  [[ "$intake_status" -eq 1 ]] &&
    grep -F reached-exact-commit-local-validation "$tmp/intake-resume.stderr" >/dev/null || {
    echo "issue-only intake did not reach exact-commit local validation (status=$intake_status)" >&2
    cat "$tmp/intake-resume.stderr" >&2
    exit 1
  }
  [[ "$(tail -n 1 "$tmp/local-validation.log")" == "$expected" &&
     "$(git -C "$tmp/repo" rev-parse HEAD)" == "$expected" &&
     "$(git --git-dir="$tmp/origin.git" rev-parse "$fixture_ref")" == "$expected" ]] || {
    echo "local validation, local and remote release branch disagree on tip $expected" >&2
    exit 1
  }
  [[ -z "$(git -C "$tmp/repo" diff --name-only "$bump_commit" "$expected" -- . ':!issues')" ]] || {
    echo "validated release branch differs from the bump commit outside issues/" >&2
    exit 1
  }
  [[ "$(git -C "$tmp/repo" rev-parse "$tag^{commit}")" == "$bump_commit" ]] &&
    test -z "$(git -C "$tmp/repo" ls-remote --tags origin "refs/tags/$tag")" || {
    echo "intake handling moved or published the held release tag" >&2
    exit 1
  }
}

code_tip="$(fixture_origin_commit "$bump_parent" fixture-code-change.txt)"
assert_refused_outside_issues "$code_tip"
[[ "$(git -C "$tmp/repo" rev-parse HEAD)" == "$bump_commit" ]]

intake_tip="$(fixture_origin_commit "$bump_parent" issues/intake-probe/item.md)"
wrapper_resume
intake_merge="$(git --git-dir="$tmp/origin.git" rev-parse "$fixture_ref")"
assert_validated_branch "$intake_merge"
[[ "$(git -C "$tmp/repo" rev-parse "$intake_merge^1")" == "$bump_commit" &&
   "$(git -C "$tmp/repo" rev-parse "$intake_merge^2")" == "$intake_tip" ]] || {
  echo "issue-only intake was not merged with the journalled bump commit" >&2
  exit 1
}

# Intake arriving after the merge was pushed is adopted on top of it.
later_tip="$(fixture_origin_commit "$intake_merge" issues/intake-probe-2/item.md)"
wrapper_resume
assert_validated_branch "$later_tip"

code_tip="$(fixture_origin_commit "$later_tip" fixture-code-change.txt)"
assert_refused_outside_issues "$code_tip"
git --git-dir="$tmp/origin.git" update-ref "$fixture_ref" "$later_tip" "$code_tip"

# Exercise Shipshape's resume JSONL and verify envelope after the safe
# boundary. The release tag is pushed only to the local bare origin. Controlled
# failed workflow observations stop verify immediately, without registry/network
# observation, while proving resume's tag transition and verify's new delegated
# run fields.
set +e
(
  cd "$tmp/repo"
  "${run_env[@]}" ALLOW_TAG_PUSH=1 GH_MODE=delegated-failed \
    FIXTURE_ORIGIN="$tmp/origin.git" EXPECTED_TAG="$tag" EXPECTED_BUMP_COMMIT="$bump_commit" \
    shipshape release resume "$run_id" --json
) >"$tmp/resume.jsonl" 2>"$tmp/resume.stderr"
resume_status=$?
set -e
[[ "$resume_status" -eq 2 ]] || {
  echo "isolated resume should stop on the controlled delegated CI failure (status=$resume_status)" >&2
  cat "$tmp/resume.stderr" >&2
  exit 1
}
jq -Rse 'split("\n") | map(fromjson?) | any(.error.code == "delegated_run_failed")' \
  "$tmp/resume.stderr" >/dev/null
jq -s -e --arg tag "$tag" '
  any(.[]; .kind == "tag_pushed_remote" and .tag == $tag) and
  any(.[]; .kind == "phase_completed" and .phase == "tag" and .outcome == "ok") and
  any(.[]; .kind == "phase_entered" and .phase == "verify")
' "$tmp/resume.jsonl" >/dev/null
local_tag_object="$(git -C "$tmp/repo" rev-parse "refs/tags/$tag")"
remote_tag_object="$(git -C "$tmp/repo" ls-remote origin "refs/tags/$tag" | awk '{print $1}')"
remote_tag_commit="$(git -C "$tmp/repo" ls-remote origin "refs/tags/$tag^{}" | awk '{print $1}')"
[[ "$(git -C "$tmp/repo" cat-file -t "$local_tag_object")" == tag ]] || {
  echo "shipshape did not create an annotated release tag" >&2
  exit 1
}
[[ "$remote_tag_object" == "$local_tag_object" && "$remote_tag_commit" == "$bump_commit" ]] || {
  echo "fixture remote tag object/target does not match the local tag and bump commit" >&2
  exit 1
}
(
  cd "$tmp/repo"
  "${run_env[@]}" GH_MODE=delegated-failed FIXTURE_ORIGIN="$tmp/origin.git" \
    EXPECTED_TAG="$tag" EXPECTED_BUMP_COMMIT="$bump_commit" \
    shipshape release show "$run_id" --json >"$tmp/show-resumed.json"
  "${run_env[@]}" GH_MODE=delegated-failed FIXTURE_ORIGIN="$tmp/origin.git" \
    EXPECTED_TAG="$tag" EXPECTED_BUMP_COMMIT="$bump_commit" \
    ./scripts/shipshape-release.sh verify "$run_id" "${branch_args[@]}" >"$tmp/verify.json"
)
jq -e --arg tag "$tag" --arg named "${branch_args[1]:-}" '
  .schema_version == 1 and
  .data.state.schema_version == (if $named == "" then 6 else 7 end) and
  .data.state.tags[$tag].pushed_remote == true and
  ([.data.state.phases[] | select(.phase == "tag") | .outcome] | last) == "ok" and
  .data.state.current_phase == null
' "$tmp/show-resumed.json" >/dev/null
jq -e '
  .schema_version == 1 and .data.summary.delegated_failed == 4 and
  .data.summary.unknown == 4 and .data.summary.reconciled == 4 and
  ([.data.targets[].target] | sort) == [
    "rust:taskfleet-core:crates.io", "rust:taskfleet:crates.io",
    "rust:taskfleet:gh-releases",
    "rust:taskfleet:homebrew"
  ] and
  (.data.targets | all(
    .outcome == "unknown" and .delegated_run.status == "failed" and
    .delegated_run.run_id == 9001 and
    .delegated_run.url == "https://example.invalid/actions/9001"
  ))
' "$tmp/verify.json" >/dev/null
[[ "$(wc -l <"$tmp/tag-push.log" | tr -d ' ')" == 2 ]] || {
  echo "expected exactly one held and one fixture-local release-tag push attempt" >&2
  exit 1
}

if [[ "$fixture_branch" != main ]]; then
  [[ "$(git --git-dir="$tmp/origin.git" rev-parse refs/heads/main)" == "$main_tip" ]] || {
    echo "named release changed the default branch" >&2; exit 1
  }
  jq -e --arg branch "$fixture_branch" --arg tip "$later_tip" --arg commit "$bump_commit" '
    .data.release_branch | .branch == $branch and .remote_tip == $tip and
      .release_commit == $commit and .outcome == "matches"
  ' "$tmp/verify.json" >/dev/null
  echo "shipshape named-branch protocol passed (held and locally resumed $run_id at $tag; main unchanged)"
  exit 0
fi

# Exercise current Shipshape's final phase independently of external destinations. This
# tag-only fixture starts with origin/main already at the release commit, exactly
# the state Taskfleet's pre-tag adapter establishes. The engine must treat that
# ordinary fast-forward as idempotent and journal advance_branch before completion.
git init --bare -q "$tmp/advance-origin.git"
git --git-dir="$tmp/advance-origin.git" symbolic-ref HEAD refs/heads/main
git clone -q "$tmp/advance-origin.git" "$tmp/advance-repo"
git -C "$tmp/advance-repo" config user.name protocol-test
git -C "$tmp/advance-repo" config user.email protocol-test@example.invalid
mkdir -p "$tmp/advance-repo/src"
cat >"$tmp/advance-repo/Cargo.toml" <<'TOML'
[package]
name = "shipshape-advance-fixture"
version = "1.0.0"
edition = "2021"
publish = false
TOML
printf '%s\n' 'fn main() {}' >"$tmp/advance-repo/src/main.rs"
cat >"$tmp/advance-repo/OSS-RELEASE.md" <<'CONTRACT'
---
schema_version: 2
status: approved
maturity: mvp
ecosystems: [rust]
targets: []
versioning: semver
changelog: {mode: automated}
release: {model: gated, layout: single}
provenance_level: none
dependency_bot: dependabot
health_badges: []
license: MIT
docs_site: none
---
# Isolated advance-branch fixture
CONTRACT
git -C "$tmp/advance-repo" add Cargo.toml OSS-RELEASE.md src/main.rs
git -C "$tmp/advance-repo" commit -qm 'fixture: sealed release commit'
git -C "$tmp/advance-repo" push -qu origin HEAD:refs/heads/main
(
  cd "$tmp/advance-repo"
  "$real_shipshape" release plan --json >"$tmp/advance-plan.json"
  advance_plan="$(jq -er .data.plan_id "$tmp/advance-plan.json")"
  "$real_shipshape" release cut --plan "$advance_plan" --json >"$tmp/advance-cut.jsonl"
  "$real_shipshape" release list --json >"$tmp/advance-list.json"
)
advance_run="$(jq -er '.data.runs | if length == 1 then .[0].run_id else error("one run required") end' "$tmp/advance-list.json")"
(
  cd "$tmp/advance-repo"
  "$real_shipshape" release show "$advance_run" --json >"$tmp/advance-show.json"
)
jq -s -e '
  any(.[]; .kind == "default_branch_selected" and .branch == "main") and
  any(.[]; .kind == "default_branch_advanced" and .branch == "main") and
  any(.[]; .kind == "phase_completed" and .phase == "advance_branch" and .outcome == "ok")
' "$tmp/advance-cut.jsonl" >/dev/null
jq -e '
  .data.state.status == "completed" and
  .data.state.default_branch.branch == "main" and
  ([.data.state.phases[] | select(.phase == "advance_branch") | .outcome] | last) == "ok"
' "$tmp/advance-show.json" >/dev/null
[[ "$(git --git-dir="$tmp/advance-origin.git" rev-parse refs/heads/main)" == \
   "$(git -C "$tmp/advance-repo" rev-parse HEAD)" ]] || {
  echo "Shipshape advance_branch moved the isolated default branch unexpectedly" >&2
  exit 1
}

# Omission of --bump on cut is intentional and proven above: Shipshape authenticates
# and restores the bump from its stored plan. The complete fixture proves held-tag,
# resume, delegated verification, and default-branch behavior without a public
# remote release or registry publish.
echo "shipshape default-branch protocol passed (held and locally resumed $run_id at $tag; public remotes untouched)"
"${BASH_SOURCE[0]}" --named
