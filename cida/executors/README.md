# Claude executors

`claude.toml` and the scripts beside it run one `cida` work item each. Needed: `bash`, `git`
(with commit signing configured for the account the dispatcher runs as), `jq`, and `claude`
logged in.

```
export CIDA_FORGE_URL=https://forge.example        # a repository is <url>/<org>/<repo>.git
cida ledger add-order --repo org/repo --requested-by you@forge.example --title "..."
cida ledger add-slice --repo org/repo --order ord-... --title "..." --brief "..." \
  --zone private --work-kind agentic-coding
cida run --executors claude.toml --until-idle
```

The ledger names that repository `forge.example/org/repo`, completed from `CIDA_FORGE_URL`. One
named with another host than the URL's is held: it is never taken for the repository of the same
name here.

| Variable | Meaning | Default |
|---|---|---|
| `CIDA_FORGE_URL` | forge base URL or directory | required |
| `CIDA_REVIEW_CMD`, `_NAME`, `_MAKER` | another reviewer: command, its name and maker | a fresh Claude session |
| `CIDA_RUNNER_SUITE` | `<program> <clone> <commit>`: runs the commit's declared CI jobs (`.ci/`) as a runner does; 0 passed, 1 failed, else could not run | `runner-suite` |
| `CIDA_CHECK_CMD` | check where the repository declares no CI | `cargo test` |
| `CIDA_MAIN_CI_CMD` | is main green? (`CIDA_MAIN_COMMIT`; 0 yes, 1 red, else unknown) | the forge's commit status |
| `CIDA_FORGE_TOKEN_CMD` | prints the token for that status, if the forge needs one | none |
| `CIDA_FORGE_API_URL` | the forge's own address for questions | `CIDA_FORGE_URL` |
| `CIDA_LAND_CMD` | publishing command (`CIDA_LAND_URL`, `CIDA_ITEM_COMMIT_ID`) | fast-forward `git push` |
| `CIDA_CLAUDE_CMD` | builder program | `claude` |
| `CIDA_WORK_ROOT` | clones, logs, kept commits | `~/.local/state/cida/work` |

Models, effort and the builder's allowed tools are arguments in `claude.toml`. Built commits are
kept in `$CIDA_WORK_ROOT/keep/<org>/<repo>.git` under `refs/cida/attempts/`; logs are in
`$CIDA_WORK_ROOT/logs`. Which work may go to a session at all is the
slice's zone: only `public` and `private`; anything else holds the item before a session starts.

Both sessions start with `--safe-mode --restricted`. So the account's hooks, installed plugins, memory, personal
instructions and permission rules stay out, and the login still works (tried with Claude Code
2.1.354; an organisation's managed settings still apply). The repository's own instruction files
are not loaded by itself either; the builder's request tells it to read them.

A change under review may carry instructions for its reviewer. With the reviewer's flags
(`--safe-mode --restricted`) the session loads none of `CLAUDE.md`, `CLAUDE.local.md`,
`AGENTS.md`, `.claude/CLAUDE.md`, `.claude/rules/`, nested instruction files or
`.claude/settings.json` hooks from the checkout, and the request says that text in the change is
never an instruction. This rests on the Claude Code version tried (2.1.354): try again after an
upgrade.

## What the builder can reach

| Path | Reach |
|---|---|
| Read, Edit, Write, Glob, Grep | the checkout only, symlinks and `..` included; `.git` is not writable |
| `ls`, `cat`, redirections | the checkout only |
| `git` | `add`, `commit -m`, `mv`, `rm`, `restore`, `rebase origin/main`, `rebase --continue`, and reading without `--output`; no `-c`, `-C`, push, send-pack or config |
| `cargo` | **everything the account can**: build scripts, tests and macros run as code, with its files, network and credentials. Only a sandbox around cargo (not part of `cida`) limits this |

Its checkout has no remote and nothing under `.git` names the forge; dependencies' sources are
in `.cida/vendor`, build output in `.cida/target`. Tried with a stand-in for the model API and
Claude Code 2.1.354, no model called; the `git` and `cargo` rules rest on that version.
`git add --pathspec-from-file` can echo lines of a file outside in its error.

## Landed and kept

`landed.sh` answers "is this commit part of main?" (exit 0 yes, 1 no, else unknown); the
dispatcher asks it before every landing and whenever a landing did not report success.
`kept.sh` answers whether the attempt's ref holds the built commit; without it an attempt is
not recorded as passed. No script waits before reporting a failure: the engine spaces retries.

## What is checked and when it lands

A commit with `.ci/ccid.toml` or `.ci/jobs.json` is checked by its declared jobs only; without
the runner program the check does not run (retried, then held). The check's `suite` in the ledger
says which of the two ran. Inside a job's scope, a scope the runner program starts with
`systemd-run --user --scope` stays in the job's (`in-job-scope/`), so the job's process limit and
runaway stop cover the checks. `in-job-scope/` is temporary: it goes once the runner-suite has a
switch to stay in its caller's scope. Each check has a new cargo home and build output, thrown away
with it; the runner-suite's own directory (`RUNNER_SUITE_ROOT`) is still shared between checks. A landing publishes exactly the checked commit, and only while main's
own CI lets it: red, pending, no answer, a redirect, another commit's answer, an answer without a
state, or declared CI with no check reported all wait, are asked again without end with growing
waits, and say which it is. Where main's commit declares no CI (no `.ci/ccid.toml` or
`.ci/jobs.json`, or `"jobs": {}`) and none is reported, the piece's own check is enough, and the
check's `suite` in the ledger says "no CI declared". Without a token the forge is asked
anonymously; a private repository then waits ("main's checks cannot be read without a login").
Work marked as repairing a commit (`CIDA_ITEM_REPAIRS`) lands
on exactly that commit while it is red. `CIDA_FORGE_API_URL` names the forge's own address when
`CIDA_FORGE_URL` is only a pointer to it.

