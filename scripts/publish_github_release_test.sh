#!/usr/bin/env bash
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
script="$here/publish_github_release.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/bin"
cat > "$work/bin/gh" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$FAKE/log"
state="$(cat "$FAKE/state")"
case "$1 $2" in
  "release view")
    [[ -f "$FAKE/lookup_error" ]] && { echo "HTTP 502" >&2; exit 1; }
    [[ "$state" == absent ]] && { echo "release not found" >&2; exit 1; }
    if [[ "$*" == *isDraft* ]]; then [[ "$state" == draft ]] && echo true || echo false
    elif [[ -f "$FAKE/asset_lookup_error" ]]; then echo "HTTP 502" >&2; exit 1
    else for f in "$FAKE"/assets/*; do [[ -e "$f" ]] && echo "$(basename "$f") $(cat "$f")"; done; true; fi ;;
  "release create")
    if [[ -f "$FAKE/create_race_draft" ]]; then
      echo draft > "$FAKE/state"
      echo "HTTP 422: already_exists" >&2
      exit 1
    fi
    echo draft > "$FAKE/state" ;;
  "release edit")
    if [[ "$*" == *--draft=false* ]]; then
      [[ "$state" == draft ]] || { echo "edit on non-draft" >&2; exit 1; }
      echo published > "$FAKE/state"
    fi ;;
  "release upload")
    [[ "$state" == draft ]] || { echo "upload to non-draft" >&2; exit 1; }
    shift 3
    for a in "$@"; do
      [[ -f "$a" ]] || continue
      n="$(basename "$a")"
      rm -f "$FAKE/assets/$n" "$FAKE/content/$n"
      [[ -f "$FAKE/upload_fails" ]] && { echo "upload failed" >&2; exit 1; }
      if [[ -f "$FAKE/short_upload" ]]; then echo 1 > "$FAKE/assets/$n"
      else wc -c < "$a" | tr -d ' ' > "$FAKE/assets/$n"; fi
      cp "$a" "$FAKE/content/$n"
    done ;;
  "release download")
    [[ -f "$FAKE/download_error" ]] && { echo "HTTP 502" >&2; exit 1; }
    while [[ $# -gt 0 ]]; do [[ "$1" == --dir ]] && dir="$2"; shift; done
    cp "$FAKE"/content/*.sha256 "$dir"/ ;;
  *) echo "unexpected gh call: $*" >&2; exit 1 ;;
esac
FAKE
chmod +x "$work/bin/gh"

fail() { echo "FAIL: $1" >&2; exit 1; }

setup() {
  export FAKE="$work/fake"; rm -rf "$FAKE" "$work/art"
  mkdir -p "$FAKE/assets" "$FAKE/content" "$work/art"
  echo "$1" > "$FAKE/state"; : > "$FAKE/log"
  echo notes > "$work/notes.md"
  printf 'tarball' > "$work/art/spotuify-v1-linux.tar.gz"
  printf 'sum' > "$work/art/spotuify-v1-linux.tar.gz.sha256"
}
run() {
  PATH="$work/bin:$PATH" \
  PUBLISH_RELEASE_DRAFT_WAIT_ATTEMPTS=1 \
  PUBLISH_RELEASE_DRAFT_WAIT_SECONDS=0 \
  bash "$script" v1 "$work/notes.md" "$@"
}
state() { cat "$FAKE/state"; }

setup absent
run "$work/art" >/dev/null
[[ "$(state)" == published ]] || fail "absent: not published"
grep -q -- 'release create v1 --draft --verify-tag' "$FAKE/log" || fail "absent: not created as draft"
[[ "$(grep -n 'release upload' "$FAKE/log" | cut -d: -f1)" -lt "$(grep -n 'draft=false --latest' "$FAKE/log" | cut -d: -f1)" ]] || fail "publish before upload"
[[ "$(tail -n1 "$FAKE/log")" == *"--draft=false --latest"* ]] || fail "publish is not the last call"

setup draft
run "$work/art" >/dev/null
[[ "$(state)" == published ]] || fail "draft: not published"
! grep -q 'release create' "$FAKE/log" || fail "draft: created duplicate release"

setup draft; touch "$FAKE/upload_fails"
! run "$work/art" >/dev/null 2>&1 || fail "upload failure did not fail"
[[ "$(state)" == draft ]] || fail "upload failure: not left as draft"

setup draft; echo 7 > "$FAKE/assets/spotuify-v1-linux.tar.gz"
run "$work/art" >/dev/null
[[ "$(state)" == published ]] || fail "rerun: not published"
grep -q -- '--clobber' "$FAKE/log" || fail "rerun: missing --clobber"

setup draft; touch "$FAKE/short_upload"
! run "$work/art" >/dev/null 2>&1 || fail "size mismatch did not fail"
[[ "$(state)" == draft ]] || fail "size mismatch: published anyway"

setup published
echo 7 > "$FAKE/assets/spotuify-v1-linux.tar.gz"
echo 3 > "$FAKE/assets/spotuify-v1-linux.tar.gz.sha256"
printf 'sum' > "$FAKE/content/spotuify-v1-linux.tar.gz.sha256"
run "$work/art" >/dev/null
! grep -q 'release upload\|release edit' "$FAKE/log" || fail "published: modified immutable release"

setup published
echo 7 > "$FAKE/assets/spotuify-v1-linux.tar.gz"
echo 3 > "$FAKE/assets/spotuify-v1-linux.tar.gz.sha256"
printf 'other' > "$FAKE/content/spotuify-v1-linux.tar.gz.sha256"
! run "$work/art" >/dev/null 2>&1 || fail "published checksum mismatch did not fail"

setup draft
run >/dev/null
[[ "$(state)" == published ]] || fail "no-artifacts: not published"
grep -q -- '--draft=false --latest=false' "$FAKE/log" || fail "no-artifacts: marked latest"

setup published
run >/dev/null
! grep -q 'release download\|release upload\|release edit' "$FAKE/log" || fail "published no-artifacts: should not download or modify"

setup absent; touch "$FAKE/create_race_draft"
run "$work/art" >/dev/null
[[ "$(state)" == published ]] || fail "create race: not published"
grep -q -- 'release edit v1 --notes-file' "$FAKE/log" || fail "create race: did not adopt competing draft"

setup draft; touch "$FAKE/lookup_error"
! run "$work/art" >/dev/null 2>&1 || fail "lookup error did not fail"
[[ "$(state)" == draft ]] || fail "lookup error: changed state"

setup draft; touch "$FAKE/asset_lookup_error"
! run "$work/art" >/dev/null 2>&1 || fail "asset lookup error did not fail"
[[ "$(state)" == draft ]] || fail "asset lookup error: published anyway"

setup published
echo 7 > "$FAKE/assets/spotuify-v1-linux.tar.gz"
echo 3 > "$FAKE/assets/spotuify-v1-linux.tar.gz.sha256"
touch "$FAKE/download_error"
! run "$work/art" >/dev/null 2>&1 || fail "download error did not fail"

echo "publish_github_release_test: ok"
