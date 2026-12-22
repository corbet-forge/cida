#!/usr/bin/env bash
# The "landed?" question: is CIDA_ITEM_COMMIT_ID part of the forge's main now?
# Exit 0 yes, 1 no, anything else unknown.
set -uo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

# Unknown, not "no", where the repository is not on the forge set up here.
our_forge || exit 2
rc=0
contained "${CIDA_ITEM_COMMIT_ID:?}" "$(forge_url)" || rc=$?
exit "$rc"
