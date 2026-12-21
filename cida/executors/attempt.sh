#!/usr/bin/env bash
# One builder attempt: a fresh clone, one headless Claude Code session, and the commit kept under
# a ref of its own. Options come from the executors file:
#   --model-standard <id> --model-stronger <id> --effort <level> --allowed-tools <list>
# CIDA_CLAUDE_CMD overrides the program (default: claude).
set -euo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

model_standard=claude-sonnet-5-6
model_stronger=claude-opus-5-6
effort=medium
allowed_tools=
while [ $# -gt 0 ]; do
  case $1 in
    --model-standard) model_standard=$2 ;;
    --model-stronger) model_stronger=$2 ;;
    --effort) effort=$2 ;;
    --allowed-tools) allowed_tools=$2 ;;
    *) echo "attempt.sh: unknown option $1" >&2; exit 2 ;;
  esac
  shift 2
done
model=$model_standard
[ "${CIDA_ITEM_TIER:-}" = stronger ] && model=$model_stronger

transport() { result outcome failed class transport reason "$1"; }
build_failure() { result outcome failed class build reason "$1"; }

url=$(forge_url)
mkdir -p "$WORK_ROOT/attempts"
dir=$(mktemp -d "$WORK_ROOT/attempts/$ID.XXXXXX")
clone=$dir/repo
git clone -q "$url" "$clone" 2> "$dir/clone.err" || transport "clone failed: $(tail -n 5 "$dir/clone.err")"
# The builder gets no way to publish through the clone: landing is the only step that does.
git -C "$clone" remote set-url --push origin disabled:no-push
keep_repo
git -C "$clone" fetch -q "$KEEP" '+refs/cida/*:refs/cida/*'
main=$(git -C "$clone" rev-parse -q --verify refs/remotes/origin/main || true)

# Every attempt is based on main as it is now; it must hold what was landed for this slice.
base=$main
for c in ${CIDA_ITEM_REQUIRED_COMMITS:-}; do
  git -C "$clone" merge-base --is-ancestor "$c" "${base:-HEAD}" 2>/dev/null ||
    transport "main does not contain the required commit $c yet"
done
start=${CIDA_ITEM_START_COMMIT:-}
rebase_onto=
if [ -z "$start" ]; then
  start=$base
elif [ -n "$base" ] && ! git -C "$clone" merge-base --is-ancestor "$base" "$start"; then
  # Repair: continue from the reviewed tip; main moved meanwhile, so rebase onto it.
  rebase_onto=$base
fi

if [ -n "$start" ]; then
  git -C "$clone" checkout -q -B cida-work "$start" || build_failure "start commit $start is not available"
else
  git -C "$clone" symbolic-ref HEAD refs/heads/cida-work
fi

# A log attached by a failed check or landing: its text, and the end of the file it names.
attached_log() {
  printf '%s\n' "$CIDA_ITEM_ATTACHED_LOG"
  if [ -f "$CIDA_ITEM_ATTACHED_LOG" ]; then
    echo
    echo "Last lines of that file:"
    tail -n 150 "$CIDA_ITEM_ATTACHED_LOG" | tail -c 30000
  fi
}

prompt=$dir/prompt.txt
{
  echo "You are the builder for one slice of work in the repository checked out in the current directory."
  echo
  echo "Task: ${CIDA_ITEM_TITLE:-}"
  echo
  printf '%s\n' "${CIDA_ITEM_BRIEF:-}"
  if [ -n "${CIDA_ITEM_ATTACHED_REVIEW:-}" ]; then
    echo
    echo "A reviewer asked for changes to the work already committed here. Address this review:"
    printf '%s\n' "$CIDA_ITEM_ATTACHED_REVIEW"
  fi
  if [ -n "${CIDA_ITEM_ATTACHED_LOG:-}" ]; then
    echo
    echo "The work already committed here failed a later step. Repair it. Log:"
    attached_log
  fi
  if [ -n "$rebase_onto" ]; then
    echo
    echo "The target branch has moved. First rebase the current branch onto origin/main (git rebase origin/main), resolving conflicts."
  fi
  echo
  echo "Rules: commit your work with git (small commits, with the configured identity and signing; no AI attribution)."
  echo "Leave the working tree clean. Do not push; publishing is not your step. Stay inside this directory."
  echo "If the repository has a CLAUDE.md, AGENTS.md or .agent/AGENT.md, read it first and follow it."
  echo "When you are done, say in a few lines what you did, or why you could not."
} > "$prompt"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$WORK_ROOT/target/$REPO}
# The account's own settings, hooks, plugins, memory and instruction files stay out of the session.
args=(--safe-mode --setting-sources '' --model "$model" --effort "$effort" --permission-mode acceptEdits)
[ -n "$allowed_tools" ] && args+=(--allowedTools "$allowed_tools")
args+=(--disallowedTools "Bash(git push:*)")

session=$LOGS/$(basename "$dir").session.json
errlog=$LOGS/$(basename "$dir").session.err
rc=0
claude_session "$clone" "$prompt" "$session" "$errlog" "${args[@]}" || rc=$?

words=$(jq -r '.result // empty' "$session" 2>/dev/null | tail -c 2000 || true)
is_error=$(jq -r '.is_error // false' "$session" 2>/dev/null || true)
api_status=$(jq -r '.api_error_status // empty' "$session" 2>/dev/null || true)
[ -n "$words" ] || words=$(cat "$session" "$errlog" 2>/dev/null | tail -c 2000)

# Only a session that itself failed is classified as a provider problem; its words alone never are.
if [ "$rc" -ne 0 ] || [ "$is_error" = true ]; then
  if [ -n "$api_status" ] || printf '%s' "$words" | grep -qiE \
    'API Error|rate.?limit|usage limit|hit your .*limit|quota|credit balance|overloaded|invalid api key|authentication|/login|not logged in|ECONN|ETIMEDOUT|ENOTFOUND|connection error|fetch failed'; then
    transport "session failed (exit $rc): $words"
  fi
  build_failure "session failed (exit $rc): $words"
fi

head=$(git -C "$clone" rev-parse -q --verify HEAD || true)
[ -n "$head" ] || build_failure "no commit: $words"
if [ -n "$start" ]; then
  new=$(git -C "$clone" rev-list --count "$start..$head")
  [ "$new" -gt 0 ] || build_failure "no commit: $words"
fi
range=$head
if [ -n "$base" ]; then
  git -C "$clone" merge-base --is-ancestor "$base" "$head" || build_failure "work does not descend from $base: $words"
  range=$base..$head
fi
dirty=$(git -C "$clone" status --porcelain | head -n 10 || true)
[ -z "$dirty" ] || build_failure "working tree not clean: $dirty"
for c in $(git -C "$clone" rev-list "$range"); do
  header=$(git -C "$clone" cat-file commit "$c")
  case ${header%%$'\n\n'*} in
    *$'\ngpgsig'*) ;;
    *) build_failure "commit $c is not signed" ;;
  esac
  [ "$(git -C "$clone" log -1 --format=%G? "$c" 2>/dev/null)" != B ] || build_failure "commit $c has a bad signature"
done

# A new name for every attempt and commit: nothing kept is ever overwritten.
ref=refs/cida/attempts/$ID-${head:0:16}
git -C "$clone" push -q "$KEEP" "$head:$ref" || build_failure "could not keep commit $head"
remove_tree "$dir"
result outcome passed commit_id "$head" commit_ref "$ref" base_commit "${base:-EMPTY}" \
  builder "$model" builder_maker anthropic \
  builder_session "$(jq -r '.session_id // empty' "$session" 2>/dev/null || true)"
