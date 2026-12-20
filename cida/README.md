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

## admit

The memory gate before starting a worker. Fan-out is gated by memory only, never by CPU. A lead
calls `cida admit` before starting a worker; it answers allow or refuse, with the reason and every
number it read (available memory, the credited ARC, the reserve, the budget, the pressure, the
refault rate and the caller's cgroup usage and limit).

Exit codes: 0 allow (the granted number of starts may begin), 1 refuse (the reasons are printed;
unreadable `MemAvailable` or memory pressure also refuse, fail closed), 2 usage error.

```text
cida admit --class <name> [--peak-mib <n>] [--want <n>] [--cgroup <path>] [--state-dir <dir>] [--json]
cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>) [--state-dir <dir>]
```

`--class` is required (e.g. `builder`, `reviewer`, `agent`). `--peak-mib` declares the peak of one
worker of the class and wins over the state file. `--want` is how many starts are wanted (default
1). `--cgroup` names the caller's cgroup (a cgroup directory or a cgroupfs path); without it the
caller's own cgroup from `/proc/self/cgroup` is read. `--json` prints one JSON object with
`verdict`, `granted`, `reasons`, `peak_source`, `peak_kib` and every input and derived number —
the same numbers as the text output.

The decision, in order (all reasons are collected, never just the first): memory pressure
(`some`, `avg60` at or above its gate, or `avg10` at or above its gate) refuses as `pressure`;
file-page refaults at or above their gate are added as `refaults` only together with real
memory pressure (`avg10` at or above its gate), never alone — one cargo build on an idle
machine reads over 1600 refaults per second, so refaults alone would refuse exactly when we
work; the budget
(`MemAvailable` + credited ARC above its floor − reserve) holding less than one peak refuses as
`memory`; the caller's cgroup limit leaving room for less than one peak refuses as
`caller-limit`. The caller's room is bounded by every cgroup on the way to the root, not only
its own: the level with the smallest room wins. Granted is the smallest of `want`, the budget
slots, the caller slots (when limited), and 1 for an unmeasured class. The peak used is, in order:
declared (`--peak-mib`), measured from the state file (largest of the last `peak_window` runs,
times the margin), the default for a class the state file knows, or the unmeasured assumption
for a class nobody has seen — such a class is only ever admitted alone.

Until slice 2 (reservations and `cida admit run`) is live, the gate answers from what
`MemAvailable` shows now, and workers that were just started have not yet taken their memory. So
the rule of use for a lead is: start at most two workers per reading, then read again after they
have begun to grow, and never start a second batch on the same reading. The code carries no
per-reading cap on purpose; this paragraph is the rule.

Example:

```text
$ cida admit --class builder --want 3
allow 3 of 3 (class builder, peak 3.0 GiB measured over 4 runs): budget 39.5 GiB = available 54.0 GiB + 50 % of 3.0 GiB arc above its floor - reserve 16.0 GiB; pressure avg10 0.00 % avg60 0.08 %; refaults 12/s; caller cgroup 1.2 GiB used, no limit
```

A missing ARC (`/proc/spl/kstat/zfs/arcstats` absent) counts as 0 reclaimable and is printed as
`arc: not available`; a missing refault counter is printed as absent too. Reading files only: the
gate spawns nothing.

### Settings

Each limit is settable by flag or by the environment variable `CIDA_ADMIT_<NAME>`; the flag wins.
Units are in the name.

| Setting | Flag | Env | Default | Reasoning |
|---|---|---|---|---|
| `reserve_mib` | `--reserve-mib` | `CIDA_ADMIT_RESERVE_MIB` | 16384 | Memory kept for the services of the machine (16 GiB), from today's hand rule; admission must never starve the machine itself into swapping. |
| `arc_credit_percent` | `--arc-credit-percent` | `CIDA_ADMIT_ARC_CREDIT_PERCENT` | 50 | How much of the ARC above its floor counts as available; the ARC is given back more slowly than a link step grabs memory, so only half is credited (from the hand rule). |
| `pressure_avg60_gate` | `--pressure-avg60-gate` | `CIDA_ADMIT_PRESSURE_AVG60_GATE` | 1.0 | Refuse at or above this memory pressure (`some`, `avg60`, percent), from the hand rule: at 1 % the page cache is already being fought over. |
| `pressure_avg10_gate` | `--pressure-avg10-gate` | `CIDA_ADMIT_PRESSURE_AVG10_GATE` | 5.0 | Refuse at or above this short-term pressure (`some`, `avg10`, percent); catches a spike the 60 s average has not shown yet. |
| `refault_gate_per_s` | `--refault-gate-per-s` | `CIDA_ADMIT_REFAULT_GATE_PER_S` | 500 | At or above this rate of file-page working-set refaults per second, `refaults` is added only together with real memory pressure (`avg10` at its gate), never alone: one cargo build on an idle machine reads over 1600/s, so refaults alone would refuse exactly when we work. 500 pages is about 2 MiB/s of re-read working set. Start value, to be tuned. |
| `refault_window_ms` | `--refault-window-ms` | `CIDA_ADMIT_REFAULT_WINDOW_MS` | 1000 | The time between the two reads of the refault counter; one second makes the rate a per-second reading. |
| `default_peak_mib` | `--default-peak-mib` | `CIDA_ADMIT_DEFAULT_PEAK_MIB` | 3072 | Peak of a known class when no measurement exists yet: the hand rule's 3 GiB per builder. |
| `unmeasured_peak_mib` | `--unmeasured-peak-mib` | `CIDA_ADMIT_UNMEASURED_PEAK_MIB` | 8192 | Peak assumed for a class with neither a measurement nor `--peak-mib`; such a class is only ever admitted alone (one start). |
| `peak_margin_percent` | `--peak-margin-percent` | `CIDA_ADMIT_PEAK_MARGIN_PERCENT` | 120 | A measured peak is multiplied by this before it is used; a later run can be larger than the earlier ones. |
| `peak_window` | `--peak-window` | `CIDA_ADMIT_PEAK_WINDOW` | 10 | The measured peak of a class is the largest of its last N recorded runs. |

### State file

`peaks.json` in the state directory (`--state-dir`, else `$CIDA_ADMIT_STATE`, else
`$XDG_STATE_HOME/cida/admit`, else `$HOME/.local/state/cida/admit`). One entry per class: the last
`peak_window` recorded peaks in KiB and when updated, e.g.
`{"classes": {"builder": {"peaks_kib": [3145728, 2097152], "updated": "2026-12-20T12:00:00Z"}}}`.
`cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>)` appends
the peak of a finished worker (`--from-cgroup` reads `memory.peak` of that cgroup directory);
the file is rewritten atomically beside itself and renamed over, under an exclusive lock on
`peaks.lock` in the state directory so concurrent records lose nothing. A corrupt file is moved aside to
`peaks.json.bad` and replaced, never a panic.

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
