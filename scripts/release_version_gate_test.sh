#!/usr/bin/env bash

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
gate="${root}/scripts/release_version_gate.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

write_manifest() {
  local version="$1"
  cat > "${tmp}/Cargo.toml" <<EOF
[workspace.package]
version = "${version}"
EOF
}

expect_ok() {
  local label="$1"
  shift
  if ! bash "${gate}" "$@" "${tmp}/Cargo.toml" >"${tmp}/out" 2>&1; then
    echo "expected ok: ${label}" >&2
    cat "${tmp}/out" >&2
    return 1
  fi
}

expect_fail() {
  local label="$1"
  local expected_err="$2"
  shift 2
  if bash "${gate}" "$@" "${tmp}/Cargo.toml" >"${tmp}/out" 2>&1; then
    echo "expected failure: ${label}" >&2
    cat "${tmp}/out" >&2
    return 1
  fi
  if ! grep -Fq "${expected_err}" "${tmp}/out"; then
    echo "unexpected error for ${label}: expected '${expected_err}'" >&2
    cat "${tmp}/out" >&2
    return 1
  fi
}

write_manifest "1.2.3"
expect_ok "tag matches Cargo workspace version" v1.2.3
expect_fail "tag version differs from Cargo workspace version" "does not match Cargo workspace version" v1.2.4
expect_fail "release ref must be a version tag" "must be a semver tag" main

cat > "${tmp}/Cargo.toml" <<'EOF'
[workspace.package] # inline comment
version = "2.0.0-beta.1"
EOF
expect_ok "pre-release tag matches Cargo workspace version with header comment" v2.0.0-beta.1

cat > "${tmp}/Cargo.toml" <<'EOF'
[workspace]
members = []
EOF
expect_fail "workspace package version is required" "Could not find workspace.package.version" v1.2.3

echo "release_version_gate_test: ok"
