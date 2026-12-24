#!/usr/bin/env bash
# One landing: the only step that changes a remote. "Landed" means the remote's main was read
# back and contains the commit; anything else is a refusal with its reason.
#   CIDA_LAND_CMD  shell command that publishes; runs in a fresh checkout of the commit with
#                  CIDA_LAND_URL and CIDA_ITEM_COMMIT_ID set (default: a fast-forward git push)
set -euo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

commit=${CIDA_ITEM_COMMIT_ID:?}
url=$(forge_url)
forge_gate
refused() {
  result outcome refused refusal "$1" reason "$2"
}
main_now() {
  local out
  out=$(git ls-remote "$url" refs/heads/main) || return 1
  printf '%s' "${out%%[[:space:]]*}"
}

before=$(main_now) || refused transport "cannot read main of $REPO"
! contained "$commit" "$url" || result outcome landed commit_id "$commit"

mkdir -p "$WORK_ROOT/landing"
dir=$(mktemp -d "$WORK_ROOT/landing/$ID.XXXXXX")
log=$LOGS/$(basename "$dir").landing.log
trap 'remove_tree "$dir"' EXIT
if ! fresh_checkout "$dir/repo" "$commit" > "$log" 2>&1; then
  # A commit that is no longer kept cannot be published by waiting: it is built again.
  if [ ! -e "$KEEP" ] ||
    { git -C "$KEEP" rev-parse --git-dir > /dev/null 2>&1 && ! git -C "$KEEP" cat-file -e "$commit^{commit}" 2> /dev/null; }; then
    refused lost "the reviewed commit $commit is no longer kept in $KEEP"
  fi
  refused transport "cannot check out $commit, see $log"
fi
if [ -n "$before" ]; then
  git -C "$dir/repo" fetch -q "$url" refs/heads/main >> "$log" 2>&1 || refused transport "cannot fetch main of $REPO, see $log"
fi
# Lands only on a green main; a wait, not a fault of this commit. The one exception: work marked as
# repairing a red commit lands on exactly that commit while it is red.
if [ -n "$before" ]; then
  ci=0
  main_ci "$before" "$dir/repo" || ci=$?
  [ "$ci" = 1 ] && [ "${CIDA_ITEM_REPAIRS:-}" = "$before" ] && ci=0
  [ "$ci" = 0 ] || refused transport "main of $REPO $ci_why at $before; the queue waits"
fi

# Only the reviewed range is published: main must hold its base already.
base=${CIDA_ITEM_BASE_COMMIT:-}
if [ "$base" = EMPTY ]; then
  [ -z "$before" ] || refused conflict "$commit was reviewed for an empty repository, but main is $before"
elif [ -z "$before" ] || ! git -C "$dir/repo" merge-base --is-ancestor "$base" "$before" 2>/dev/null; then
  refused conflict "main (${before:-absent}) does not contain the reviewed base ${base:-unknown}: publishing $commit would publish more than was reviewed"
fi

# Main moved under the reviewed change. Our own builders' commits are replayed on it, without a
# session, and checked again; anybody else's are never rewritten.
if [ -n "$before" ] && ! git -C "$dir/repo" merge-base --is-ancestor "$before" "$commit" 2>/dev/null; then
  replay "$base" "$commit" "$before" || refused "$replay_refusal" "$replay_why"
  result outcome replayed base_commit "$before" commit_id "$new" identical "$identical"
fi

rc=0
(
  cd "$dir/repo"
  export CIDA_LAND_URL=$url
  if [ -n "${CIDA_LAND_CMD:-}" ]; then
    bash -c "$CIDA_LAND_CMD"
  else
    git push "$url" "$commit:refs/heads/main"
  fi
) >> "$log" 2>&1 < /dev/null || rc=$?

after=$(main_now) || refused transport "cannot read main of $REPO back after publishing (exit $rc), see $log"
! contained "$commit" "$url" || result outcome landed commit_id "$commit"
[ "$after" = "$before" ] || refused conflict "main is $after after publishing $commit (exit $rc), see $log"
if grep -qiE 'could not (read from|resolve)|unable to access|connection (refused|reset|timed out)|early EOF' "$log"; then
  refused transport "publishing failed (exit $rc), see $log"
fi
refused policy "main is still ${before:-absent} after publishing (exit $rc): $(tail -c 2000 "$log")"
