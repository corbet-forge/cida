#!/usr/bin/env bash
# One review: the exact base..tip in a read-only fresh checkout, given to the reviewer command.
#   CIDA_REVIEW_CMD    (required) shell command; runs inside the checkout, gets the request on stdin,
#                      CIDA_REVIEW_BASE and CIDA_REVIEW_TIP in its environment; the first line it
#                      prints must be LAND or FIX
#   CIDA_REVIEW_NAME   (required) who reviews
#   CIDA_REVIEW_MAKER  (required) who made the reviewer; the ledger refuses the builder's own maker
set -euo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

invalid() {
  backoff
  result outcome invalid reason "$1"
}
[ -n "${CIDA_REVIEW_CMD:-}" ] && [ -n "${CIDA_REVIEW_NAME:-}" ] && [ -n "${CIDA_REVIEW_MAKER:-}" ] ||
  invalid "no reviewer configured (CIDA_REVIEW_CMD, CIDA_REVIEW_NAME, CIDA_REVIEW_MAKER)"

base=${CIDA_ITEM_BASE_COMMIT:?}
tip=${CIDA_ITEM_TIP_COMMIT:?}
mkdir -p "$WORK_ROOT/review"
dir=$(mktemp -d "$WORK_ROOT/review/$ID.XXXXXX")
co=$dir/repo
trap 'remove_tree "$dir"' EXIT
fresh_checkout "$co" "$tip" || invalid "cannot check out $tip"
if [ "$base" != EMPTY ]; then
  git -C "$co" merge-base --is-ancestor "$base" "$tip" || invalid "$base is not an ancestor of $tip"
  from=$base
else
  from=$(git -C "$co" hash-object -t tree /dev/null)
fi
actual=$(git -C "$co" rev-parse HEAD)

prompt=$dir/request.txt
{
  echo "Review the change $base..$tip in the repository in the current directory (read-only)."
  echo "Your first line must be exactly LAND or FIX. After FIX, say what has to change."
  echo
  echo "Task: ${CIDA_ITEM_TITLE:-}"
  printf '%s\n' "${CIDA_ITEM_BRIEF:-}"
  echo
  echo "Diff (cut after 60000 bytes; the full one is: git diff $from $tip):"
  git -C "$co" diff --no-ext-diff "$from" "$tip" | head -c 60000 || true
} > "$prompt"
chmod -R a-w "$co"

out=$LOGS/$(basename "$dir").review.txt
rc=0
(cd "$co" && CIDA_REVIEW_BASE=$base CIDA_REVIEW_TIP=$tip bash -c "$CIDA_REVIEW_CMD" < "$prompt") > "$out" 2> "$out.err" || rc=$?
[ "$rc" -eq 0 ] || invalid "reviewer command exited $rc, see $out.err"
[ "$(git --no-optional-locks -C "$co" rev-parse HEAD)" = "$actual" ] &&
  [ -z "$(git --no-optional-locks -C "$co" status --porcelain)" ] || invalid "the reviewer changed the checkout"

verdict=$(head -n 1 "$out" | tr -d '\r' | sed 's/[[:space:]]*$//')
case $verdict in
  LAND)
    result outcome land reviewer "$CIDA_REVIEW_NAME" reviewer_maker "$CIDA_REVIEW_MAKER" \
      reviewed_base "$base" reviewed_tip "$actual" ;;
  FIX)
    result outcome fix reviewer "$CIDA_REVIEW_NAME" reviewer_maker "$CIDA_REVIEW_MAKER" \
      feedback "$(head -c 30000 "$out")" ;;
  *) invalid "first line is neither LAND nor FIX, see $out" ;;
esac
