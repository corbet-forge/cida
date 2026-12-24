# Executors

A release carries this directory as `cida-executors-v<version>.tar.gz`; unpack it and give
`cida run --executors executors/engine.toml`.

`engine.toml` and the scripts beside it check a commit and publish it. Needed: `bash`, `git`
(with commit signing configured for the account the dispatcher runs as, for a replay) and `jq`.

cida starts no worker. An attempt and a review stay ready until somebody does them: a worker of
our own takes a piece with `cida take` and gives its commit with `cida hand-in`, and a verdict
comes in with `cida ledger outcome` from whoever leased the review.

```
export CIDA_FORGE_URL=https://forge.example        # a repository is <url>/<org>/<repo>.git
cida ledger add-order --repo org/repo --requested-by you@forge.example --title "..."
cida ledger add-slice --repo org/repo --order ord-... --title "..." --brief "..." \
  --zone private --work-kind agentic-coding
cida run --executors engine.toml --until-idle
```

The ledger names that repository `forge.example/org/repo`, completed from `CIDA_FORGE_URL`. One
named with another host than the URL's is held: it is never taken for the repository of the same
name here.

| Variable | Meaning | Default |
|---|---|---|
| `CIDA_FORGE_URL` | forge base URL or directory | required |
| `CIDA_RUNNER_SUITE` | `<program> <clone> <commit>`: runs the commit's declared CI jobs (`.ci/`) as a runner does; 0 passed, 1 failed, else could not run | `runner-suite` |
| `CIDA_CHECK_CMD` | check where the repository declares no CI | `cargo test` |
| `CIDA_MAIN_CI_CMD` | is main green? (`CIDA_MAIN_COMMIT`; 0 yes, 1 red, else unknown) | the forge's commit status |
| `CIDA_FORGE_TOKEN_CMD` | prints the token for that status, if the forge needs one | none |
| `CIDA_FORGE_API_URL` | the forge's own address for questions | `CIDA_FORGE_URL` |
| `CIDA_LAND_CMD` | publishing command (`CIDA_LAND_URL`, `CIDA_ITEM_COMMIT_ID`) | fast-forward `git push` |
| `CIDA_WORK_ROOT` | clones, logs, kept commits | `~/.local/state/cida/work` |

Built commits are kept in `$CIDA_WORK_ROOT/keep/<org>/<repo>.git` under `refs/cida/attempts/`;
logs are in `$CIDA_WORK_ROOT/logs`.

## What a commit has to be to be kept

`cida hand-in` takes it (`cida::keep`): fetched by its id into a repository of cida's own, so that no hook, filter
or monitor of the worker's repository runs. It has to build on main as it is, bring something
new, rewrite only what cida may rewrite, and every new commit has to carry a signature that is
not a bad one. Whether a signature is its signer's is only known where the account has a list of
allowed signers (`gpg.ssh.allowedSignersFile`, or a keyring): without one, a signature git cannot
check passes. It counts once a ref keeps it. A git command that takes over five minutes is
stopped, and ssh is never left asking for an answer.

## Landed and kept

`landed.sh` answers "is this commit part of main?" (exit 0 yes, 1 no, else unknown); the
dispatcher asks it before every landing and whenever a landing did not report success.
`kept.sh` answers whether an attempt's ref holds the built commit, for an attempt executor of
one's own: without that answer its attempt is not recorded as passed. No script waits before
reporting a failure: the engine spaces retries.

## What is checked and when it lands

A failed check whose log shows a fault of the file system (`Input/output error`) is no verdict:
it is repeated once by itself, on a new checkout, and after a second one the check is held for a
person with that reason.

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
`CIDA_FORGE_TOKEN_CMD`, a command that prints it, runs it for a landing and for `main-green.sh`
and hands the token over on stdin. It is no wall against code a check runs: that can run the same command, `git credential
fill` and whatever else the account can.

What it publishes is the reviewed range and nothing below it: main must hold the range's
base already.

A check looks at main first: where main has moved since the review, the change is replayed as
described below and `check.sh` reports `replayed` instead of checking the old base, so the check
runs once, on what will land. It does so only onto a main the landing would take: before the check
the dispatcher runs `main-green.sh` (`green_main` in the executors file), which asks as the
landing does, beside its loop, and hands the commit to the check as `CIDA_GREEN_MAIN`. A check gets
no token. An executors file without `green_main` replays nothing early, which `cida run` says when
it starts. Where
main is red, its state is not known, or the change cannot be replayed, the reviewed commit is
checked as it is.

When main moved and no longer is part of the checked commit, `landing.sh` publishes nothing. For
commits of our own workers (`CIDA_ITEM_MAY_REWRITE=1`) without a merge among them it rebases them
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
either id is missing. For critical work, `cida ledger add-order --require-other-maker` demands
another maker for every review of that order.

A verdict: the reviewer leases the review (`cida ledger lease <review-id> --holder <name>`) and
says `cida ledger outcome <review-id> --holder <name> --outcome land|fix --base <sha> --tip <sha>`,
with `--reviewer <name> --reviewer-maker <maker> --session <id>` for a model, or with
`--reviewer-kind person --reviewer <login>@<forge host>` for a person. A person has no maker, and
is never the builder: who built has to be on record.

## What an executor may take

Every executor in an executors file names the zones it may take (`zones = ["public", "private"]`);
one that names none takes nothing, and the engine holds the item before any lease. An item's zone
is its slice's. A planner's order has none: its executor must say `unzoned`, and the shipped file
has no planner.

The dispatcher writes `heartbeat.json` in its state directory about once a second.

## Logins

The landing pushes with the account's own git login. The check command runs with a git
configuration of its own (identity and signing only): no credential helper, no prompt, no ssh.
Code a check runs can still read the account's files; only a sandbox around it (lane "cids")
closes that.
