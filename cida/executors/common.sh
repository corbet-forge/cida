# Shared helpers of the executors in this directory (sourced, not run).
#
# Environment (all optional unless marked):
#   CIDA_FORGE_URL   (required) base URL or path of the forge; a repository is $CIDA_FORGE_URL/<org/repo>.git.
#                    The ledger names it <forge host>/<org>/<repo>; the host must be this URL's
#   CIDA_WORK_ROOT   clones, logs and the kept commits (default: ~/.local/state/cida/work)
#
# No script waits before reporting a failure: the engine spaces the retries.

# The forge token is for reading main's CI status and nothing else. The dispatcher hands it to a
# landing on stdin, so that no environment on the way ever holds it.
forge_token=
if [ "${CIDA_FORGE_TOKEN_STDIN:-}" = 1 ]; then
  IFS= read -r forge_token || true
fi
unset CIDA_FORGE_TOKEN CIDA_FORGE_TOKEN_STDIN

WORK_ROOT=${CIDA_WORK_ROOT:-${XDG_STATE_HOME:-$HOME/.local/state}/cida/work}
# The ledger's name without its forge host, where it has one: what the forge is asked for.
REPO=${CIDA_ITEM_REPO:?}
REPO_HOST=
case $REPO in */*/*) REPO_HOST=${REPO%%/*} REPO=${REPO#*/} ;; esac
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

