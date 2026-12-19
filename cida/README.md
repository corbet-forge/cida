# cida

What an agent or a person runs at the two ends of a change.

```text
cida push <lane> <topic> [REV]                       # put REV (default HEAD) into the push queue: refs/heads/queue/<lane>/<topic> on origin
cida main-push <rev> <lane> <topic> [--wait SECONDS] # the same for scripts; with --wait, block until the commit is in main
fleet-wait [--timeout SEC] <command> ...             # wait until a fact of the deployment is true (also: cida wait ...)
```

## push and main-push

A repository whose main takes pushes from a queue only is changed by pushing a queue ref. `cida push` refuses a lane or topic that is not a
`[A-Za-z0-9._-]` word (exit 2), refuses while a rebase is in progress and a ref with no commit ahead of `origin/main` (exit 2), and checks every
push error against what the forge holds: the pushed sha means the push landed, the value from before the push means it did not arrive and is
retried once after `QUEUE_PUSH_BACKOFF` seconds (default 3), anything else is a real error (exit 1). On success it prints
`queue-push: <sha> is queued as queue/<lane>/<topic>`.

`cida main-push` is the same for scripts (all its output goes to stderr). With `--wait SECONDS` it looks every 20 seconds until the commit is part of
`origin/main` (exit 0), is the tip of `queue-rejected/<lane>/<topic>` (exit 1) or the time is over (exit 2). A `git fetch` that does not finish before
the time is over is killed and ends the wait with exit 1 and a line that says so.

Known limits of the wait: it re-reads the forge every 20 seconds until its deadline (polling); the planned replacement is an event from the forge
delivered through the relay of `cidh`, so that the wait ends when the landing happens. After a re-push of the SAME sha that the queue rejected before,
the forge's old `queue-rejected/<lane>/<topic>` still holds that sha, so the wait says "rejected" at once.

## fleet-wait

Read-only. Exit 0 = success (the wait commands print one line), 1 = timeout or failed gate, 2 = usage, missing setting or bad SHA. It polls every
45 s (`FLEET_POLL`), default `--timeout` 7200 s (`FLEET_TIMEOUT`). SHAs must be full 40 characters and exist in the source checkout.

```text
fleet-wait [--timeout SEC] landed <sha>            # the tip you queue-pushed is part of main (exit 1 at once when the queue rejected it)
fleet-wait [--timeout SEC] converged <host> <sha>  # the converged-nixos.json revision of <host> includes <sha>
fleet-wait [--timeout SEC] published <sha>         # the signed stable.json revision includes <sha>
fleet-wait [--timeout SEC] trained <sha>           # every train host runs a commit that includes <sha>
fleet-wait [--timeout SEC] lock-free <name>        # the lock directory <name> is gone (owner printed while waiting)
fleet-wait [--timeout SEC] gate <sha> [context]    # forge status success (context: the argument, else `FLEET_GATE_CONTEXT`); fails at once on failure/error
fleet-wait status                                  # one-shot summary
```

The commands that read the forge's Actions runs (`ci`, `ci-green`) are not part of this version.

### Settings

Environment variables, overlaid by a file of `NAME=VALUE` lines: `FLEET_WAIT_CONFIG`, default `${XDG_CONFIG_HOME:-~/.config}/fleet-wait/config`
(quotes, `$NAME` and `${NAME}` expansion and `#` comments are understood; a value in the file replaces one of the same name from the environment;
a line that is not an assignment is refused). An invented example is [`config.example`](config.example).

| Setting | What |
|---|---|
| `FLEET_REPO` | the checkout of the source repository whose commits are deployed (fetched, never changed) |
| `FLEET_FORGE_API` | the forge API base of that repository, `https://<forge>/api/v1/repos/<owner>/<repo>` (gate, status) |
| `FLEET_FORGE_TOKEN_CMD` | a command that prints a read token (run by `bash -c`); it is handed to curl on stdin, never in argv. Empty: anonymous |
| `FLEET_PUBLISHED_URL` | the signed release pointer (`stable.json`) |
| `FLEET_HOST_<name>` | the ssh destination of host `<name>` for `converged <name>` |
| `FLEET_TRAIN_HOSTS` | the ssh destinations `trained` checks, space separated |
| `FLEET_STATE_DIR` | required for `converged` and `trained`: the receiver's state directory on the hosts, where `converged-nixos.json` is |
| `FLEET_LOCK_ROOT` | the directory of named lock directories for `lock-free` |
| `FLEET_GATE_CONTEXT` | required for `gate` without a context argument and for the gate line of `status`: the status context |

### Reads only, and never as root

The receiver writes `converged-<plane>.json` mode 0644 in a 0755 directory, so the converged revision is read with an ordinary login
(`ssh <user>@<host> jq ...`). The tool refuses an ssh destination that logs in as root: `converged` for a named host and `trained` for any train host refuse it at the start (exit 2, one line), never after waiting. Besides that it reads the release pointer over HTTPS, the forge
API, and fetches the local checkout. Facts come from the processes `git`, `ssh` and `curl`.
