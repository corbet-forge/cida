# Shared helpers of the executors in this directory (sourced, not run).
#
# Environment (all optional unless marked):
#   CIDA_FORGE_URL   (required) base URL or path of the forge; a repository is $CIDA_FORGE_URL/<org/repo>.git
#   CIDA_WORK_ROOT   clones, logs and the kept commits (default: ~/.local/state/cida/work)
#
# No script waits before reporting a failure: the engine spaces the retries.

# The forge token is for reading main's CI status and nothing else: it leaves the environment here,
# so no session, check or publishing command started by these scripts inherits it.
# The dispatcher hands a landing the token on stdin, so that no environment on the way holds it.
forge_token=${CIDA_FORGE_TOKEN:-}
if [ "${CIDA_FORGE_TOKEN_STDIN:-}" = 1 ]; then
  IFS= read -r forge_token || true
fi
unset CIDA_FORGE_TOKEN CIDA_FORGE_TOKEN_STDIN

WORK_ROOT=${CIDA_WORK_ROOT:-${XDG_STATE_HOME:-$HOME/.local/state}/cida/work}
REPO=${CIDA_ITEM_REPO:?}
ID=${CIDA_ITEM_ID:?}
KEEP=$WORK_ROOT/keep/$REPO.git
LOGS=$WORK_ROOT/logs

forge_url() {
  : "${CIDA_FORGE_URL:?CIDA_FORGE_URL must name the forge}"
  printf '%s/%s.git' "${CIDA_FORGE_URL%/}" "$REPO"
}

# result key value [key value ...]: write the verdict file and stop.
result() {
  local args=() filter='{}' n=0
  while [ $# -gt 0 ]; do
    args+=(--arg "v$n" "$2")
    filter+=" + {\"$1\": \$v$n}"
    shift 2
    n=$((n + 1))
  done
  jq -n "${args[@]}" "$filter" > "$CIDA_RESULT_FILE.tmp"
  mv "$CIDA_RESULT_FILE.tmp" "$CIDA_RESULT_FILE"
  exit 0
}

# Which work may go to a Claude session: the slice's zone, asked before anything starts. Anything
# else holds the item for a person; it is not a failed attempt.
zone_gate() {
  case ${CIDA_ITEM_ZONE:-} in
    public | private) ;;
    *) result outcome held reason "zone '${CIDA_ITEM_ZONE:-unset}': only public and private work may go to a Claude session" ;;
  esac
}

# claude_session <dir> <prompt-file> <out.json> <err> <args...>: one new headless session in <dir>.
# A session started from inside another Claude Code session must not inherit its identity.
claude_session() {
  local dir=$1 prompt=$2 out=$3 err=$4
  shift 4
  (
    cd "$dir"
    unset CLAUDECODE CLAUDE_CODE_SESSION_ID CLAUDE_CODE_CHILD_SESSION CLAUDE_CODE_ENTRYPOINT \
      CLAUDE_CODE_MESSAGING_SOCKET CLAUDE_CODE_MESSAGING_TOKEN CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS CLAUDE_EFFORT
    exec "${CIDA_CLAUDE_CMD:-claude}" -p --output-format json --strict-mcp-config "$@" < "$prompt"
  ) > "$out" 2> "$err"
}

# The bare repository that keeps every built commit under refs/cida/ (never a forge).
keep_repo() {
  [ ! -d "$KEEP" ] || return 0
  mkdir -p "$(dirname "$KEEP")"
  # Made aside and moved into place: two jobs starting at once never see half a repository.
  git init -q --bare "$KEEP.new.$$"
  mv -T "$KEEP.new.$$" "$KEEP" 2> /dev/null || rm -rf "$KEEP.new.$$"
  [ -d "$KEEP" ]
}

# fresh_checkout <dir> <commit>: a new clone of the kept commits, detached at exactly <commit>.
fresh_checkout() {
  git init -q "$1" &&
    # No collection in the background: it would still be writing when the checkout is removed.
    git -C "$1" config gc.auto 0 && git -C "$1" config maintenance.auto false &&
    git -C "$1" fetch -q "$KEEP" '+refs/cida/*:refs/cida/*' &&
    git -C "$1" -c advice.detachedHead=false checkout -q --detach "$2" &&
    [ "$(git -C "$1" rev-parse HEAD)" = "$2" ]
}

# contained <commit> <url>: is the commit part of the forge's main now? 0 yes, 1 no, 2 unknown.
contained() {
  local commit=$1 url=$2 ref=refs/cida-probe/$$ main rc=0
  main=$(git ls-remote "$url" refs/heads/main) || return 2
  main=${main%%[[:space:]]*}
  [ -n "$main" ] || return 1
  [ "$main" != "$commit" ] || return 0
  keep_repo
  git -C "$KEEP" fetch -q "$url" "+refs/heads/main:$ref" || return 2
  git -C "$KEEP" merge-base --is-ancestor "$commit" "$ref" 2>/dev/null || rc=$?
  git -C "$KEEP" update-ref -d "$ref"
  case $rc in
    0) return 0 ;;
    1) return 1 ;;
  esac
  # Not an ancestor question: without the commit here, a fetched main cannot contain it.
  git -C "$KEEP" cat-file -e "$commit^{commit}" 2>/dev/null && return 2
  return 1
}

# main_ci <sha>: is main's own CI red at this commit? 0 not red, 1 red, 2 unknown.
#   CIDA_MAIN_CI_CMD  shell command that answers it, given CIDA_ITEM_REPO and CIDA_MAIN_COMMIT
# Without it the forge's commit status is read (CIDA_FORGE_TOKEN if it needs one). A forge that is
# a directory has no CI.
main_ci() {
  local rc=0 out
  if [ -n "${CIDA_MAIN_CI_CMD:-}" ]; then
    CIDA_MAIN_COMMIT=$1 CIDA_FORGE_TOKEN=$forge_token bash -c "$CIDA_MAIN_CI_CMD" < /dev/null || rc=$?
    [ "$rc" -le 1 ] || rc=2
    return "$rc"
  fi
  case ${CIDA_FORGE_URL:-} in
    http://* | https://*) ;;
    *) return 0 ;;
  esac
  # The token goes in on stdin, never on a command line.
  out=$(if [ -n "$forge_token" ]; then printf 'header = "Authorization: token %s"\n' "$forge_token"; fi |
    curl -q --config - -fsS -m 30 "${CIDA_FORGE_URL%/}/api/v1/repos/$REPO/commits/$1/status") || return 2
  case $(jq -r '.state // ""' <<< "$out") in
    failure | error) return 1 ;;
  esac
  return 0
}

# Cleaning up never changes a job's verdict: a failing command in an EXIT trap would.
remove_tree() {
  chmod -R u+w "$1" 2>/dev/null || true
  rm -rf "$1" || echo "cida: could not remove $1" >&2
}

mkdir -p "$LOGS"