# Whether the repository is on the forge set up here: one of another forge is never taken for the
# one of the same name. A forge that is a directory has no host to compare.
forge_host=
our_forge() {
  case ${CIDA_FORGE_URL:-} in
    http://* | https://*) ;;
    *) return 0 ;;
  esac
  # Without the login an address may carry.
  forge_host=${CIDA_FORGE_URL#*://}
  forge_host=${forge_host%%/*}
  forge_host=${forge_host##*@}
  forge_host=${forge_host,,}
  [ -z "$REPO_HOST" ] || [ "$REPO_HOST" = "$forge_host" ]
}

# Asked before anything goes to the forge.
forge_gate() {
  our_forge || result outcome held reason "$CIDA_ITEM_REPO is not on the forge of CIDA_FORGE_URL ($forge_host)"
}

# without_logins: for a subshell that runs code a worker wrote. Git there keeps the
# identity and the signing and knows no credential helper, no prompt and no ssh, so that a push or a
# `git credential` finds no login. It does not stop code that goes and reads the account's files.
without_logins() {
  local file key value
  mkdir -p "$WORK_ROOT"
  file=$(mktemp "$WORK_ROOT/session-gitconfig.XXXXXX")
  for key in user.name user.email user.signingkey commit.gpgsign gpg.format gpg.program \
    gpg.ssh.program gpg.ssh.allowedsignersfile; do
    value=$(cd "$WORK_ROOT" && git config --get "$key") || continue
    git config --file "$file" "$key" "$value"
  done
  # One file for all jobs, replaced whole: none are left behind.
  mv -f "$file" "$WORK_ROOT/session-gitconfig"
  file=$WORK_ROOT/session-gitconfig
  export GIT_CONFIG_GLOBAL=$file GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
    GIT_ASKPASS=/bin/false SSH_ASKPASS=/bin/false GIT_SSH_COMMAND=/bin/false
  unset GH_TOKEN GITHUB_TOKEN FORGEJO_TOKEN GITEA_TOKEN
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

# main_ci <sha> <repository holding it>: may something land on top of this commit of main? 0 yes,
# 1 it is red, 2 wait; ci_why says which. Where the commit declares CI (.ci/ccid.toml or
# .ci/jobs.json with jobs) only an understood success is green; where it declares none and none is
# reported, the piece's own check is enough.
#   CIDA_MAIN_CI_CMD    shell command that answers it instead (0 green, 1 red), given CIDA_ITEM_REPO
#                       and CIDA_MAIN_COMMIT
#   CIDA_FORGE_API_URL  the forge's own address for questions (default: CIDA_FORGE_URL); a redirect
#                       is refused, a token goes to this host only
# Without a token the forge is asked anonymously. A forge that is a directory has no CI.
main_ci() {
  local rc=0 out body code moved state count api
  ci_why=
  if [ -n "${CIDA_MAIN_CI_CMD:-}" ]; then
    CIDA_MAIN_COMMIT=$1 CIDA_FORGE_TOKEN=$forge_token bash -c "$CIDA_MAIN_CI_CMD" < /dev/null || rc=$?
    case $rc in
      0) return 0 ;;
      1) ci_why="is red"; return 1 ;;
    esac
    ci_why="has a CI status that could not be asked for (exit $rc)"
    return 2
  fi
  api=${CIDA_FORGE_API_URL:-${CIDA_FORGE_URL:-}}
  case $api in
    /* | file://*) return 0 ;;
    http://* | https://*) ;;
    *) ci_why="has a CI status that cannot be asked at '$api'"; return 2 ;;
  esac
  # The token, where there is one, goes in on stdin, never on a command line.
  out=$(if [ -n "$forge_token" ]; then printf 'header = "Authorization: token %s"\n' "$forge_token"; fi |
    curl -q --config - -sS -m 30 -w '\n%{http_code} %{redirect_url}' \
      "${api%/}/api/v1/repos/$REPO/commits/$1/status") || {
    ci_why="has a CI status with no answer from $api"
    return 2
  }
  body=${out%$'\n'*}
  read -r code moved <<< "${out##*$'\n'}"
  case $code in
    200) ;;
    3*) ci_why="has a CI status behind a redirect to ${moved:-elsewhere}; name the forge's own address"; return 2 ;;
    401 | 403 | 404)
      if [ -z "$forge_token" ]; then
        ci_why="cannot be judged: main's checks cannot be read without a login (HTTP $code)"
      else
        ci_why="has a CI status answered with HTTP $code"
      fi
      return 2 ;;
    *) ci_why="has a CI status answered with HTTP $code"; return 2 ;;
  esac
  # For a commit without any status the forge's answer does not name the commit (sha "").
  if jq -e --arg sha "$1" 'type == "object" and .total_count == 0 and ((.statuses // []) == [])
    and (.sha == "" or .sha == $sha)' <<< "$body" > /dev/null 2>&1; then
    git -C "$2" cat-file -e "$1^{commit}" 2> /dev/null || {
      ci_why="has no check reported, and its declaration cannot be read"
      return 2
    }
    declares_ci "$2" "$1" || return 0
    ci_why="declares CI and has no check reported"
    return 2
  fi
  state=$(jq -er --arg sha "$1" 'select(type == "object" and has("state") and .sha == $sha) | .state | strings' \
    <<< "$body" 2>/dev/null) || {
    ci_why="has a CI status answer that is not understood"
    return 2
  }
  case $state in
    success) return 0 ;;
    failure | error) ci_why="is red"; return 1 ;;
  esac
  ci_why="has CI in state '${state:-unknown}'"
  return 2
}

# declares_ci <repository> <commit>: does the commit declare CI jobs? "jobs": {} declares none.
declares_ci() {
  if git -C "$1" cat-file -e "$2:.ci/jobs.json" 2> /dev/null; then
    ! git -C "$1" show "$2:.ci/jobs.json" | jq -e '.jobs == {}' > /dev/null 2>&1
  else
    git -C "$1" cat-file -e "$2:.ci/ccid.toml" 2> /dev/null
  fi
}

# Cleaning up never changes a job's verdict: a failing command in an EXIT trap would.
remove_tree() {
  chmod -R u+w "$1" 2>/dev/null || true
  rm -rf "$1" || echo "cida: could not remove $1" >&2
}

# changes <from> <to>: each commit of the range with what it says and which file it takes from
# which content to which. So a file main has changed too is never the same change. Fails when
# it cannot list all of it.
changes() {
  local c list
  list=$(git -C "$dir/repo" rev-list --reverse "$1..$2") && [ -n "$list" ] || return 1
  for c in $list; do
    git -C "$dir/repo" -c log.showSignature=false log -1 --format='commit %an <%ae> %ai%n%B' "$c" &&
      git -C "$dir/repo" diff-tree -r --root --no-commit-id --no-renames --full-index "$c" ||
      return 1
  done
}

# names <log arguments>: the files the commits of a range touch, one per line. -m: merges too.
names() {
  local out
  out=$(git -C "$dir/repo" log -m --no-renames --name-only --format= "$1") || return 1
  printf '%s\n' "$out" | sed '/^$/d'
}

# untouched <base> <commit> <main>: main has left every file of the change alone since the
# reviewed base. A file it changed and changed back was touched too.
untouched() {
  local ours theirs
  ours=$(names "$1..$2") && theirs=$(names "$1..$3") && [ -n "$ours" ] || return 1
  ! printf '%s\n' "$ours" | grep -qxF -f <(printf '%s\n' "$theirs" | sed '/^$/d')
}

# replay <base> <commit> <main>: rebases the commits base..commit, checked out in $dir/repo, on the
# moved main and keeps the result: sets new and identical. Only our own builders' commits are
# rewritten. Fails with replay_refusal and replay_why where it cannot.
replay() {
  local base=$1 commit=$2 main=$3 c was now
  replay_refusal=conflict
  [ "${CIDA_ITEM_MAY_REWRITE:-0}" = 1 ] && [ "$base" != EMPTY ] ||
    { replay_why="main moved to $main, which $commit does not contain"; return 1; }
  [ -z "$(git -C "$dir/repo" rev-list --merges "$base..$commit")" ] ||
    { replay_why="main moved to $main, and a change with a merge is not replayed"; return 1; }
  git -C "$dir/repo" rebase -q --onto "$main" "$base" >> "$log" 2>&1 ||
    { replay_why="main moved to $main and $commit does not apply to it, see $log"; return 1; }
  new=$(git -C "$dir/repo" rev-parse HEAD)
  [ "$new" != "$main" ] || { replay_why="main $main already holds the change of $commit"; return 1; }
  for c in $(git -C "$dir/repo" rev-list "$main..$new"); do
    git -C "$dir/repo" cat-file commit "$c" | grep '^gpgsig' > /dev/null ||
      { replay_refusal=policy replay_why="the replayed commit $c is not signed"; return 1; }
  done
  git -C "$dir/repo" push -q "$KEEP" "HEAD:refs/cida/replays/$ID-${new:0:16}" >> "$log" 2>&1 ||
    { replay_refusal=transport replay_why="cannot keep the replayed $new, see $log"; return 1; }
  identical=no
  if untouched "$base" "$commit" "$main" && was=$(changes "$base" "$commit") &&
    now=$(changes "$main" "$new") && [ "$was" = "$now" ]; then
    identical=yes
  fi
}

mkdir -p "$LOGS"
