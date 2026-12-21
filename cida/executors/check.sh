#!/usr/bin/env bash
# One check: the configured command on a fresh checkout of the exact commit.
#   CIDA_CHECK_CMD  shell command (default: cargo test)
set -euo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

commit=${CIDA_ITEM_COMMIT_ID:?}
mkdir -p "$WORK_ROOT/check"
dir=$(mktemp -d "$WORK_ROOT/check/$ID.XXXXXX")
log=$LOGS/$(basename "$dir").check.log
trap 'remove_tree "$dir"' EXIT
# A checkout that fails says nothing about the commit: not red, run the check again.
fresh_checkout "$dir/repo" "$commit" > "$log" 2>&1 ||
  result outcome failed class transport reason "cannot check out $commit, see $log"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$WORK_ROOT/target-check/$REPO}
rc=0
(cd "$dir/repo" && bash -c "${CIDA_CHECK_CMD:-cargo test}" < /dev/null) >> "$log" 2>&1 || rc=$?
echo "check exited $rc" >> "$log"
[ "$rc" -eq 0 ] && result outcome green
result outcome red log "$log"
