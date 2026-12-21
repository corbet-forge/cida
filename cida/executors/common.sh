# Shared helpers of the executors in this directory (sourced, not run).
#
# Environment (all optional unless marked):
#   CIDA_FORGE_URL   (required) base URL or path of the forge; a repository is $CIDA_FORGE_URL/<org/repo>.git
#   CIDA_WORK_ROOT   clones, logs and the kept commits (default: ~/.local/state/cida/work)
#
# No script waits before reporting a failure: the engine spaces the retries.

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
  mkdir -p "$(dirname "$KEEP")"
  [ -d "$KEEP" ] || git init -q --bare "$KEEP"
}

# fresh_checkout <dir> <commit>: a new clone of the kept commits, detached at exactly <commit>.
fresh_checkout() {
  git init -q "$1" &&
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

remove_tree() {
  chmod -R u+w "$1" 2>/dev/null || true
  rm -rf "$1"
}

mkdir -p "$LOGS"
