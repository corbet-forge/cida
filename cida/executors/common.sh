# Shared helpers of the executors in this directory (sourced, not run).
#
# Environment (all optional unless marked):
#   CIDA_FORGE_URL   (required) base URL or path of the forge; a repository is $CIDA_FORGE_URL/<org/repo>.git
#   CIDA_WORK_ROOT   clones, logs and the kept commits (default: ~/.local/state/cida/work)
#   CIDA_TRANSPORT_BACKOFF_SECS  pause before reporting a failure that the engine retries at once (default: 60)

WORK_ROOT=${CIDA_WORK_ROOT:-${XDG_STATE_HOME:-$HOME/.local/state}/cida/work}
BACKOFF=${CIDA_TRANSPORT_BACKOFF_SECS:-60}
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

backoff() { sleep "$BACKOFF"; }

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

remove_tree() {
  chmod -R u+w "$1" 2>/dev/null || true
  rm -rf "$1"
}

mkdir -p "$LOGS"
