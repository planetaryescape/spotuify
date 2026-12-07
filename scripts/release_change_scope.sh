#!/usr/bin/env bash

set -euo pipefail

base_ref="${1:-}"
head_ref="${2:-HEAD}"

emit_output() {
  local key="$1"
  local value="$2"
  if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    echo "${key}=${value}" >> "${GITHUB_OUTPUT}"
  fi
  echo "${key}=${value}"
}

if [[ -z "${base_ref}" ]]; then
  emit_output cli_changed true
  emit_output has_artifacts true
  exit 0
fi

changed_files="$(git diff --name-only "${base_ref}" "${head_ref}")"

relevant_diff() {
  local path="$1"
  local ignore_regex="$2"
  local diff_lines

  diff_lines="$(
    git diff --unified=0 "${base_ref}" "${head_ref}" -- "${path}" |
      awk '/^[+-]/ && !/^\+\+\+|^---/ {print}'
  )"

  [[ -z "${diff_lines}" ]] && return 1

  if printf '%s\n' "${diff_lines}" | grep -Eqv "${ignore_regex}"; then
    return 0
  fi

  return 1
}

cargo_toml_ignore='^[+-][[:space:]]*$|^[+-][[:space:]]*#|^[+-][[:space:]]*version([[:space:]]*=[[:space:]]*"[^"]+"|\.workspace[[:space:]]*=[[:space:]]*true)$|^[+-][[:space:]]*spotuify-[^[:space:]=]+[[:space:]]*=[[:space:]]*\{[[:space:]]*path[[:space:]]*=[[:space:]]*"crates/[^"]+",[[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]+".*\}$'
cargo_lock_ignore='^[+-][[:space:]]*$|^[+-][[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]+"$'

cli_changed=false

while IFS= read -r path; do
  [[ -z "${path}" ]] && continue
  case "${path}" in
    Cargo.toml|Cargo.lock|crates/*/Cargo.toml)
      ;;
    .github/workflows/release.yml|.github/workflows/release-please.yml|.github/actions/*|scripts/ci-cargo|scripts/release_change_scope.sh|scripts/publish_github_release.sh|scripts/release_version_gate.sh|scripts/verify_release_checksums.sh)
      cli_changed=true
      ;;
    scripts/render_homebrew_formula.sh|scripts/smoke.sh|scripts/sign_macos_cli.sh)
      cli_changed=true
      ;;
    src/*|crates/*|tests/*)
      cli_changed=true
      ;;
    install/*|docs/recipes/*|README.md)
      cli_changed=true
      ;;
    packaging/homebrew/*)
      cli_changed=true
      ;;
    # The macOS app ships as a DMG on every release and bundles the CLI, so
    # an app change releases everything at one version (Homebrew included).
    # Its docs (README.md, DESIGN.md) stay out, like docs/ and site/.
    clients/macos/Sources/*|clients/macos/Support/*|clients/macos/project.yml|clients/macos/Spotuify.xcodeproj/*|clients/macos/scripts/build-dmg.sh)
      cli_changed=true
      ;;
  esac
done <<< "${changed_files}"

if relevant_diff "Cargo.toml" "${cargo_toml_ignore}"; then
  cli_changed=true
fi

if relevant_diff "Cargo.lock" "${cargo_lock_ignore}"; then
  cli_changed=true
fi

while IFS= read -r manifest; do
  [[ -z "${manifest}" ]] && continue
  if relevant_diff "${manifest}" "${cargo_toml_ignore}"; then
    cli_changed=true
    break
  fi
done < <(printf '%s\n' "${changed_files}" | grep '^crates/.*/Cargo.toml$' || true)

has_artifacts=false
if [[ "${cli_changed}" == true ]]; then
  has_artifacts=true
fi

head_subject="$(git log -1 --pretty=%s "${head_ref}" 2>/dev/null || echo "")"
if printf '%s\n' "${head_subject}" | grep -Eq '^release: prepare spotuify [0-9]+\.[0-9]+\.[0-9]+($|[[:space:]])'; then
  cli_changed=true
  has_artifacts=true
fi

emit_output cli_changed "${cli_changed}"
emit_output has_artifacts "${has_artifacts}"
