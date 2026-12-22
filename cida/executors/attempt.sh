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
zone_gate
forge_gate

url=$(forge_url)
mkdir -p "$WORK_ROOT/attempts"
dir=$(mktemp -d "$WORK_ROOT/attempts/$ID.XXXXXX")
clone=$dir/repo
git clone -q "$url" "$clone" 2> "$dir/clone.err" || transport "clone failed: $(tail -n 5 "$dir/clone.err")"
keep_repo
# Also when stopped half way: the sources and build output do not stay behind.
trap 'remove_tree "$clone/.cida"; remove_tree "$clone/.cargo-home"' EXIT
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
  # A commit a person made is never rewritten: the slice waits for that person.
  [ "${CIDA_ITEM_MAY_REWRITE:-0}" = 1 ] ||
    result outcome held scope slice reason "main moved, and $start was not built by one of our builders: it is not rebased without a person"
fi

if [ -n "$start" ]; then
  git -C "$clone" checkout -q -B cida-work "$start" || build_failure "start commit $start is not available"
else
  git -C "$clone" symbolic-ref HEAD refs/heads/cida-work
fi

# The builder gets no address to publish to: no remote, nothing under .git that names the forge or
# the kept commits. origin/main stays as a plain ref to compare and rebase with.
git -C "$clone" remote remove origin
[ -z "$main" ] || git -C "$clone" update-ref refs/remotes/origin/main "$main"
rm -rf "$clone/.git/FETCH_HEAD" "$clone/.git/logs"

# The dependencies' sources, inside the checkout, because the file tools cannot leave it: a cargo
# home of the builder's own. The builder can change what is in it and git would not show that, so
# the check builds with a new one of its own, not this one.
# The checkout may hold a builder's commit, and cargo and rustup take the programs they run from the
# directory they start in: they start outside it.
# A cargo home the commit brings along would configure the cargo below as well.
[ ! -e "$clone/.cargo-home" ] && [ ! -L "$clone/.cargo-home" ] ||
  build_failure "the repository tracks .cargo-home, which is the builder's cargo home: take it out of the history's tip"
export CARGO_HOME=$clone/.cargo-home
printf '/.cida/\n/.cargo-home/\n' >> "$clone/.git/info/exclude"
fetched=
if [ -f "$clone/Cargo.lock" ]; then
  if (cd "$dir" && cargo fetch -q --locked --manifest-path "$clone/Cargo.toml" > /dev/null 2> "$dir/fetch.err"); then
    fetched=1
  fi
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
  [ -z "$fetched" ] || echo "The sources of the dependencies are under .cargo-home/registry/src, for reading only. A search from the top passes over that directory: name it."
  echo "Leave the working tree clean. Do not push; publishing is not your step. Stay inside this directory."
  echo "If the repository has a CLAUDE.md, AGENTS.md or .agent/AGENT.md, read it first and follow it."
  echo "When you are done, say in a few lines what you did, or why you could not."
} > "$prompt"

# Build output stays inside the checkout too (a sandboxed cargo may write nowhere else).
export CARGO_TARGET_DIR=$clone/.cida/target
# Confined: the account's settings, hooks, plugins, memory and instruction files stay out, and the
# file tools cannot leave the checkout. Bash stays, because --tools names it.
args=(--safe-mode --restricted --tools "Read,Edit,Write,Glob,Grep,Bash" --model "$model" --effort "$effort" --permission-mode acceptEdits)
[ -n "$allowed_tools" ] && args+=(--allowedTools "$allowed_tools")
# --pathspec-from-file prints the first line of any file it is given.
args+=(--disallowedTools "Bash(git push:*)" "Bash(git * --pathspec-from-file*)" "Bash(git * --pathspec-from-file=*)")

session=$LOGS/$(basename "$dir").session.json
errlog=$LOGS/$(basename "$dir").session.err
rc=0
claude_session "$clone" "$prompt" "$session" "$errlog" "${args[@]}" || rc=$?
remove_tree "$clone/.cida"
remove_tree "$clone/.cargo-home"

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

# From here on no git runs inside the builder's checkout: its hooks, configuration and filters are
# the builder's to write. The commit is fetched by its id into a repository of the engine's own,
# and everything is read from that.
own=$dir/own
# What reads it does so with an empty configuration, so that no filter, monitor or hook can be named.
blind() { GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null git "$@"; }
head=$(blind ls-remote "$clone" HEAD 2> "$dir/own.err" | cut -f1 || true)
[ -n "$head" ] || build_failure "no commit: $words"
git init -q "$own"
git -C "$own" fetch -q --no-tags "$KEEP" '+refs/cida/*:refs/cida/*'
git -C "$own" fetch -q --no-tags "$url" '+refs/heads/*:refs/remotes/origin/*' 2>> "$dir/own.err" ||
  transport "clone failed: $(tail -n 5 "$dir/own.err")"
blind -C "$own" -c core.hooksPath=/dev/null fetch -q --no-tags --no-recurse-submodules "$clone" "$head" 2>> "$dir/own.err" ||
  build_failure "cannot read commit $head from the checkout: $(tail -n 5 "$dir/own.err")"
if [ -n "$start" ]; then
  new=$(git -C "$own" rev-list --count "$start..$head")
  [ "$new" -gt 0 ] || build_failure "no commit: $words"
  [ "${CIDA_ITEM_MAY_REWRITE:-0}" = 1 ] || git -C "$own" merge-base --is-ancestor "$start" "$head" ||
    build_failure "the builder rewrote $start, which is not one of our builders' commits"
fi
range=$head
if [ -n "$base" ]; then
  git -C "$own" merge-base --is-ancestor "$base" "$head" || build_failure "work does not descend from $base: $words"
  range=$base..$head
fi
# What the files of the checkout differ in from the commit, seen with the engine's own settings.
printf '/.cida/\n/.cargo-home/\n' >> "$own/.git/info/exclude"
git -C "$own" update-ref HEAD "$head"
git -C "$own" read-tree "$head"
dirty=$(blind --git-dir="$own/.git" --work-tree="$clone" -c core.fsmonitor=false -c core.hooksPath=/dev/null \
  status --porcelain --ignore-submodules=all | head -n 10 || true)
[ -z "$dirty" ] || build_failure "working tree not clean: $dirty"
for c in $(git -C "$own" rev-list "$range"); do
  header=$(git -C "$own" cat-file commit "$c")
  case ${header%%$'\n\n'*} in
    *$'\ngpgsig'*) ;;
    *) build_failure "commit $c is not signed" ;;
  esac
  [ "$(git -C "$own" log -1 --format=%G? "$c" 2>/dev/null)" != B ] || build_failure "commit $c has a bad signature"
done

# A new name for every attempt and commit: nothing kept is ever overwritten.
ref=refs/cida/attempts/$ID-${head:0:16}
git -C "$own" push -q "$KEEP" "$head:$ref" || build_failure "could not keep commit $head"
remove_tree "$dir"
result outcome passed commit_id "$head" commit_ref "$ref" base_commit "${base:-EMPTY}" \
  builder "$model" builder_maker anthropic \
  builder_session "$(jq -r '.session_id // empty' "$session" 2>/dev/null || true)"