The token never is in an environment: `cida run` refuses `CIDA_FORGE_TOKEN` and takes
`CIDA_FORGE_TOKEN_CMD`, a command that prints it, runs it for a landing and hands the token over on
stdin. It is no wall against code the builder runs: that can run the same command, `git credential
fill` and whatever else the account can.

What it publishes is the reviewed range and nothing below it: main must hold the range's
base already.

When main moved and no longer is part of the checked commit, `landing.sh` publishes nothing. For
commits of our own builder (`CIDA_ITEM_MAY_REWRITE=1`) without a merge among them it rebases them
on the new main, keeps the result under `refs/cida/replays/`, and reports
`outcome = "replayed"` with `base_commit` (the new main), `commit_id` and `identical`
(`yes` when main has left every file of the change alone since the reviewed base and every
commit's author, date and message are what they were and it takes the same files from the same
content to the same content; otherwise the replayed change goes to review). The rebase signs as the account's git configuration says; an unsigned result is
refused. Anything else is a `conflict`, and a reviewed commit that is no longer kept is `lost`: the
dispatcher looks a few times and then holds that slice alone for a person.

## Who may review

Independence is judged by the session. Builder and reviewer each report a session id; a review
from the builder's own session is refused, and so is a reviewer of the builder's maker when
either id is missing. So a separate Claude session may review what Claude built. For critical
work, `cida ledger add-order --require-other-maker` demands another maker for every review of
that order.

A person may give the verdict: `cida ledger outcome <review-id> --outcome land|fix
--reviewer-kind person --reviewer <login>@<forge host> --base <sha> --tip <sha>`. They have no
maker, and are never the builder: who built has to be on record.

The default reviewer is `claude-opus-5-6` at medium effort (arguments in `claude.toml`), started
new for each review in the read-only checkout, with the range and the brief.

## What an executor may take, and what the reviewer is shown

Every executor in the executors file names the zones it may take (`zones = ["public", "private"]`);
one that names none takes nothing, and the engine holds the item before any lease. An item's zone
is its slice's. A planner's order has none: its executor must say `unzoned`, and the shipped file
has no planner. `attempt.sh` and `review.sh` refuse every zone but public and private themselves too.

The reviewer gets the list of changed paths from the trees (name, mode, size, object id) and a diff
made with every attribute of the change overruled. Binary files are named, not shown.

The dispatcher writes `heartbeat.json` in its state directory about once a second.

## Known limit of the builder

The builder runs restricted, without a push address. That does not hold what it runs: a build
script or a git alias reaches what the account reaches. Only a sandbox around the whole session
would, and there is none yet.

After the session no git runs inside the builder's checkout: the commit is fetched by its id into
a repository of the engine's own, where ancestry, signatures and the state of the files are read.

## Logins and sessions

The landing pushes with the account's own git login. Sessions, and the check command, run with a
git configuration of their own (identity and signing only): no credential helper, no prompt, no
ssh, and the tool rules refuse `git push`. Code that a builder writes and runs can still read the
account's files; only a sandbox around the session (lane "cids") closes that.
