#!/usr/bin/env bash
# One check on a fresh checkout of the exact commit: the CI jobs the repository declares, else a
# command. Which of the two ran is reported as the check's suite.
#   CIDA_RUNNER_SUITE  program that runs a commit's declared CI jobs (.ci/) the way a runner does,
#                      called as <program> <clone> <commit>: exit 0 passed, 1 a job failed, other
#                      it could not run them (default: runner-suite)
#   CIDA_CHECK_CMD     shell command where the repository declares nothing (default: cargo test)
set -euo pipefail
here=$(dirname "${BASH_SOURCE[0]}")
# shellcheck source=common.sh
. "$here/common.sh"

commit=${CIDA_ITEM_COMMIT_ID:?}
# Set for the one repeat after a file system fault; the tested code must not see it.
repeated=${CIDA_CHECK_AGAIN:-}
unset CIDA_CHECK_AGAIN
mkdir -p "$WORK_ROOT/check"
dir=$(mktemp -d "$WORK_ROOT/check/$ID.XXXXXX")
log=$LOGS/$(basename "$dir").check.log
trap 'remove_tree "$dir"' EXIT
# A checkout that fails says nothing about the commit: not red, run the check again.
fresh_checkout "$dir/repo" "$commit" > "$log" 2>&1 ||
  result outcome failed class transport reason "cannot check out $commit, see $log"

transport() { result outcome failed class transport reason "$1"; }

# Main moved since the review: the change is replayed first, so that it is checked once, on what
# it will land on. Where that cannot be done, the reviewed commit is checked as it is and the
# landing says why it does not publish it.
base=${CIDA_ITEM_BASE_COMMIT:-}
# Only onto the main the engine names as one that can be built on: a check has no token to ask.
green=${CIDA_GREEN_MAIN:-}
if [ -n "$green" ] && [ "${CIDA_ITEM_MAY_REWRITE:-0}" = 1 ] && [ -n "$base" ] && [ "$base" != EMPTY ] &&
  [ -n "${CIDA_FORGE_URL:-}" ] && our_forge; then
  url=$(forge_url)
  if main=$(git ls-remote "$url" refs/heads/main 2>> "$log") && main=${main%%[[:space:]]*} && [ "$main" = "$green" ] &&
    git -C "$dir/repo" fetch -q "$url" refs/heads/main >> "$log" 2>&1 &&
    ! git -C "$dir/repo" merge-base --is-ancestor "$main" "$commit" 2>> "$log" &&
    git -C "$dir/repo" merge-base --is-ancestor "$base" "$main" 2>> "$log"; then
    if replay "$base" "$commit" "$main"; then
      result outcome replayed base_commit "$main" commit_id "$new" identical "$identical"
    fi
    echo "not replayed: $replay_why" >> "$log"
    git -C "$dir/repo" rebase --abort >> "$log" 2>&1 || true
    git -C "$dir/repo" -c advice.detachedHead=false checkout -q --detach "$commit" >> "$log" 2>&1 ||
      transport "cannot check out $commit again, see $log"
  fi
fi

# What the repeat after a file system fault starts with: what this run started with.
first_env=(${CARGO_HOME+"CARGO_HOME=$CARGO_HOME"} ${CARGO_TARGET_DIR+"CARGO_TARGET_DIR=$CARGO_TARGET_DIR"})

# The tested code can write into its cargo home and build output, so each check has new ones, which
# go with it. The account's cargo configuration is copied, not shared. A file it includes by a
# relative path is named by its full one in the copy: from the new home it would not be found.
account_cargo=${CARGO_HOME:-$HOME/.cargo}
export CARGO_HOME=$dir/cargo-home CARGO_TARGET_DIR=$dir/target
mkdir "$CARGO_HOME"
if [ -f "$account_cargo/config.toml" ]; then
  jq -Rrs --arg home "$account_cargo" '
    def full:
      if startswith("/") then .
      elif startswith("../") then ($home | sub("/[^/]*$"; "")) + .[2:]
      else $home + "/" + . end;
    sub("(?<key>(^|\n)[ \t]*include[ \t]*=[ \t]*)(?<list>\\[[^\\]]*\\]|\"[^\"]*\")";
      .key + (.list | gsub("\"(?<path>[^\"]*)\""; "\"" + (.path | full) + "\"")))
  ' "$account_cargo/config.toml" > "$CARGO_HOME/config.toml" ||
    transport "cannot copy the account's cargo configuration"
fi

rc=0
runner=
if git -C "$dir/repo" cat-file -e "$commit:.ci/ccid.toml" 2> /dev/null ||
  git -C "$dir/repo" cat-file -e "$commit:.ci/jobs.json" 2> /dev/null; then
  # Declared checks are never replaced by a command of ours.
  runner=${CIDA_RUNNER_SUITE:-runner-suite}
  suite="declared CI jobs (.ci), run by ${runner##*/}"
  command -v "$runner" > /dev/null || transport "$REPO declares checks and there is no $runner to run them"
  runner=$(command -v "$runner")
  # The runner-suite starts a scope of its own, which would take the checks out of this job's.
  runner_path=$PATH
  grep -q '/cida-admit-[^/]*\.scope' /proc/self/cgroup && runner_path=$here/in-job-scope:$PATH
  PATH=$runner_path RUNNER_SUITE_REPO=$REPO "$runner" "$dir/repo" "$commit" >> "$log" 2>&1 < /dev/null || rc=$?
else
  command=${CIDA_CHECK_CMD:-cargo test}
  suite="no CI declared; ran $command"
  (without_logins && cd "$dir/repo" && bash -c "$command" < /dev/null) >> "$log" 2>&1 || rc=$?
fi
echo "check exited $rc ($suite)" >> "$log"
[ "$rc" -eq 0 ] && result outcome green suite "$suite"
# A fault of the file system says nothing about the commit: the check is repeated once, on a new
# checkout, and after a second one it waits for a person.
if grep -qE 'Input/output error|\(os error 5\)' "$log"; then
  [ -z "$repeated" ] || result outcome held reason "file system fault (Input/output error) in two checks in a row, see $log"
  echo "file system fault (Input/output error): the check is repeated" >> "$log"
  remove_tree "$dir"
  unset CARGO_HOME CARGO_TARGET_DIR
  exec env "${first_env[@]}" CIDA_CHECK_AGAIN=1 bash "${BASH_SOURCE[0]}"
fi
[ "$rc" -le 1 ] || [ -z "$runner" ] || transport "the declared checks could not run (exit $rc), see $log"
result outcome red log "$log" suite "$suite"
