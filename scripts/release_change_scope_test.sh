#!/usr/bin/env bash

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
cleanup() {
  cd "${root}"
  rm -rf "${tmp}"
}
trap cleanup EXIT

assert_output() {
  local output="$1"
  local expected="$2"
  if ! grep -qx "${expected}" <<< "${output}"; then
    echo "missing expected output: ${expected}" >&2
    echo "${output}" >&2
    return 1
  fi
}

commit_all() {
  local subject="$1"
  git add .
  git commit -q -m "${subject}"
}

reset_fixture() {
  git reset -q --hard "${baseline}"
  git clean -qfd
}

mkdir -p "${tmp}/repo"
cd "${tmp}/repo"
git init -q
git config user.email "ci@example.test"
git config user.name "CI"
# No background gc/maintenance: a detached auto-gc after the fixture commits
# kept writing into .git while cleanup ran, and `rm -rf` failed on CI.
git config gc.auto 0
git config maintenance.auto false

mkdir -p scripts src crates/spotuify-core/src docs
cp "${root}/scripts/release_change_scope.sh" scripts/release_change_scope.sh
cat > Cargo.toml <<'EOF'
[workspace]
members = ["crates/spotuify-core"]

[workspace.package]
version = "0.1.0"

[workspace.dependencies]
spotuify-core = { path = "crates/spotuify-core", version = "0.1.0" }
EOF
cat > Cargo.lock <<'EOF'
version = 4

[[package]]
name = "spotuify"
version = "0.1.0"
EOF
cat > src/main.rs <<'EOF'
fn main() {}
EOF
cat > crates/spotuify-core/src/lib.rs <<'EOF'
pub fn core() {}
EOF
cat > docs/notes.md <<'EOF'
# Notes
EOF
commit_all "baseline"
baseline="$(git rev-parse HEAD)"

echo "pub fn changed() {}" >> crates/spotuify-core/src/lib.rs
commit_all "rust: touch core"
output="$(bash scripts/release_change_scope.sh "${baseline}" HEAD)"
assert_output "${output}" "cli_changed=true"
assert_output "${output}" "has_artifacts=true"

reset_fixture
perl -0pi -e 's/version = "0.1.0"/version = "0.1.1"/g' Cargo.toml Cargo.lock
commit_all "chore: version bump"
output="$(bash scripts/release_change_scope.sh "${baseline}" HEAD)"
assert_output "${output}" "cli_changed=false"
assert_output "${output}" "has_artifacts=false"

reset_fixture
perl -0pi -e 's/version = "0.1.0"/version = "0.1.1"/g' Cargo.toml Cargo.lock
commit_all "release: prepare spotuify 0.1.1"
output="$(bash scripts/release_change_scope.sh "${baseline}" HEAD)"
assert_output "${output}" "cli_changed=true"
assert_output "${output}" "has_artifacts=true"

reset_fixture
mkdir -p clients/macos/Sources/Spotuify
echo "// app" > clients/macos/Sources/Spotuify/App.swift
commit_all "feat: macOS app change"
output="$(bash scripts/release_change_scope.sh "${baseline}" HEAD)"
assert_output "${output}" "cli_changed=true"
assert_output "${output}" "has_artifacts=true"

reset_fixture
mkdir -p clients/macos
echo "# design" > clients/macos/DESIGN.md
commit_all "docs: macOS design notes"
output="$(bash scripts/release_change_scope.sh "${baseline}" HEAD)"
assert_output "${output}" "cli_changed=false"
assert_output "${output}" "has_artifacts=false"

for build_path in .github/actions/self-hosted-rust-home/action.yml scripts/ci-cargo scripts/sign_macos_cli.sh scripts/publish_github_release.sh scripts/release_version_gate.sh scripts/verify_release_checksums.sh; do
  reset_fixture
  mkdir -p "$(dirname "$build_path")"
  echo '# build support' > "$build_path"
  commit_all "ci: change build support"
  output="$(bash scripts/release_change_scope.sh "${baseline}" HEAD)"
  assert_output "${output}" "cli_changed=true"
  assert_output "${output}" "has_artifacts=true"
done

echo "release_change_scope_test: ok"
