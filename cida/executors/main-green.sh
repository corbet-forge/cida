#!/usr/bin/env bash
# The "may this main be built on?" question, asked by the dispatcher before a check: prints the
# commit of the forge's main where the landing would take it (green, or the red commit the work
# repairs) and exits 0; else no.
set -uo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

our_forge || exit 2
url=$(forge_url)
main=$(git ls-remote "$url" refs/heads/main) || exit 2
main=${main%%[[:space:]]*}
[ -n "$main" ] || exit 1
# A main that has not moved is not replayed onto: nothing to ask.
[ "$main" != "${CIDA_ITEM_BASE_COMMIT:-}" ] || exit 1
keep_repo || exit 2
ref=refs/cida-probe/$$
git -C "$KEEP" fetch -q "$url" "+refs/heads/main:$ref" || exit 2
ci=0
# What a command of one's own says is not the answer: only the commit goes to stdout.
main_ci "$main" "$KEEP" >&2 || ci=$?
git -C "$KEEP" update-ref -d "$ref"
[ "$ci" = 1 ] && [ "${CIDA_ITEM_REPAIRS:-}" = "$main" ] && ci=0
[ "$ci" = 0 ] || exit 1
printf '%s\n' "$main"
