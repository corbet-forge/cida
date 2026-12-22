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

# changes <from> <to>: each commit of the range with what it says and which file it takes from
# which content to which. So a file main has changed too is never the same change. Fails when
# it cannot list all of it.
changes() {
  local c list
  list=$(git -C "$dir/repo" rev-list --reverse "$1..$2") && [ -n "$list" ] || return 1
  for c in $list; do
    git -C "$dir/repo" -c log.showSignature=false log -1 --format='commit %an <%ae> %ai%n%B' "$c" &&
      git -C "$dir/repo" diff-tree -r --root --no-commit-id --no-renames --full-index "$c" ||
      return 1
  done
}

# names <log arguments>: the files the commits of a range touch, one per line. -m: merges too.
names() {
  local out
  out=$(git -C "$dir/repo" log -m --no-renames --name-only --format= "$1") || return 1
  printf '%s\n' "$out" | sed '/^$/d'
}

# untouched: main has left every file of the change alone since the reviewed base. A file it
# changed and changed back was touched too.
untouched() {
  local ours theirs
  ours=$(names "$base..$commit") && theirs=$(names "$base..$before") && [ -n "$ours" ] || return 1
  ! printf '%s\n' "$ours" | grep -qxF -f <(printf '%s\n' "$theirs" | sed '/^$/d')
}

# Main moved under the reviewed change. Our own builders' commits are replayed on it, without a
# session, and checked again; anybody else's are never rewritten.
if [ -n "$before" ] && ! git -C "$dir/repo" merge-base --is-ancestor "$before" "$commit" 2>/dev/null; then
  [ "${CIDA_ITEM_MAY_REWRITE:-0}" = 1 ] && [ "$base" != EMPTY ] ||
    refused conflict "main moved to $before, which $commit does not contain"
  [ -z "$(git -C "$dir/repo" rev-list --merges "$base..$commit")" ] ||
    refused conflict "main moved to $before, and a change with a merge is not replayed"
  git -C "$dir/repo" rebase -q --onto "$before" "$base" >> "$log" 2>&1 ||
    refused conflict "main moved to $before and $commit does not apply to it, see $log"
  new=$(git -C "$dir/repo" rev-parse HEAD)
  [ "$new" != "$before" ] || refused conflict "main $before already holds the change of $commit"
  for c in $(git -C "$dir/repo" rev-list "$before..$new"); do
    git -C "$dir/repo" cat-file commit "$c" | grep '^gpgsig' > /dev/null ||
      refused policy "the replayed commit $c is not signed"
  done
  git -C "$dir/repo" push -q "$KEEP" "HEAD:refs/cida/replays/$ID-${new:0:16}" >> "$log" 2>&1 ||
    refused transport "cannot keep the replayed $new, see $log"
  identical=no
  if untouched && was=$(changes "$base" "$commit") && now=$(changes "$before" "$new") &&
    [ "$was" = "$now" ]; then
    identical=yes
  fi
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
