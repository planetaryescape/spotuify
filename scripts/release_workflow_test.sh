#!/usr/bin/env bash
set -euo pipefail

workflow=".github/workflows/release.yml"

if [[ -e ".github/workflows/release-lockfile.yml" ]]; then
  echo "release-lockfile.yml must stay deleted; release-please updates Cargo.lock via extra-files." >&2
  exit 1
fi

if ! grep -Fq '"draft": true' release-please-config.json || ! grep -Fq '"force-tag-creation": true' release-please-config.json; then
  echo "release-please-config.json must create releases as drafts and force tag creation." >&2
  exit 1
fi

if ! grep -Fq '"path": "Cargo.lock"' release-please-config.json || ! grep -Fq '@.name.value != \"sqlx-sqlite\"' release-please-config.json; then
  echo "release-please-config.json must update Cargo.lock in-repo versions while excluding sqlx-sqlite." >&2
  exit 1
fi

if ! grep -Fq 'scripts/release_version_gate.sh' "$workflow"; then
  echo "Release workflow must verify the tag against Cargo.toml with scripts/release_version_gate.sh." >&2
  exit 1
fi

if grep -Fq 'softprops/action-gh-release' "$workflow"; then
  echo "Release workflow must publish through scripts/publish_github_release.sh, not softprops/action-gh-release." >&2
  exit 1
fi

if ! grep -Fq 'scripts/publish_github_release.sh' "$workflow"; then
  echo "Release workflow must publish through scripts/publish_github_release.sh." >&2
  exit 1
fi

publish_job="$(sed -n '/^  github-release:/,/^  homebrew:/p' "$workflow")"
# shellcheck disable=SC2016
if ! grep -Fq 'group: release-publish-${{ github.ref }}' <<<"$publish_job" || ! grep -Fq 'cancel-in-progress: false' <<<"$publish_job"; then
  echo "github-release must serialize publishers per tag without cancelling mid-upload." >&2
  exit 1
fi

tap_job="$(sed -n '/^  homebrew:/,/^  homebrew-verify:/p' "$workflow")"
verify_job="$(sed -n '/^  homebrew-verify:/,$p' "$workflow")"
if [[ -z "$tap_job" ]] || [[ -z "$verify_job" ]]; then
  echo "Release workflow must define separate homebrew and homebrew-verify jobs." >&2
  exit 1
fi

if grep -Fq 'macos-' <<<"$tap_job" || ! grep -Fq 'runs-on: ubuntu-24.04' <<<"$tap_job"; then
  echo "The homebrew tap update job must run on ubuntu-24.04." >&2
  exit 1
fi

if grep -Fq 'setup-homebrew' <<<"$tap_job" || grep -Fq 'bubblewrap' <<<"$tap_job"; then
  echo "The homebrew tap update job must only push the formula, not install Homebrew on Linux." >&2
  exit 1
fi

if ! grep -Fq 'git -C tap add Formula/spotuify.rb' <<<"$tap_job" || ! grep -Fq 'git -C tap push origin HEAD:main' <<<"$tap_job"; then
  echo "The homebrew tap update job must add and push Formula/spotuify.rb." >&2
  exit 1
fi

if grep -Fq 'git -C tap push' <<<"$verify_job" || ! grep -Fq 'runs-on: macos-15' <<<"$verify_job"; then
  echo "The homebrew-verify job must run on macos-15 and must not push to the tap." >&2
  exit 1
fi

if ! grep -Fq 'needs: [plan, homebrew]' <<<"$verify_job"; then
  echo "The homebrew-verify job must depend on [plan, homebrew]." >&2
  exit 1
fi

if ! grep -Fq 'EXPECTED_VERSION="${GITHUB_REF_NAME#v}"' <<<"$verify_job" || ! grep -Fq '"spotuify ${EXPECTED_VERSION}"|"spotuify ${EXPECTED_VERSION} "*)' <<<"$verify_job"; then
  echo "The homebrew-verify job must assert the installed spotuify version matches GITHUB_REF_NAME." >&2
  exit 1
fi

echo "release_workflow_test: ok"
