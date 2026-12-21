#!/usr/bin/env bash
# The "kept?" question: does CIDA_ITEM_COMMIT_REF hold CIDA_ITEM_COMMIT_ID in the kept commits?
# Exit 0 yes, 1 no.
set -uo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

[ "$(git -C "$KEEP" rev-parse -q --verify "${CIDA_ITEM_COMMIT_REF:?}^{commit}")" = "${CIDA_ITEM_COMMIT_ID:?}" ]
