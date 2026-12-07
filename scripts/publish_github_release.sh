#!/usr/bin/env bash
# Publishes a GitHub release only after its assets are attached.
#
# release-please creates the release as a DRAFT (release-please-config.json:
# draft + force-tag-creation). This script finds that draft (or creates one if
# release-please has not), uploads the assets, checks every expected asset is
# attached with the right size, and only then publishes the release. Nothing
# before the final `gh release edit --draft=false` is visible to
# `releases/latest`, install.sh or the Homebrew tap.
#
# Re-running is safe: uploads use --clobber, which is only ever reached while
# the release is still a draft. A published release is never modified because
# published releases are meant to be immutable.
#
# usage: publish_github_release.sh <tag> <notes-file> [<artifacts-dir>]
#   With an artifacts dir the release is published as Latest. Without one
#   (docs-only/version-only tags that ship no binaries) it is published but NOT
#   marked Latest, so `releases/latest` keeps resolving to a release that has
#   tarballs.
set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
  echo "usage: $0 <tag> <notes-file> [<artifacts-dir>]" >&2
  exit 2
fi

tag="$1"
notes_file="$2"
artifacts_dir="${3:-}"

[[ -s "$notes_file" ]] || { echo "notes file missing or empty: $notes_file" >&2; exit 1; }

assets=()
if [[ -n "$artifacts_dir" ]]; then
  while IFS= read -r f; do assets+=("$f"); done < <(find "$artifacts_dir" -maxdepth 1 -type f | sort)
  if [[ ${#assets[@]} -eq 0 ]]; then
    echo "no files in artifacts dir: $artifacts_dir" >&2
    exit 1
  fi
fi

file_size() { wc -c < "$1" | tr -d ' '; }

verify_assets() {
  local remote missing=0 f name size
  remote="$(gh release view "$tag" --json assets --jq '.assets[] | "\(.name) \(.size)"')" || {
    echo "could not list assets of $tag" >&2
    return 1
  }
  for f in "${assets[@]}"; do
    name="$(basename "$f")"
    size="$(file_size "$f")"
    if ! grep -Fxq "$name $size" <<<"$remote"; then
      echo "asset missing or wrong size on $tag: $name ($size bytes)" >&2
      missing=1
    fi
  done
  return "$missing"
}

verify_published_checksums() {
  local dl bad=0 f name has_checksum=0
  for f in "${assets[@]}"; do
    if [[ "$(basename "$f")" == *.sha256 ]]; then
      has_checksum=1
      break
    fi
  done
  if [[ "$has_checksum" -eq 0 ]]; then
    return 0
  fi
  dl="$(mktemp -d)" || return 1
  if ! gh release download "$tag" --pattern '*.sha256' --dir "$dl"; then
    echo "could not download published checksums of $tag" >&2
    rm -rf "$dl"
    return 1
  fi
  for f in "${assets[@]}"; do
    name="$(basename "$f")"
    [[ "$name" == *.sha256 ]] || continue
    if ! cmp -s "$f" "$dl/$name"; then
      echo "checksum differs from the published $name" >&2
      bad=1
    fi
  done
  rm -rf "$dl"
  return "$bad"
}

lookup_draft_state() {
  local out
  if ! out="$(gh release view "$tag" --json isDraft --jq '.isDraft' 2>&1)"; then
    if grep -qi 'release not found' <<<"$out"; then
      echo "absent"
      return 0
    fi
    echo "could not look up release $tag: $out" >&2
    return 1
  fi
  echo "$out"
}

wait_attempts="${PUBLISH_RELEASE_DRAFT_WAIT_ATTEMPTS:-3}"
wait_seconds="${PUBLISH_RELEASE_DRAFT_WAIT_SECONDS:-5}"
state="$(lookup_draft_state)"
attempt=1
while [[ "$state" == "absent" && "$attempt" -lt "$wait_attempts" ]]; do
  sleep "$wait_seconds"
  state="$(lookup_draft_state)"
  attempt=$((attempt + 1))
done

case "$state" in
  absent)
    if ! create_err="$(gh release create "$tag" --draft --verify-tag --title "$tag" --notes-file "$notes_file" 2>&1)"; then
      rechecked="$(lookup_draft_state)"
      if [[ "$rechecked" == "true" ]]; then
        gh release edit "$tag" --notes-file "$notes_file"
      else
        echo "failed to create draft release $tag: $create_err" >&2
        exit 1
      fi
    fi
    ;;
  true)
    gh release edit "$tag" --notes-file "$notes_file"
    ;;
  false)
    if ! verify_assets; then
      echo "$tag is already published but incomplete. Published releases are not modified; ship a fix as a new version." >&2
      exit 1
    fi
    if ! verify_published_checksums; then
      echo "$tag is published, but this run rebuilt different bytes. Do not update Homebrew from this run's artifacts." >&2
      exit 1
    fi
    echo "$tag is already published with all expected assets; nothing to do."
    exit 0
    ;;
  *)
    echo "unexpected draft state for $tag: $state" >&2
    exit 1
    ;;
esac

if [[ ${#assets[@]} -gt 0 ]]; then
  gh release upload "$tag" "${assets[@]}" --clobber
  verify_assets
  gh release edit "$tag" --draft=false --latest
else
  gh release edit "$tag" --draft=false --latest=false
fi

echo "$tag published."
