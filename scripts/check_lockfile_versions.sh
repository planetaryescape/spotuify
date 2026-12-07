#!/usr/bin/env bash

set -euo pipefail

excluded="sqlx-sqlite"

tree=""
if [[ "${1:-}" == "--merge-with" ]]; then
  ref="${2:?usage: check_lockfile_versions.sh --merge-with <ref>}"
  set +e
  merged="$(git merge-tree --write-tree --name-only HEAD "${ref}")"
  status=$?
  set -e
  if [[ ${status} -ne 0 ]]; then
    echo "HEAD does not merge cleanly into ${ref}; rebase first. Conflicted files:" >&2
    tail -n +2 <<< "${merged}" | sed '/^$/,$d; s/^/  /' >&2
    exit 1
  fi
  tree="$(head -n 1 <<< "${merged}")"
elif [[ $# -gt 0 ]]; then
  echo "usage: check_lockfile_versions.sh [--merge-with <ref>]" >&2
  exit 2
fi

read_file() {
  if [[ -n "${tree}" ]]; then
    git cat-file -p "${tree}:$1"
  else
    cat "$1"
  fi
}

workspace_version="$(read_file Cargo.toml | awk '
  /^\[/ { in_package = ($0 == "[workspace.package]"); next }
  in_package && /^version[[:space:]]*=/ {
    sub(/^version[[:space:]]*=[[:space:]]*"/, ""); sub(/".*/, ""); print; exit
  }')"
if [[ -z "${workspace_version}" ]]; then
  echo "Cargo.toml has no [workspace.package] version" >&2
  exit 1
fi

stale="$(read_file Cargo.lock | awk -v want="${workspace_version}" -v excluded="${excluded}" '
  BEGIN { split(excluded, names, " "); for (i in names) vendored[names[i]] = 1 }
  function flush() {
    if (name != "" && !from_registry && !(name in vendored) && version != want) {
      print name " " version
    }
    name = ""; version = ""; from_registry = 0
  }
  /^\[/ { flush(); in_package = ($0 == "[[package]]"); next }
  !in_package { next }
  /^name = "/ { name = $3; gsub(/"/, "", name); next }
  /^version = "/ { version = $3; gsub(/"/, "", version); next }
  /^source = / { from_registry = 1; next }
  END { flush() }')"

where="Cargo.lock"
if [[ -n "${tree}" ]]; then
  where="Cargo.lock after merging HEAD into ${ref}"
fi
if [[ -n "${stale}" ]]; then
  echo "${where}: in-repo packages not at the workspace version ${workspace_version}:" >&2
  sed 's/^/  /' <<< "${stale}" >&2
  echo "Rebase onto the target branch, run \`cargo update --workspace --offline\` (it rewrites only these versions), and commit Cargo.lock." >&2
  exit 1
fi
echo "${where}: every in-repo package is at ${workspace_version}"
