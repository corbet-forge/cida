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
fleet-wait ci                                      # one-shot workflow queue health (setting FLEET_CI_WORKFLOW)
fleet-wait [--timeout SEC] ci-green [--after <sha>] # a FLEET_CI_WORKFLOW run succeeded on a commit containing <sha>
```

## admit

The memory gate before starting a worker. Fan-out is gated by memory only, never by CPU. A lead
calls `cida admit` before starting a worker; it answers allow or refuse, with the reason and every
number it read (available memory, the credited ARC, the budget, the pressure, the
refault rate and the caller's cgroup usage and limit). Admission follows the owner policy
(2026-12-21): keep adding while there is space, and while swap is quiet. Swap fullness is never
read; active swap (`pswpin` at or above its gate together with anonymous refaults or PSI `full`)
is the signal, and the kernel's out-of-memory handling stays the final anchor.

Exit codes (the gate): 0 allow, 1 refuse (unreadable `MemAvailable` also refuses, fail closed),
2 usage error. `admit run` refuses with exit 3 (nothing started), exits 2
for usage errors and 1 for other errors, and otherwise exits with the started command's status
(128+signal when signalled). One more: exit **5** when the scope could not be started at all —
`systemd-run` exited without `enter` ever arming the reservation (`cida admit: the scope could
not be started (systemd-run exited <n>)` on stderr, no reservation left) — so a failed
`systemd-run` is never mistaken for a failing command.

```text
cida admit --class <name> [--peak-mib <n>] [--want <n>] [--floor-slots <n>] [--running-slots <n>] [--cgroup <path>] [--state-dir <dir>] [--json] [--repo <org/repo>] [--work-id <id>] [--from-requeue] [--wait] [--wait-timeout-s <sec>] [--config <path>]
cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>) [--state-dir <dir>] [--repo <org/repo>] [--config <path>]
cida admit run --class <name> [--peak-mib <n>] [--state-dir <dir>] [--json] [--repo <org/repo>] [--work-id <id>] [--from-requeue] [--wait] [--wait-timeout-s <sec>] [--tasks-max <n>] [--priority queue|normal|background] [--shared-dir <dir>] [--no-scope] -- <command> [args...]
cida admit list [--json] [--state-dir <dir>] [--config <path>]
cida admit reserve --class <vm-os> --peak-mib <n> [--state-dir <dir>] [--config <path>] [settings flags]
cida admit release --id <id> [--state-dir <dir>] [--config <path>]
cida admit watch [--dry-run] [--once] [--confirm-now] [--no-psi] [--psi] [--log <file>] [--state-dir <dir>] [--config <path>]
cida guard [--dry-run] [--once] [--confirm-now] [--no-psi] [--log <file>] [--state-dir <dir>] [--config <path>]
cida guard requeued [--json] [--state-dir <dir>]
cida guard clear <work-id> [--state-dir <dir>]
cida status [--json | --textfile <file>] [--state-dir <dir>] [--config <path>]   (also: cida guard status ...)
(internal) cida admit enter --id <id> --state-dir <dir> -- <command...>
```

Leads should start workers through `cida admit run` (below): it is the only way a worker gets a
reservation the watcher may ever act on.

`--class` is required (e.g. `builder`, `reviewer`, `agent`). `--peak-mib` declares the peak of one
worker of the class and wins over the state file. `--want` is how many starts are wanted (default
1). `--floor-slots` and `--running-slots` name a floor of slots a caller may claim when there is
no space (`memory` only; see below; both default to 0). `--cgroup` names the caller's cgroup (a cgroup directory or a cgroupfs path); without it the
caller's own cgroup from `/proc/self/cgroup` is read. `--json` prints one JSON object with
`verdict`, `granted`, `reasons`, `peak_source`, `peak_kib` and every input and derived number —
the same numbers as the text output.

`--repo <org/repo>` and `--work-id <id>` carry the work's identity through: peaks are learned
per (class, repo) pair (falling back to the class-wide peak), and the work id is what the guard's
requeue-once mark (`requeue.json`, below) keys on. `--from-requeue` consumes the single requeue
of a stop-marked `--work-id` (see `guard` below); without it a blind admission of a marked work
is refused with the `stop-marked` reason, never floored and never waited on. `--wait` blocks
until admission succeeds on a transient refusal (memory, swapin, caller-limit, cooldown),
re-checking at most every `wait_retry_ms` and waking at once on a
reservation change; `--wait-timeout-s <sec>` bounds the wait (`--wait-timeout-s` implies
`--wait`). `--tasks-max <n>` is the process ceiling set on the scope `admit run` creates
(0 = none; see the settings table).

The decision, in order (all applicable reasons are collected, never just the first): active
swap refuses as `swapin` — swap-ins (`pswpin`) at or above `swapin_gate_per_s` together with a
confirming half, anonymous working-set refaults above zero or PSI `full` `avg10` at or above
`pressure_full_gate` (one noisy counter alone never refuses; swap fullness is never read); the
budget (`MemAvailable` + credited ARC above its floor − reservations; no reserve is subtracted)
holding less than one peak refuses as `memory`; the caller's cgroup limit leaving room for less
than one peak refuses as `caller-limit`. PSI `some`, file-page refaults and swap-outs are still
printed in the verdict as measurements, never as gates: a machine can swap pages out, re-read
file pages and sit under `some` pressure harmlessly while it has room, and admission keeps
adding while there is space. The caller's room is bounded by every cgroup on the way to the root, not only
its own: the level with the smallest room wins. Granted is the smallest of `want`, the budget
slots, the caller slots (when limited), and 1 for an unmeasured class. The peak used is, in order:
declared (`--peak-mib`), measured from the state file (largest of the last `peak_window` runs,
times the margin), the default for a class the state file knows, or the unmeasured assumption
for a class nobody has seen — such a class is only ever admitted alone.

A caller that must never be starved asks with a floor of a few slots (`--floor-slots`, with
`--running-slots` for how many of that kind of work already run): when the grant would fall
below `min(want, floor_slots − running_slots)` and the sole refusal reason is `memory` (no
space), the grant becomes that minimum and the decision is `floored` (text: `(floored)`; JSON:
`"floored": true`). The reasons stay listed and every number stays printed. The floor never
overrides active swap (`swapin`) or a caller limit: a floored grant under active swap would
defeat the sensor. cida does not know classes: the caller decides
the floor, passing a few slots for work that must never be starved and 0 for all other work.

A worker that is not started through `cida admit run` has no reservation and nothing
watches it: the plain gate answers from what `MemAvailable` shows now, and workers that were just
started have not yet taken their memory. Until a lead starts its workers through `admit run`, the
rule of use stands: start at most two workers per reading, then read again after they have
begun to grow, and never start a second batch on the same reading. The code carries no
per-reading cap on purpose, because with reservations the limit is what the reservations leave;
for workers that bypass `admit run`, this paragraph is the rule.

Example:

```text
$ cida admit --class builder --want 3
allow 3 of 3 (class builder, peak 3.0 GiB measured over 4 runs): budget 55.5 GiB = available 54.0 GiB + 50 % of 3.0 GiB arc above its floor; pressure avg10 0.00 % avg60 0.08 %; refaults 12/s; caller cgroup 1.2 GiB used, no limit
```

A missing ARC (`/proc/spl/kstat/zfs/arcstats` absent) counts as 0 reclaimable and is printed as
`arc: not available`; a missing refault counter is printed as absent too. Reading files only: the
gate spawns nothing.

### Settings

Each limit is settable by flag or by the environment variable `CIDA_ADMIT_<NAME>`; the flag wins.
Units are in the name. Thresholds are data, not code: `--config <path>` (or
`CIDA_ADMIT_CONFIG=<path>`) loads one JSON object whose keys are the setting names
(`pressure_full_gate`, `reserve_mib` — deprecated but still accepted —, `class_defaults_mib`, …); an unknown key or an
out-of-range value is refused. Precedence is flag > environment > config file > defaults.
[`admit-config.example.json`](admit-config.example.json) is a complete example, including the
per-kind starting peaks in `class_defaults_mib` (`agent` 4096 MiB, `builder` 3072 MiB,
`compile` 4096 MiB, `check`/`review`/`reviewer` 2048 MiB) used for a class with no measurement
yet — data a host sets once, so starting values can be tuned without a rebuild.

| Setting | Flag | Env | Default | Reasoning |
|---|---|---|---|---|
| `reserve_mib` | `--reserve-mib` | `CIDA_ADMIT_RESERVE_MIB` | 16384 | **Deprecated**: still parsed for config compatibility; admission no longer reads it (owner policy 2026-12-21: space + quiet swap decide). No reserve is subtracted from the budget any more. |
| `arc_credit_percent` | `--arc-credit-percent` | `CIDA_ADMIT_ARC_CREDIT_PERCENT` | 50 | How much of the ARC above its floor counts as available; the ARC is given back more slowly than a link step grabs memory, so only half is credited (from the hand rule). |
| `pressure_avg60_gate` | `--pressure-avg60-gate` | `CIDA_ADMIT_PRESSURE_AVG60_GATE` | 1.0 | **Deprecated**: still parsed for config compatibility; admission no longer reads it (owner policy 2026-12-21: space + quiet swap decide). PSI `some` is printed as a measurement, never a gate. |
| `pressure_avg10_gate` | `--pressure-avg10-gate` | `CIDA_ADMIT_PRESSURE_AVG10_GATE` | 5.0 | **Deprecated**: still parsed for config compatibility; admission no longer reads it (owner policy 2026-12-21: space + quiet swap decide). PSI `some` is printed as a measurement, never a gate. |
| `refault_gate_per_s` | `--refault-gate-per-s` | `CIDA_ADMIT_REFAULT_GATE_PER_S` | 500 | **Deprecated**: still parsed for config compatibility; admission no longer reads it (owner policy 2026-12-21: space + quiet swap decide). File refaults are printed as a measurement, never a gate. |
| `swapout_gate_per_s` | `--swapout-gate-per-s` | `CIDA_ADMIT_SWAPOUT_GATE_PER_S` | 1000 | **Deprecated**: still parsed for config compatibility; admission no longer reads it (owner policy 2026-12-21: space + quiet swap decide). Swap-outs (`pswpout`) are printed as a measurement, never a gate. |
| `swapin_gate_per_s` | `--swapin-gate-per-s` | `CIDA_ADMIT_SWAPIN_GATE_PER_S` | 2560 | Pages read back from swap (`pswpin`) per second at or above which active swap is suspected: admission refuses as `swapin` only together with a confirming half (anonymous refaults above zero, or PSI `full` `avg10` at or above `pressure_full_gate`); one noisy counter alone never refuses. Swap usage (fullness) is never read; only the rate counts. 2560 pages is about 10 MiB/s read back. Start value, to be tuned. |
| `pressure_full_gate` | `--pressure-full-gate` | `CIDA_ADMIT_PRESSURE_FULL_GATE` | 1.0 | PSI `full` `avg10` (percent of time all runnable tasks stalled on memory): the one PSI-full gate, read by all three: admission refuses as `swapin` at or above it together with swap-ins at or above `swapin_gate_per_s`; the guard pauses on sustained swap at or above it and resumes a paused scope below it; `cida status` reports `swap_active` at or above it. Start value, to be tuned. |
| `refault_window_ms` | `--refault-window-ms` | `CIDA_ADMIT_REFAULT_WINDOW_MS` | 1000 | The time between the two reads of the refault counter; one second makes the rate a per-second reading. **Deprecated as a gate** (still parsed, and still controls the probe window for rate computation); admission no longer reads it as a threshold. |
| `default_peak_mib` | `--default-peak-mib` | `CIDA_ADMIT_DEFAULT_PEAK_MIB` | 3072 | Peak of a known class when no measurement exists yet: the hand rule's 3 GiB per builder. |
| `unmeasured_peak_mib` | `--unmeasured-peak-mib` | `CIDA_ADMIT_UNMEASURED_PEAK_MIB` | 8192 | Peak assumed for a class with neither a measurement nor `--peak-mib`, but no more than 1.25 times the largest peak on record for any class where that is lower; a record never lowers it below `default_peak_mib`; such a class is only ever admitted alone (one start). |
| `peak_margin_percent` | `--peak-margin-percent` | `CIDA_ADMIT_PEAK_MARGIN_PERCENT` | 120 | A measured peak is multiplied by this before it is used; a later run can be larger than the earlier ones. |
| `peak_window` | `--peak-window` | `CIDA_ADMIT_PEAK_WINDOW` | 10 | The measured peak of a class is the largest of its last N recorded runs. |
| `reservation_ttl_s` | `--reservation-ttl-s` | `CIDA_ADMIT_RESERVATION_TTL_S` | 300 | How long, in seconds, a pending reservation (admitted, scope not yet armed) counts its full peak against the budget. It only cleans up a start that never armed; arming replaces this timer with the growth window. Older than this it is dropped. |
| `stop_over_reservation` | `--stop-over-reservation` / `--no-stop-over-reservation` | `CIDA_ADMIT_STOP_OVER_RESERVATION` | `false` | Over-reservation size kill is opt-in only (owner policy 2026-12-21: the guard pauses on sustained active swap and stops process-ceiling faults; killing for size is off by default). With `false`, no `MemoryHigh` is set, no over-reservation sample is counted, and no `over_reservation` event is emitted (even for stale reservations carrying `stop_kib > 0`). With `true`, scopes in `stoppable_classes` get `MemoryHigh` and are stopped at `stop_factor_percent` after `stop_samples`. The sustained-active-swap pause leg applies to every armed factory scope regardless of `stop_over_reservation` or `stop_kib`. `cida run` uses the same setting for its own builders and reviewers, differently: it sets no `MemoryHigh` and size alone stops nothing; only while memory is short (swap-ins at or above `swapin_gate_per_s` and less available than its headroom floor, for `pressure_windows` windows) it stops the one furthest over its declared size, one at a time, and counts that as an attempt. A job over its size is noted as `over_declared_size`, and its measured peak is what the next one of its kind reserves. Only builders and reviewers are watched: a check or a landing is never stopped for its size, whatever `stoppable_classes` lists. |
| `stop_factor_percent` | `--stop-factor-percent` | `CIDA_ADMIT_STOP_FACTOR_PERCENT` | 150 | A worker may exceed its declared peak by this percent before it is stopped (when `stop_over_reservation` is enabled). A declared peak is an estimate, so the stop is for runaways, not for small overruns: half again. |
| `stop_samples` | `--stop-samples` | `CIDA_ADMIT_STOP_SAMPLES` | 2 | Consecutive over-threshold evaluations before a scope is stopped (when `stop_over_reservation` is enabled), so one spike of a link step does not kill a worker. |
| `grace_s` | `--grace-s` | `CIDA_ADMIT_GRACE_S` | 10 | Seconds between TERM and KILL: time for TERM to let a process write what it holds. One shared grace for every scope stopped in the same wake-up. |
| `growth_window_s` | `--growth-window-s` | `CIDA_ADMIT_GROWTH_WINDOW_S` | 900 | How long, in seconds, after arming an armed reservation keeps counting the unused part of its peak (`max(0, peak − anon+shmem)`) against the budget. A slow-starting worker is thus never un-reserved by a timer inside its window; after it, its real use is already in MemAvailable and it counts 0. |
| `confirm_interval_ms` | `--confirm-interval-ms` | `CIDA_ADMIT_CONFIRM_INTERVAL_MS` | 1000 | Milliseconds later the watcher re-checks a scope that is over its threshold but has not yet reached `stop_samples`. This is the watcher's only timer besides pending expiry, and it exists only while a scope is over its threshold — there is no periodic re-check and no cron. |
| `stops_file` | `--stops-file` | `CIDA_ADMIT_STOPS_FILE` | `<state_dir>/stops.log` | Where the watcher appends one line per stop, with an ISO-8601 UTC timestamp in front. |
| `stoppable_classes` | `--stoppable-classes` | `CIDA_ADMIT_STOPPABLE_CLASSES` | `agent,builder,reviewer` | The classes eligible for an over-reservation stop threshold (`MemoryHigh`) and size stop when `stop_over_reservation` (`--stop-over-reservation`) is enabled. With the default `stop_over_reservation=false`, no `MemoryHigh` is set and no scope is stopped for size; `stoppable_classes` still labels which classes opt in when enabled. It does not restrict the guard's sustained-active-swap pause leg, which applies to any armed factory scope regardless of class. |
| `notify_cmd` | `--notify-cmd` | `CIDA_ADMIT_NOTIFY_CMD` | none | The program run once per stop with the stop line as its single argument. Default none (no `notify-send` default any more); a failing or missing notifier is reported and never fails the stop. |
| `class_defaults_mib` | `--class-defaults kind=mib,...` | `CIDA_ADMIT_CLASS_DEFAULTS` | empty | Declared starting peak per step kind (MiB) for a class with no measurement yet; still data (config key `class_defaults_mib`, see [`admit-config.example.json`](admit-config.example.json)). |
| `tasks_max` | `--tasks-max` | `CIDA_ADMIT_TASKS_MAX` | 2500 | Process ceiling (`TasksMax`) set on every scope `admit run` creates; 0 = no ceiling. A scope over it is a fault (a fork bomb), stopped at once by the guard — see `guard` below. |
| `guard_floor_mib` | `--guard-floor-mib` | `CIDA_ADMIT_GUARD_FLOOR_MIB` | 10240 | **Deprecated**: still parsed for config compatibility and still reported by `cida status`; the guard's pressure leg no longer reads it (owner policy 2026-12-21: the guard steps in only when swap stays active, then pauses the youngest factory worker). |
| `guard_swapin_gate_per_s` | `--guard-swapin-gate-per-s` | `CIDA_ADMIT_GUARD_SWAPIN_GATE_PER_S` | 12800 | Swap-ins (`pswpin`) per second at or above which swap counts as active for the guard's pause (50 MiB/s read back; the stopgap's start value). Admission's own quiet-swap gate is `swapin_gate_per_s`; this one is only for pausing, so it is set much higher. |
| `guard_swapin_window_s` | `--guard-swapin-window-s` | `CIDA_ADMIT_GUARD_SWAPIN_WINDOW_S` | 60 | Lookback the guard's pause needs: swap must stay active across a window of at least this many seconds (samples 10 s to this many seconds old) before the youngest worker is paused. |
| `guard_resume_swapin_per_s` | `--guard-resume-swapin-per-s` | `CIDA_ADMIT_GUARD_RESUME_SWAPIN_PER_S` | 1280 | Swap-ins per second below which swap counts as quiet again (one tenth of the pause gate), together with PSI `full` `avg10` below `pressure_full_gate`: a paused worker is resumed then. |
| `guard_pause_cooldown_s` | `--guard-pause-cooldown-s` | `CIDA_ADMIT_GUARD_PAUSE_COOLDOWN_S` | 90 | Minimum seconds between two pauses by the guard, so a pause that does not calm swap is not retried in a storm. |
| `psi_trigger_stall_us` / `psi_trigger_window_us` | `--psi-trigger-stall-us` / `--psi-trigger-window-us` | `CIDA_ADMIT_PSI_TRIGGER_STALL_US` / `CIDA_ADMIT_PSI_TRIGGER_WINDOW_US` | 150000 / 2000000 | The kernel PSI trigger the guard registers on `/proc/pressure/memory`: stall bound and window in microseconds (window 0.5 s–10 s, stall at most the window). |
| `wait_retry_ms` | `--wait-retry-ms` | `CIDA_ADMIT_WAIT_RETRY_MS` | 5000 | Bounded recheck interval for a blocking `--wait` admission: the waiter wakes at most this often even when no reservation changes (external memory recovery has no file event). |
| `admit_cooldown_s` | `--admit-cooldown-s` | `CIDA_ADMIT_COOLDOWN_S` | 0 | Minimum seconds between consecutive admissions under `reservations.lock`; 0 disables. A start inside the cooldown is refused with the `cooldown` reason (transient for `--wait`, never floored). |
| `stops_events_file` | `--stops-events-file` | `CIDA_ADMIT_STOPS_EVENTS_FILE` | `<state_dir>/stops.jsonl` | Where structured stop events are appended as JSON lines (one per stop); read by `cida status`. |

### State file

`peaks.json` in the state directory (`--state-dir`, else `$CIDA_ADMIT_STATE`, else
`$XDG_STATE_HOME/cida/admit`, else `$HOME/.local/state/cida/admit`). One entry per class: the last
`peak_window` recorded peaks in KiB and when updated, e.g.
`{"classes": {"builder": {"peaks_kib": [3145728, 2097152], "updated": "2026-12-20T12:00:00Z"}}}`.
`cida admit record --class <name> (--peak-mib <n> | --peak-kib <n> | --from-cgroup <dir>)` appends
the peak of a finished worker (`--from-cgroup` reads `memory.peak` of that cgroup directory);
the file is rewritten atomically beside itself and renamed over, under an exclusive lock on
`peaks.lock` in the state directory so concurrent records lose nothing. A corrupt file is moved aside to
`peaks.json.bad` and replaced, never a panic. No peak is recorded or read for the classes `nix` and `nix-flake-check`:
the nix daemon builds outside the scope and the process tree a run measures. A command of another
class that calls nix (a check of a whole flake, say) is measured as far as it runs itself, its evaluation included, but
without the builds the daemon does for it: that class's peak is too low by them.

### Settings

Environment variables, overlaid by a file of `NAME=VALUE` lines: `FLEET_WAIT_CONFIG`, default `${XDG_CONFIG_HOME:-~/.config}/fleet-wait/config`
(quotes, `$NAME` and `${NAME}` expansion and `#` comments are understood; a value in the file replaces one of the same name from the environment;
a line that is not an assignment is refused). An invented example is [`config.example`](config.example).

| Setting | What |
|---|---|
| `FLEET_REPO` | the checkout of the source repository whose commits are deployed (fetched, never changed) |
| `FLEET_FORGE_API` | the forge API base of that repository, `https://<forge>/api/v1/repos/<owner>/<repo>` (gate, status, ci, ci-green) |
| `FLEET_FORGE_TOKEN_CMD` | a command that prints a read token (run by `bash -c`); it is handed to curl on stdin, never in argv. Empty: anonymous |
| `FLEET_PUBLISHED_URL` | the signed release pointer (`stable.json`) |
| `FLEET_HOST_<name>` | the ssh destination of host `<name>` for `converged <name>` |
| `FLEET_TRAIN_HOSTS` | the ssh destinations `trained` checks, space separated |
| `FLEET_STATE_DIR` | required for `converged` and `trained`: the receiver's state directory on the hosts, where `converged-nixos.json` is |
| `FLEET_LOCK_ROOT` | the directory of named lock directories for `lock-free` |
| `FLEET_GATE_CONTEXT` | required for `gate` without a context argument and for the gate line of `status`: the status context |
| `FLEET_CI_WORKFLOW` | required for `ci` and `ci-green`: the Forgejo Actions workflow id (e.g. `ci.yml`) |

### Reads only, and never as root

The receiver writes `converged-<plane>.json` mode 0644 in a 0755 directory, so the converged revision is read with an ordinary login
(`ssh <user>@<host> jq ...`). The tool refuses an ssh destination that logs in as root: `converged` for a named host and `trained` for any train host refuse it at the start (exit 2, one line), never after waiting. Besides that it reads the release pointer over HTTPS, the forge
API, and fetches the local checkout. Facts come from the processes `git`, `ssh` and `curl`.

### Reservations

`reservations.json` (version 2) in the same state directory holds what `cida admit run` admitted
and started: one reservation per scope admit itself created, with the class, the peak admitted
against, the stop threshold (`stop_kib*1024` bytes as `MemoryHigh`, 0 when the class is not in
`stoppable_classes` — no stop is armed for it), the owner uid, the boot id, the unit name
`cida-admit-<id>.scope`, `granted_at`, and once armed the scope's InvocationID, ControlGroup,
the cgroup directory's inode and `armed_at`. The file also carries the boot id at top level;
on every load, reservations of another boot are dropped (and the file rewritten) — a reboot
never leaves a stale stop target. A corrupt file is moved aside to `reservations.json.bad`.

Every read-modify-write holds one exclusive lock (`reservations.lock`, `File::lock()`, released
by dropping the file) and goes through one API; the decision + reservation of a start is one
critical section inside it (the sleeping refault snapshot is taken *before* the lock, so the
critical section contains no sleep and no process spawn), so two concurrent starts cannot both
be admitted on the same free memory. Read-only uses never take the lock: the watcher's loads
and `cida admit list` read lock-free (`peek_reservations` — the file is replaced by atomic
rename, so the read is consistent, and other-boot entries are dropped in memory only, never
rewritten); only writes (a stopped or vanished reservation removed, a pending expiry) take
the lock, briefly. While a reservation is live it counts against the budget (`- reserved N` /
`reserved_kib`): pending it counts its full peak until it arms or `reservation_ttl_s` passes
since `granted_at` (then it is dropped); armed it counts only `max(0, peak − used)`, where
`used` is `anon + shmem` of the scope's cgroup, and only for `growth_window_s` after
`armed_at` — after the window it counts 0, because its real use is already in MemAvailable.
A reservation whose cgroup directory no longer exists counts 0 and is removed (by the watcher,
and by `admit run` when its scope ends). `cida admit list [--json]` prints the live ones (a reservation whose stop is not armed shows `not stoppable`, JSON `stoppable: false`) with
their state and usage.

A library caller that owns its cgroup (rather than starting through `admit run`) uses the
same reservation API the CLI uses. To decide and reserve without a race, use
`decide_and_reserve(state_dir, snapshot, settings, request, peak, boot_id, owner_uid,
stop_kib, cgroup_root, now)`: it computes the reserved count, decides and — only when the
decision allows — pushes one `pending` reservation, all under one lock, and returns
`(Decision, Option<id>)`. (Deciding first and calling `reserve` afterwards would be two lock
sections, so two callers could decide on the same reserved count and both reserve.)
`reserved_now_count(state_dir, settings, proc_root,
cgroup_root)` counts what
live reservations already count against the budget; `reserve(state_dir, boot_id, owner_uid,
class, peak_kib, stop_kib, now)` pushes a `pending` reservation and returns its id (it counts
its full peak at once); `arm(state_dir, boot_id, id, cgroup_path)` turns it armed against the
caller's own cgroup (it then counts `max(0, peak − anon − shmem)` for the growth window);
and `release(state_dir, boot_id, id)` removes it when the work ends. Two interface points
matter: a caller passing `Request.cgroup = Some(<a slice path>)` gets the room of THAT cgroup,
not of its own process cgroup; and an unmeasured class asked with `want = 1` per call is
limited only by its reservation (the “alone” cap is per call) — a caller wanting “alone” for
an unmeasured class asks once with `want = n`.

### VM slots

A caller that owns no cgroup of its own (a VM slot script starting guests on
the host) asks the same gate with two commands instead of reading
`/proc/meminfo` itself. A `vm-<os>` class peak is the guest's declared RAM:
`--peak-mib` on the command line, or the host's `class_defaults_mib` entry
(see [`admit-config.example.json`](admit-config.example.json): `vm-windows`
16384, `vm-macos` 8192, `vm-bsd`/`vm-linux` 4096 MiB) when no measurement
exists yet. Reserve before start and release when the slot is freed:

```text
$ cida admit reserve --class vm-windows --peak-mib 16384
reserved <id> vm-windows 16777216
$ cida admit release --id <id>
released <id>
```

`reserve` decides and reserves under one lock (one decision path) and prints
exactly one `reserved <id> <class> <peak_kib>` line on success (exit 0); a
refusal prints the gate's reason line unchanged and exits 3 (the same code
`admit run` uses for a refused attempt); usage errors exit 2. `release` is
idempotent: an unknown id prints `released <id> (absent)` and still exits 0,
which is the contract a slot script needs when a guest dies on its own. The
reservation itself is the budget — the old 60 s backoff goes away, because
the next reserve already sees the live reservations counted in. `--json`
prints the gate's JSON verdict on refusal.

### Seats: one gate for every account of a machine

`admit run` and the booking of `cida nix` hold a **seat**: a file `<id>.seat` with an exclusive
`flock`, held by the process that owns the reservation. It needs no timer: the kernel drops the lock
when that process ends, also when it is killed (`kill -9`), and the next caller removes the file.
The seat names the holder (pid, start time, uid, host); the lock, not the pid, says whether it lives.

The seat directory is the machine's **shared directory** when one is configured, in this order:
`--shared-dir`, `$CIDA_ADMIT_SHARED_DIR`, the config key `shared_dir`, or the one line of
`/etc/cida/shared-dir`. Without one it is `<state dir>/seats`. A configured directory is never
created by `cida` and never replaced by a private one: when it is missing, unreadable or not
writable, `admit run`, `admit reserve` and `cida nix` (on what it would book) refuse with exit 3, the
plain gate with exit 1, and nothing is started. When it is only full, no seat can be written:
`admit run` and `cida nix` refuse with exit 3; the plain gate and `reserve` take no seat there and
are not refused for it. A live seat that cannot be read is the same case,
with the reason `seats`: no floor passes it. A request larger than the machine's `MemTotal`, or than
the caller's own memory limit, is refused with the added reason `too-large` and is never waited on
(a floor may still grant what is larger than the machine; it never lifts the caller's own limit). A seat file is never changed
in place, a new content is renamed over it, so readers need no lock.

Whoever declares the directory gives write access to the accounts that admit (a group, setgid, no
sticky bit; files are created 0660 whatever the umask). Containers of one machine see the same seats
when the same local directory is bind-mounted into each and the group has the same id in each; a
network file system will not do.

Check and reservation are one step under `gate.lock`. Waiters are ordered by priority, then arrival:
`--priority queue` (or `$CIDA_ADMIT_PRIORITY`, or a job of a `queue-batch/**` ref) goes before
`normal`, which goes before `background`, and every caller counts the peaks of the waiters ahead of
it, so nobody takes their room. A waiter that does not fit holds nobody back who asks for less: the
smaller request passes it. "Fits" is the gate's own answer: no more than MemAvailable and the ARC
credit, less what runs and what the caller has reserved itself. After 8 such starts a smaller one passes it only
if it cannot delay it: the waiter, the request and whatever started after the waiter came and still runs
fit together into what is there once the older runs have ended (what is free now, and the declared peaks
of the runs older than `growth_window_s`). So it waits for nothing but what ran before it, and a long old
run does not leave the rest idle. The waiter is delayed by nothing that started after it only as far as the
declarations do: a run that declared more than it holds gives back less than counted, and the waiter can
then wait for the small ones started on that count. Passes count only while a seat or a
reservation is running. A waiter that does not fit although nothing runs stays passable (nobody's end
would make room for it) and says so once, with what it asked and what is available.
A running seat counts its full peak for `growth_window_s`, then 0: by then its use is in
MemAvailable. `--floor-slots 1` lets a job larger than the free memory run when nothing else does.

A run inside a run (the running seat `$CIDA_ADMIT_HELD` names, else one a parent process holds when
the environment was cleared) that asks for no more than the outer one holds starts directly; a larger one is gated on memory, without the outer one counted and without queueing.

Without a user manager (or with `--no-scope`) `admit run` starts the command as its own child and
passes TERM, INT and HUP on. There is then no scope: no `MemoryHigh`, no `TasksMax` and nothing for
the watcher to pause or stop. The peak is still measured, and the largest of three readings
counts: what the job's cgroup (or the nearest one above it with `memory.peak`) grew by, when the job
is alone in it (only `cida` and its ancestors, in the whole subtree) and that peak rose during the
run; and the largest sum of anonymous, shared and swapped memory over the command's process tree,
looked at every half second, less often when a look takes long (it misses a shorter spike, file cache and processes that left the tree);
and the largest single process that ended, as the kernel keeps it (only where it is larger than
before the command started: it survives `exec`). Without the first of these, work
spread over several short processes is measured too low. A page that several processes share counts once
(`smaps_rollup`). With a cgroup reading nothing above its peak plus swap peak is recorded, and a
figure above the machine's memory is never recorded; a stored one is ignored, so that its class is
treated as never measured (its default, else alone as unmeasured) and is measured again. Under a
memory limit of the caller the margin of a measured peak counts only as far as the limit leaves room.
Where none gives a figure the run is reported "unmeasured" and nothing is recorded. A measurement
is used from the next run of the class on, unless the caller passes `--peak-mib`, which always wins;
a figure that should only count until then belongs in `--class-defaults`.

`cida run` takes a place too: a ready item that waits for memory holds a waiting seat (a landing and
its check as `queue`, the others as `normal`), a started job a running one. A seat that needs more
than is free, the dispatcher's headroom floor included, is passed like any other. "Free" is the
gate's figure, ARC credit included. A job is inside its own item's run and no other: the dispatcher
names the seat in the job's environment, and for a job that clears it the seat covers the process
tree of that job only. While the ledger takes nothing, the dispatcher gives up its waiting seats.

`admit overdue` lists who holds a seat for longer than its class takes, for an alarm. It only reads,
runs as any account that admits (the seats, `gate.lock` and `durations.json` are 0660 for their
group) and takes `--shared-dir`, `--state-dir` and `--config`. Exit 0: nothing is
overdue; 3: something is; 1: the seats or the record cannot be read, or `gate.lock` cannot be had in
10 s. One line per finding, `key=value`, never a path or an argument:

```
overdue state=running class=<kind> pid=<n> uid=<n> host=<name> age_s=<n> limit_s=<n> longest_s=<n> id=<seat>
overdue state=waiting class=<kind> pid=<n> uid=<n> host=<name> age_s=<n> limit_s=120 longest_s=<n> id=<seat>
no-history state=running class=<kind> pid=<n> uid=<n> host=<name> age_s=<n> id=<seat>
```

The times are those of `admit run` and of the jobs of `cida run` that ended with 0: the last
`peak_window` of each class, in `durations.json` in the seat directory. The limit is twice the longest
of them and at least 3600 s; a longer run is recorded as the limit, so that a class that really grew
gets there in a few runs. A class without history is listed as `no-history` and is not overdue. A
waiter is overdue when no seat runs and it has waited more than 120 s. Work that holds no seat
(`admit reserve`, jobs a restarted dispatcher adopted) does not count as running, so a waiter beside
it is reported. `cida nix` bookings give
no times: their end is not seen.

Not covered: `admit reserve` counts the seats, but its own reservation stays in its account's
`reservations.json`, which other accounts do not read; jobs a restarted dispatcher adopts have no
seat.

### run and enter: only what admit itself started

Eligibility by exclusion is the wrong principle: a watcher that stops “anything that looks
like a runaway” can be handed a desktop login scope (`session-c1.scope`, the compositor) and
stop the compositor. So the watcher may stop **only what admit itself started**. There is no
attach to a scope or a pid admit did not create: pid mode, `attach`, `--reserve` (a reservation
without a process) and `release` do not exist any more, and neither do session scopes, app
scopes or services — no reservation can name them.

`cida admit run --class <c> [--peak-mib <n>] [--state-dir <d>] [settings flags] [--json] --
<command...>` is the gate plus the start: it takes its snapshot first (the refault reading
sleeps between two counter reads, outside any lock), then under the lock loads, counts live
reservations, decides with want 1 (an unmeasured class is admitted alone, as the gate does),
and when admitted adds a `pending` reservation — the decision + reservation is one critical
section with no sleep and no process spawn inside it. Refused, it prints the gate's reasons
exactly and exits 3, starting nothing. Admitted, it creates a transient systemd user scope
itself and runs the command inside it:

```text
systemd-run --user --scope --quiet --collect --unit=cida-admit-<id>.scope \
  --description="cida admit <id> (<class>)" [--property=MemoryHigh=<stop_kib*1024>] -- \
  cida admit enter --id <id> --state-dir <dir> -- <command...>
```

with inherited stdio (the decision text and the `scope:` line go to stderr, so stdout stays the command's); `run` waits and exits with the command's status (128+signal when
signalled). `MemoryHigh` is set at the stop threshold only when `stop_over_reservation`
(`--stop-over-reservation`) is enabled for a class in `stoppable_classes`, so the kernel
reports `high` in the scope's `memory.events` when it crosses; by default no `MemoryHigh` is set. The `systemd-run`/`systemctl`
program paths are overridable by the hidden `--systemd-run`/`--systemctl` flags (for tests);
if `systemd-run` cannot be spawned, the pending reservation is removed and `run` exits 1 —
fail closed: the command is NOT started outside a scope. When the child has ended, `run`
checks the reservation under the lock: still `pending` means `enter` never ran, the scope
could not be started — it prints `cida admit: the scope could not be started (systemd-run
exited <n>)`, removes the reservation and exits **5**; armed or gone (the normal case) keeps
the command's status (and any leftover is removed as cleanup of last resort).

A `systemctl show` that fails or takes over 10 s is asked again, up to four times with growing
waits, before `enter` refuses.

`cida admit enter --id <id> --state-dir <dir> -- <command...>` is internal (run inside the
scope; it is marked internal in the usage). It refuses with exit 4 — and does not start the
command — unless its own cgroup (from `/proc/self/cgroup`) ends in `cida-admit-<id>.scope` for
a `pending` reservation of this boot and uid; then it asks `systemctl --user show` for the
InvocationID and ControlGroup, stats the cgroup directory for its inode, turns the reservation
`armed` under the lock with those fields, spawns the command (inherited stdio), and afterwards
records the scope's peak with the peak recorder and removes the reservation. The recorded peak
is `max(memory.peak + memory.swap.peak, committed)`: the scope's two high-water marks read
at the end (an upper bound of its committed size, since the peaks need not coincide), because
under `memory.high` the rest of a throttled worker is swapped and `memory.peak` alone — RAM
only — would record far too little; at the end the live sizes are already ~0, so they cannot be
used alone.

For a reservation with a stop threshold (`stop_kib > 0`), `enter` also checks that
`memory.high` was actually applied: the file must hold `stop_kib*1024` rounded to the page
size (any value within 4096 bytes). If it does not — file absent, `max`, or another number —
the memory controller is not delegated to the user scope, systemd has silently ignored
`--property=MemoryHigh=`, no `memory.events` will ever fire and the watcher cannot stop this
worker. `enter` then prints one line to stderr, `cida admit enter: warning: memory.high is not
applied to <unit> (memory controller not delegated?); the watcher cannot stop this worker`,
sets the reservation's `stop_kib` to 0 under the lock (the watcher does not treat it as
stoppable and `list` shows it as not stoppable), and starts the command anyway. The delegation
needed is the **memory controller for user scopes** — default on systemd user managers with
cgroup v2 delegation (`Delegate=memory` on `user-<uid>.slice` / the user manager). Without it,
a worker still runs scoped and reserved, but nothing can stop it.

### watch: stopping a runaway of our own, event-driven

`cida admit watch` is an alias for `cida guard` (ship [`systemd/cida-guard.service`](systemd/cida-guard.service)
only; see the `guard` section below): it accepts the same flags and runs the identical event-driven
daemon, with no cron and no periodic re-check job. It is single-instance: it holds an exclusive
non-blocking lock on `<state_dir>/guard.lock` for its whole life, so a second long-running `admit watch`
or `guard` over the same state directory exits 1 at once naming the lock (nothing armed, nothing
signalled); `--once` takes no lock, and the kernel releases the lock when the process exits however
it exits. It is event-driven: inotify on the state directory (create/moved-to/delete/close-write of
`reservations.json`) and, per armed scope, on `<cgroup>/memory.events`, with a blocking `poll`
whose timeout is the next real **deadline** — a pending-reservation expiry, or a confirm
re-check while a scope is over its threshold. When nothing is armed and nothing is pending it
blocks without timeout. Those two deadlines are the only timers; `confirm_interval_ms` exists
only while a scope is over its threshold.

On a wake for an armed reservation with `stop_kib > 0` when `stop_over_reservation`
(`--stop-over-reservation`) is enabled, it re-verifies identity (below), reads
`memory.stat` (`anon + shmem`) and `memory.swap.current`, and counts a sample when this
committed size is at or over `stop_kib`, resetting to 0 below it. Swap is included because
under `memory.high` the kernel swaps anonymous pages out instead of letting them stay resident:
a runaway tree would otherwise sit at its threshold in RAM while its real size keeps growing. Samples are kept only in memory; nothing about
them is persisted. Below `stop_samples` over-threshold samples it sets a confirm re-check
deadline `confirm_interval_ms` later. Every armed scope is also evaluated once at watcher start
and whenever the reservation file changes (a new arming). A reservation whose cgroup directory
is gone is removed; pending reservations older than `reservation_ttl_s` are removed at their
deadline. `--once` evaluates every armed reservation once and exits (for tests and a manual
look; one evaluation = one sample, unless combined with `--confirm-now`, which takes the
confirm samples back to back). `--dry-run` changes NO state at all — no reservation write, no
stops file, no notify, no peak recording, no signal — and prints `would stop` lines.

The stop (`stop_group`): every scope that reached the stop condition in this wake-up is
TERM-ed through its unit (`systemctl --user kill --signal=SIGTERM --kill-whom=all <unit>`,
identity re-verified immediately before the signal), then ONE shared grace of `grace_s` for all
of them (a deadline of the same event loop, not a sleep per scope), then KILL for each scope
still existing with its identity still matching. Signals go through the unit abstraction only,
never by pid. Per stopped scope it logs exactly one line to stdout (the journal), e.g.
`cida-admit: stopped builder <id> at 4.0 GiB committed of declared 2.0 GiB (factor 150 %, 2
samples), TERM then KILL after 10 s`, appends the same line with an ISO-8601 UTC timestamp to
the stops file, runs the optional `notify_cmd` (default none) with the line as its single
argument, records the observed peak (`memory.peak` just before the TERM) and removes the
reservation. A failure of any one step never prevents the others.

**Identity check at the moment of every signal** (`verify_identity`): all must hold or nothing
is sent for that reservation (one `cida-admit: not stopping <id>: <what differs>` line is
logged, and the reservation dropped if the unit is gone): the reservation is `armed`; its boot
id equals the current boot id; its unit is `cida-admit-<id>.scope` for its own id;
`systemctl --user show <unit> -p InvocationID -p ControlGroup -p Description -p ActiveState`
returns the recorded invocation id, a ControlGroup whose last component is the unit name and
equal to the recorded cgroup, the description `cida admit <id> (<class>)`, and `active`; the
cgroup directory inode equals the recorded one; the owner uid equals the watcher's uid; and
the watcher's own cgroup is not that cgroup (and not inside it).

**What `memory.high` does to the worker.** The scope's `MemoryHigh` is the stop threshold
(declared peak times `stop_factor_percent`), so from that point the kernel also throttles the
worker: it reclaims and swaps its pages and slows its allocations. This is wanted: it slows a
runaway down while the watcher confirms it over `stop_samples` readings, and it is why the stop
is judged on anon + shmem + swap.

**What a lead sees when its worker was stopped.** The watcher sends TERM, and after the grace
KILL, to the whole scope, so the command ends by signal and `cida admit run` exits with 128 plus
that signal (143 after TERM, 137 after KILL). The reason is the one line in the stops file
(default `<state_dir>/stops.log`, setting `stops_file`, one line per stop with a UTC timestamp):
`cida-admit: stopped <class> <id> at X GiB committed ... of declared Y GiB`, the same line the
journal holds. The worker's observed size is recorded as its class peak, so the next declared
or measured peak is larger. A lead that gets 143 or 137 from `admit run` reads that file.

Ship [`systemd/cida-guard.service`](systemd/cida-guard.service) only (`ExecStart=/usr/bin/env cida guard`,
`Restart=always`, `RestartSec=2`, `Nice=10`, no resource limits); nothing is installed or
enabled by the program. `cida admit watch` accepts the same flags (`--dry-run`, `--once`,
`--confirm-now`, `--no-psi`, `--psi`, `--log`, `--state-dir`, `--config`) and runs the same daemon,
so no separate watch unit is shipped. The unit sets
`Environment=PATH=%h/.cargo/bin:%h/.local/bin:/usr/local/bin:/usr/bin` so `/usr/bin/env cida`
finds the binary: `cida` must be on one of those paths (or edit `ExecStart` to a full path).
At startup the daemon creates the state directory if needed and arms its inotify watch (and PSI
trigger unless `--no-psi` or `--once`) before its first read; a watch or trigger that cannot be
armed makes it exit 1 (the unit restarts it) rather than block forever unwatched, and in loop mode
it exits only on error (a failed `poll` is an exit-1 error, an interrupted one is retried). Leads
should start workers through `cida admit run`.

### For leads: starting a worker through `cida admit run`

```sh
cida admit run --class agent --peak-mib 4096 -- claude-go --name w1 -- -p "task"
```

| What | How it works |
|---|---|
| Class | `agent`, `builder` or `reviewer` (the stoppable classes). A class admit has measured needs no `--peak-mib`; a class it has never seen is declared with `--peak-mib` or admitted alone with the unmeasured assumption. |
| Output | The decision text (or `--json` document) goes to stderr. Stdout, stdin and the exit status belong to the command, so a worker that prints JSON stays parseable. |
| Refused | Exit 3, nothing started, the reasons on stderr. Start the worker later, after memory has been released; do not retry in a loop. |
| Scope not started | Exit 5 (`the scope could not be started (systemd-run exited <n>)`): `systemd-run` failed before `enter` armed anything; not the command's status, and no reservation is left. |
| Started | The command runs in its own scope `cida-admit-<id>.scope` and holds a reservation until it ends. Other leads' decisions count what is still unused of its declared peak. |
| Stopped by the watcher | Exit 143 (TERM) or 137 (KILL); the reason is the line in the stops file (`<state_dir>/stops.log`). |
| Needs | `cida` on PATH, a systemd user manager (`systemctl --user`), and for stops/pauses the guard unit running (`systemd/cida-guard.service`, enabled by whoever owns the host). Without the guard a worker is still scoped and reserved, but nothing stops or pauses it. |
| Not for | Anything admit did not start. The watcher cannot be pointed at another process, a service or a session scope. |

### guard: the event-driven guard, victims, requeue-once

`cida guard [--dry-run] [--once] [--confirm-now] [--no-psi] [--log <file>] [--state-dir <dir>] [--config <path>] [settings flags]`
is the long-running guard (ship [`systemd/cida-guard.service`](systemd/cida-guard.service) as a
user unit, `Restart=always`; nothing is installed by the program). `cida admit watch` is an alias
for `cida guard` with identical flags (including `--no-psi` and `--psi`) and PSI behaviour. It is
fully event-driven —
no polling interval and no cron: it registers the kernel **PSI trigger** on
`/proc/pressure/memory` (`some avg10/60` stall `psi_trigger_stall_us` within
`psi_trigger_window_us`, `--no-psi` opts out — and `--once` never opens the pressure file),
watches the state directory and, per armed scope, both `<cgroup>/memory.events`
(`memory.high` crossings) and `<cgroup>/pids.events` (process-ceiling hits), and blocks in
`poll` until the next real deadline (grace, confirm re-check, pending expiry).
If the pressure trigger is lost while running (the kernel reports `POLLERR`/`POLLNVAL`
on the pressure file), the guard logs one `cida-guard: pressure trigger lost (...)` line and
exits 1 so the unit restarts it with a fresh trigger; it never guards deaf on stale
snapshots. Paused scopes are not signalled on that exit: the restarted guard recovers and
resumes them.

On a **PSI pressure event** it first sweeps process ceilings (below), then looks at swap:
the guard does nothing in the normal case, and steps in only when swap stays active —
`pswpin` at or above `guard_swapin_gate_per_s` over a lookback of at least
`guard_swapin_window_s` seconds, confirmed by PSI `full` `avg10` at or above
`pressure_full_gate` or by
anonymous refaults over the same window. Then it **pauses the youngest** verified armed factory
scope regardless of class or `stop_kib` (`SIGSTOP` through `systemctl`, never a kill): older workers are left alone to finish,
the paused worker keeps its reservation, and no requeue mark is written. A pause and the
matching resume each append one `stops.jsonl` record (`paused_active_swap` /
`resumed_swap_quiet`). The pause record is written before the signal, and a signal that
`systemctl` does not confirm counts as sent. When swap-in falls below `guard_resume_swapin_per_s`
and PSI `full` `avg10` below `pressure_full_gate`, the scope is resumed (`SIGCONT`); a paused scope
that vanishes is dropped without a signal, one that `systemctl` gives no answer about stays paused
and is asked about again. At most one pause per `guard_pause_cooldown_s`. `--once` runs one
evaluation pass (ceilings, predicate, pause, resume) and exits; `--dry-run` logs/plans
without signalling and writes no events; `--confirm-now` keeps its meaning for the
over-reservation watcher leg (which runs only when `stop_over_reservation` /
`--stop-over-reservation` is enabled). Swap fullness is never read; the kernel's out-of-memory
handling stays the final anchor.

Single-instance: a long-running guard or `admit watch` holds `guard.lock` in the state
directory for its whole life (a long-running `--dry-run` included); a second `guard` or
`admit watch` over the same directory fails fast with one line naming the lock and exits 1
before arming any watch or touching any scope, so two guards never double a pause/resume
decision. `--once` (with or without `--dry-run`) takes no lock and stays usable for
inspection while the service runs; `cida status` and `cida admit list` never take it. The
lock is released by the kernel on exit however the process dies — no pidfile, no stale-lock
cleanup — and a restarted guard re-acquires it and recovers its paused scopes from
`stops.jsonl`.

The **process ceiling** is immediate, not sampled: `admit run` sets `TasksMax` (`tasks_max`)
on the scope it creates, and the guard stops a scope in a single sample when `pids.events`
shows `max` above zero or `pids.current` exceeds `tasks_max` — a fork bomb is a fault, not
load, so it never waits for `stop_samples`.

Every stop the watcher or the guard sends appends a structured record to `stops.jsonl`
(`stops_events_file` setting, default `<state_dir>/stops.jsonl`): timestamp (UTC ISO-8601),
id, unit, class, repo, work-id, the reason (`over_reservation`, `pressure_over_reservation`,
`pressure_youngest`, `pids_ceiling`, `paused_active_swap`, `resumed_swap_quiet`; the two
`pressure_*` reasons are legacy and are no longer produced), a detail line, committed/current/peak KiB, the
reservation, pids current/max, and whether the work was requeued or restart-blocked. When the
stopped scope carried a `--work-id`, the stop also writes the **requeue-once** mark in
`requeue.json`: the work goes back into its queue exactly once (`requeued`). A blind
`cida admit`/`admit run` for a marked work-id is refused (`stop-marked`); `--from-requeue`
consumes the single requeue (`retrying`) and a clean exit of that retry clears the mark. A
second stop of the same work-id **blocks** it (`blocked`) — never admitted again, not even with
`--from-requeue` — until `cida guard clear <work-id>` removes the mark. `cida guard requeued
[--json]` lists the marks; the kernel OOM killer remains the final anchor, not replaced.

### status: one fast lock-free reading for humans and the bar

`cida status [--json]` (identical as `cida guard status [--json]`) is the single fast state
command, built for a human and for the desktop bar (`cbar`): lock-free (it never takes
`reservations.lock`) and sleep-free (the probe reads with a zero window), reading `/proc`
(`meminfo`, `pressure/memory`, ZFS `arcstats`) and the cgroup v2 files of every live
reservation directly. It reports:

- live admitted workers: id/work-id, class, repository, state (`pending`, `expired`, `armed`,
  `armed-gone`), whether the guard has paused the worker for sustained active swap
  (`paused`, `paused_at`, derived lock-free from the stop events), whether stoppable, the reservation and stop threshold, current / committed
  (`anon + shmem + swap`) / peak memory, and pids current against its ceiling (`pids.max`,
  falling back to the reservation's `tasks_max`);
- system memory: `MemAvailable`, ARC available/reclaimable/credit, total reserved
  now, the budget (available + credited ARC − reserved, no reserve subtracted), the guard floor (deprecated, still reported as `guard_floor_kib` but no longer printed on the human line), PSI
`some` and `full` avg10/avg60, and the active-swap activity: swap-ins per second and
anonymous refaults per second (deltas against the previous reading kept in
`status-swap-cache.json` in the state dir; `null` with no previous reading), the
`swapin_gate_per_s`/`guard_swapin_gate_per_s` data gates, and `swap_active` (the
Slice-02 predicate: swap-ins at the gate together with anonymous refaults or PSI
`full`). Swap fullness is never reported;
- stops today: the count and the structured events from `stops.jsonl` whose timestamp starts
  with today's UTC date;
- the requeued/blocked work waiting in `requeue.json` (sorted by work-id).

```text
$ cida status
memory: free 54.0 GiB, reserved 3.2 GiB, budget 52.2 GiB, swapin 200/s, refaults-anon 50/s, pressure-full avg10 0.00 %
workers: 1
  step-1 builder [example/repo] armed reserved 3.0 GiB current 2.0 GiB committed 2.2 GiB peak 2.5 GiB pids 42/2500
stops today: 1
  2026-12-21T06:59:00Z step-1 builder pressure_youngest 2.2 GiB
requeued: 1, blocked: 0
  step-1 (requeued, stops=1, pressure_youngest)
```

`--json` prints one object (`timestamp`, `memory`, `workers`, `stops_today` as
`{count, events}`, `requeue`) with the same numbers. Exit 0 when the memory reading is
readable, 1 when it is unreadable (the report is still printed, `memory.unreadable` set, so
the bar sees the error), 2 on usage error. The usual settings flags apply (ARC
credit, guard floor, …); `--proc-root`/`--cgroup-root` are the hidden test roots, and
`--now-epoch <secs>` pins “today” for deterministic tests.

`cida status --textfile <file>` writes gauges for a metrics collector's textfile directory
instead, from the ledger and the dispatcher's `holds.json` and `events.jsonl`, so it keeps working
when the dispatcher does not. Run it with the same ledger and state directories as `cida run`.
Every value is unix seconds; ages are counted to the first one. A missing ledger, or one of these
that cannot be read, leaves the old file in place and exits 1.

| Gauge (`cida_..._timestamp_seconds`) | Value |
|---|---|
| `status` | the time of the reading |
| `work_waiting_since` | 0 while nothing waits or a job holds a live lease, else the later of the last end of a job and the oldest change of a waiting item: a ready slice or job, an order without slices, a running item whose lease ran out |
| `order_held_since{repo,order}` | the engine holds the order, or something of it, for a person: the earliest such hold. A slice of no order stands under its own id. A hold a person put never sets it |
| `order_replan_since{repo,order}` | a replan order without a slice, not held: when it was made |
| `failure_repeating_since{class}` | the first line of a class of failure in `events.jsonl` that has not ended: it ends when every repository named has landed something since the last line (`unstarted`: started something) or had no open work |
| `pass_owed_since` | the last finished dispatch pass while something is ready or running, else 0; absent before the first pass |
| `landing_owed_since` | while a slice could land, the later of the last landing and the earliest opening of those slices (a replaced slice counts from the first one); else 0 |

Held work and replan orders have their own gauges and do not set `work_waiting_since`.

## order

The job order of the runner dispatcher, as a library (`cida::order`): a pure function of the waiting jobs, the policy and the time each scope was last served. No I/O, no clock reads.

| Class | What |
|---|---|
| 0 | delivery of an infrastructure repository (the caller names them): its default-branch events, `queue/` and `queue-batch/` refs, dispatches, schedules, releases and unreadable runs; its other jobs follow the rules below |
| 1 | a landing waits on it: a push to the default branch, a queue batch (`queue-batch/...`), a release (a tag, or a `release.yml` / `release.yaml` workflow) |
| 2 | any other push of a priority organisation (the caller names them), and a `workflow_dispatch` run in such an organisation |
| 3 | everything else: other dispatches (first runs, census runs), schedules, pushes of other organisations, the update bot's `renovate/` branches and pull requests |

Within a class the scopes take turns, each oldest job first; the scope served longest ago goes first. Pull requests stay at the bottom of class 3. With a promotion age, a class-3 job that waited longer than it ranks as class 2 (never higher); `promotion_age_from` derives that age from the longest class-1 wait of a recorded window of at least six hours.

### The second decision: preemption

`cida::order::preempt::preempt(waiting, running, free_slots)` says which runs to cancel so that a better job does not wait for a slot to fall free by itself. There is no concurrency cap for class 3: the pool stays full of class-3 runs when nothing better waits.

- A waiting job of class 0, 1 or 2 with no slot free cancels the class-3 run that started most recently (the least work lost); the cancelled run's job goes back to the head of class 3 (`order_requeued`). Class 1 is served first: free slots go to the waiting jobs in class order, and only the jobs left without a slot cancel a run.
- One cancellation per waiting job: a run that is being cancelled already (`cancelling`) owes its slot to a waiting job, which then causes no second cancellation.
- Never a run of class 0, 1 or 2, and never a release (a tag or a release workflow), whatever its class.
- A run that was preempted before is not chosen again while another run that may be preempted is running; if every such run was preempted once, the youngest of them is chosen.

The result is the runs to cancel (the most recently started first) and the requeue order (the reverse: the run that started first goes first). The vectors are in `tests/fixtures/preemption-vectors.json`.

A replay line that carries `slots` and `running` also gets one dispatcher turn of preemption: the runs cancelled, the jobs put back at the head of class 3, the jobs that start in the turn, and at the end the count of preempted runs. `tests/fixtures/order-preempt.jsonl` is the full-pool case of the first-run pass: a pool of six slots, all running first runs, then a landing push arrives (it starts in the turn that cancels the youngest run), then a probe dispatch of a priority organisation (class 2) the same way.

`cida-order-replay [--infra-repo OWNER/NAME]... [--priority-org ORG]... [--promotion-age SECONDS] FILE` reads recorded queue snapshots (JSONL, one line per dispatcher cycle; the format is in the docs of `cida::order::replay`) and prints, per snapshot, the old order next to the new one, every job whose position changed with its old and new class, and the longest class-3 wait seen.

## ledger

A durable work-item ledger (`cida::ledger`, CLI `cida ledger`) where no piece of work can be lost.
State is stored on disk as a CRC32-framed append-only write-ahead log (`ledger.log`) paired with an
atomic compacted snapshot (`ledger.snap.json`) under an exclusive writer lock (`ledger.lock`);
readers (`show`, `list`, `why`) are lock-free. Default directory: `--state-dir`, else
`$CIDA_LEDGER_DIR`, else `$XDG_STATE_HOME/cida/ledger`, else `$HOME/.local/state/cida/ledger`.

Six item kinds are tracked: `order`, `slice`, `attempt`, `review`, `check`, and `landing`. Every
terminal outcome of every kind matches a row in the static successor table (`cida::ledger::rules::SUCCESSOR_TABLE`)
and atomically creates its successor in the same WAL record; no outcome is without a successor
except `landed` / `done` and `abandoned(reason, by)`. An `order` can become `done` only when its
plan is empty and every slice it ever commissioned (transitively across supersessions) is landed
or explicitly abandoned with a reason and actor. Running items hold renewable leases carrying
holder, PID, boot id, and expiry; `cida ledger reconcile` returns expired or dead-process leases
to `ready` and repairs any missing successor idempotently.

```text
cida ledger add-order --repo <host/org/repo> --requested-by <login@host> [--title <text>] [--id <id>] [--state-dir <dir>] [--json]
cida ledger add-slice --repo <host/org/repo> [--title <text>] [--order <id>] [--after <prereq>]... [--path <dir-or-file>]... [--repairs <red commit>] [--state-dir <dir>] [--json]
cida ledger show <item-id> [--state-dir <dir>] [--json]
cida ledger list [--state <waiting|ready|running|held|terminal>] [--kind <kind>] [--repo <host/org/repo>] [--json]
cida ledger why <item-id> [--state-dir <dir>] [--json]
cida ledger reconcile [--state-dir <dir>] [--json]
cida ledger rules [--json]
cida ledger start-slice <slice-id> [--json]
cida ledger lease <item-id> --holder <name> [--ttl <sec>] [--pid <n>] [--json]
cida ledger outcome <item-id> --outcome <kind> [--holder <name>] [...]
```

`list` says of each item its result, or what it waits for. `show` of an order gives its items with
start, end and result; `show` of a review, check or landing gives the git line that fetches its
commit. An item keeps its latest lease as `last_lease`, so that who held it stays readable.
Nothing is decided on it: where an older `cida` rewrites the item and drops it, only the shown
last holder is gone.
For a verdict `--reviewer` defaults to `--holder`, and `--base` and `--tip` to the review's range.

A lease without `--pid` lives by its renewals only: it holds until it runs out (`--ttl`, 300 s;
`renew` extends it), also over a reboot. With `--pid` it also ends when that process is gone.

`outcome` is for what somebody outside the engine says. What a job came to is taken only from the
holder of its lease (`--holder`); giving something up (`abandoned`) needs no lease, and neither
does what is said about a slice or an order that nobody holds. A commit said to be `landed` has
to be on the forge's main (`CIDA_FORGE_URL`); the tip of a verdict has to be kept by a ref: one
of cida's kept refs, or the forge's main. A build result is never taken here: that is
`cida hand-in`. Exit 1: the forge's main does not hold the commit; 75: the forge could not be
asked.

A repository is recorded as `<forge host>/<org>/<repo>`; `<org>/<repo>` is completed from
`CIDA_FORGE_URL`. A person is `<login>@<forge host>` in lower case. An id the ledger gives carries a
random part of that ledger (`ord-3fa2c1-0001`, kept in `ledger.tag`), so two ledgers never give
the same one.

## take and hand-in: our own workers

cida starts no worker. A worker of our own takes a piece of work and gives its commit back, and
uses nothing else of cida:

```text
cida take [<slice-id|attempt-id>] --holder <name> --zone <zone>... [--ttl <sec>] [--json]
cida hand-in <slice-id|attempt-id> --holder <name> --from <repository> --commit <full id>
             [--builder-maker <maker>] [--session <id>] [--json]
```

`take` leases the attempt to the holder (without an id: the oldest one that waits, of the zones
named; a repository the forge cannot show is asked once and its pieces passed over, and a forge
that does not answer is not asked a second time) and answers in one go with the repository, the slice's title and brief, tier, zone and
kind of work, the forge's main to build on, the commit a repair continues from and where it is
kept, and the review or log that sent it back. The lease lasts an hour unless `--ttl` says
otherwise; taking the same piece again renews it. Exit 0 taken, 1 refused, 3 nothing waits, 75
the forge could not be asked.

`hand-in` is for the holder alone. It fetches the commit by its id into a repository of cida's
own, so that no hook or filter of the worker's repository runs, and takes it only if it builds on
main, brings something new, rewrites nothing that is not ours and carries signatures that are not
bad. It keeps it under a ref and records the attempt as passed, built by the holder, as our own
worker's: it may be replayed when main moves. Who made it has to be said (`--builder-maker` or
`--session`), or no model could later be shown to be another than its maker; a person, whose
holder name is `<login>@<forge host>`, needs neither. Holder names in `cida-run-` are the engine's
own. Exit 0 taken, 1 refused (the piece stays the holder's), 2 usage, 75 the forge could not be
asked.

Both need `CIDA_FORGE_URL`; the kept commits are under `CIDA_WORK_ROOT`. Nobody else needs either:
to the forge a commit is just pushed.

## work: a workspace is opened and closed

A workspace is `<root>/<name>/` with one clone of main in `src/<repository>/` for each url,
`tmp/`, `target/`, `keep/` and a complete `work.json` (name, owner, task, opened at, and for
each clone its folder, repository and base commit); the root is `--root`, else
`$CIDA_WORKSPACES`, else the state home. A name starts with a letter or digit and is not
`closed.log`. `open` builds the workspace in `<root>/.opening-<name>`, renames it to
`<name>` and prints the path of each clone, one per line; a relative repository path is
kept absolute, and one that is no folder is refused. It refuses a name for which `<name>`, `.opening-<name>`, `.closing-<name>`
or `.deleting-<name>` is there, and a failed open removes what it made. `add` clones one
more repository into an open workspace (`--in`, else the one holding the current folder).

`close` (default: the workspace holding the current folder; `.` and a path below the
workspace work) treats the workspace as one. It fetches main for each clone from the
repository in `work.json` (the clone's remote settings play no part) and deletes only what
it has proved, judging again after renaming the folder to `.closing-<name>`; if that fails,
the folder is renamed back. `tmp/`, `target/` and ignored files go with the workspace.
`keep/` is for records that must survive: only close deletes it, and only when it is empty
or given up.

No git command runs in a clone before the workspace folder, `src/`, the clone and its
`.git` are real directories, git's top level is exactly the clone and its common directory
is its `.git`; this holds for `close`, `--give-up`, `drop-build` and `list`. Each clone
must be clean (ignored files do not count) and stash-free, and HEAD and every ref outside
`refs/remotes/` must name a commit that is on the fetched main: as an ancestor, or by
`git merge-tree` reproducing main's tree exactly (squash, rebase, merge; not for a tip that
changes nothing since its merge base), or with every commit not on main marked `-` by
`git cherry`, which never marks a merge. Content decides: an unlanded commit together with
its own revert, or an empty commit, beside landed work is taken as given up by its author.
A tag that the repository has under the same name with the same object is not work; `list`
and `remind` do not ask there and look at no tag, so only `close` refuses a local one. It also stays open with linked worktrees (also a
prunable one), with submodules (`.git/modules` or the folder of a tracked gitlink not
empty) and with files hidden from `git status` (assume-unchanged, skip-worktree). The
workspace stays open when its folder holds anything besides `src/`, `tmp/`, `target/`,
`keep/` and `work.json`, when `src/` holds anything that is no clone of `work.json`, and
when `keep/` is not empty. Anything open means exit 1, with each clone that still holds
something named; every git question fails closed - a failed, timed-out or unreadable call
means "not closed" and names the question. A main that cannot be fetched exits 75.
`--give-up <reason>` (non-empty) closes without those conditions. Deletion never crosses a
mount (checked before anything is deleted) and never follows a symlink.

There is no state beside the folders. `<root>/.lock` (never removed) is held only while a
name in the root is made or renamed, and a call that changes a workspace (`close`, `add`,
`drop-build`, `sweep`) holds a kernel lock on its folder. Close is: lock the folder, fetch,
judge, rename to `.closing-<name>`, judge again, rename to `.deleting-<name>`, delete,
write a line for each clone to `<root>/closed.log` (time, name, repository, owner, tip,
verdict). `--give-up` renames straight to `.deleting-<name>`, with no judgement. `open`,
`add`, `close` and `sweep` look once at leftovers, skipping a locked one: a `.deleting-*`
folder is deleted unjudged; a `.closing-*` folder is judged again after a fetch - landed is
deleted, and anything else, also a failed fetch, renames it back to `<name>`. An
`.opening-<name>` left by a killed `open` is never removed by cida; `open` names its path.

`drop-build` deletes build output and leaves the workspace open: what is in the
workspace's `target/`, and every folder in a clone that git ignores and that holds
`.rustc_info.json` or `CACHEDIR.TAG`. A folder that one of the caller's own processes uses
is skipped with a line: its cwd or executable lies inside, or its `CARGO_TARGET_DIR` or
command line names it.

`sweep` is the safety net for a nightly run, never the normal way. It finishes interrupted
closes and lists the rest with owner and reason. It closes nothing on its own without
`--unused <duration>` (for example `7d`; there is no default): with it, a workspace that
passes `close`, has no process with its cwd or executable inside, was opened longer ago
than that and has no file written since is closed by the same `close`. The sweep holds a
workspace before it looks at it (one in use by another call is only listed) and looks at
processes and writes again directly before the rename; a workspace with a process inside is
left alone, its build output too. The age is taken before the sweep's own fetch, and of a `.git` only the log of HEAD counts, so checking a
workspace does not make it younger. Any other that passes is listed as `all on main, not
closed`. With `--unused` it also drops, in the workspaces that stay, build output not
written for that long, by the rules of `drop-build`; a workspace whose main cannot be
fetched is left alone. It prints one line per thing caught ("forgotten: ...") and per
workspace left, then `caught <n>, freed <bytes>, open with work <m>`; `--json` gives the
same. `--dry-run` deletes nothing (it still fetches). Exit 75 when a main could not be
fetched.

`list` prints one line per workspace (name, repositories, owner, age, state), judged on the
clones' own `origin/main`; the state is `landed`, `uncommitted changes`, `<n> commits not
on main`, `stash`, one of the reasons above, or `unreadable:` with the reason. `remind`
picks the owner's workspaces from `work.json` alone, takes the five oldest, and only then
asks git, all within two seconds; a state not known by then is left out, it prints at most
one line of at most 300 characters, and always exits 0.

## run (dispatcher loop)

`cida run --executors <file.toml>` runs one self-regulating dispatch loop over the durable ledger
(`cida::dispatch`). On every job completion event and at least once per second it reconciles
expired/dead leases, samples host/cgroup memory and pressure sensors, commissions ready slices,
and starts every ready item that fits until none fits:

- **Fits**: effective headroom `H = min(MemAvailable + the ARC credit, finite cgroup limit - current)` minus
  outstanding startup allowances `B` minus the job's own allowance `A` is at least 4 GiB, and
  sustained memory pressure (`full` PSI >= 1% AND swap-out >= 10 MiB/s across two consecutive
  5-second windows) is false. Swap-in alone never vetoes; elapsed time never forces admission.
- **Isolation & peak learning**: each job runs in its own `systemd-run --user --scope` with
  `TasksMax` via `cida admit enter`. Before the scope exits, its cgroup `memory.peak` is saved
  both into the ledger item and `peaks.json`, raising the next allowance for that kind of job.
- **Executors**: commands live outside `cida` in a small TOML file (`[defaults]` and
  `[executors.<kind>]` with `command`, `timeout_secs`, `allowance_mib`, `exit_codes`, `outcomes`).
  `[executors.order]` also needs `max_slices`, the most slices its planner may add to one order.
  `[executors.slice]` is refused: a slice is worked by its attempt, review, check and landing.
- **Publication**: only `landing` is serialized per repository; attempts, reviews, and checks of
  the same repository run side by side.
- **Several slices of one repository**: a slice names what it changes (`add-slice --path`); while
  one is being worked, another with an overlapping path is not started. A slice without a path
  waits for nobody. When main moved under a reviewed change of our own builder, the check
  (before it runs) or the landing replays its commits on it without a worker: the unchanged change keeps its verdict and is
  checked again, a changed one is reviewed again, a conflict goes to a builder and counts as a
  repair round. From the replay until that slice has landed, or is held, no other landing of the
  repository runs. Commits that are not our builder's are never rewritten: one taken by
  `cida hand-in` is our own worker's, one recorded by hand (`ledger outcome`) is not.
- **A red main**: nothing lands on it, except a slice added with `--repairs <red commit>` (the
  full commit id), and only while main is at exactly that commit; the slice is built, reviewed
  and checked like any other. There is one such slice per repository at a time, it waits for no
  paths and no replay, no replacement or replan carries the mark over, and the CLI refuses it from
  inside a job. Code a worker runs as the same account can still call the ledger without the
  job's environment: only a sandbox around it closes that.
- **Restarts**: running jobs are journalled beside the ledger (`jobs/`) and adopted by the next
  dispatcher, so none is started twice. SIGTERM, SIGINT or SIGHUP (the latter unless it was
  started with it ignored, as `nohup` does) starts nothing new, waits `stop_wait_secs` (30) and
  leaves the rest running. One dispatcher per ledger (`dispatch.lock`). For an order run by hand,
  `--until-idle` ends the run once nothing is left to do.
- **Hold**: a running job finishes and its result is recorded; nothing new starts. `ledger hold`
  names what still runs.
- **Abandon**: builds, reviews and checks that run are ended first, with their whole process
  tree, and only then is the end written; until then the item is noted as given up (`ledger show`)
  and nothing of it starts. A running landing is not ended: the forge may still be taking its push
  when the client is gone. Where a landing is still open, the forge is asked whether it published
  before the end is written; one that did is recorded as landed (`landed_after_abandon`). A
  landing command that says when it begins to publish may be ended before that: it creates
  `$CIDA_PUBLISH_GATE.armed` at its start and `$CIDA_PUBLISH_GATE` exclusively (`set -C`) right
  before its push, and publishes nothing where that fails. A worker's lease holds no process of
  cida's and is not waited for. The note is in the ledger, so a restarted dispatcher carries it
  out; with no dispatcher running, nothing ends a job. A build, review or check of a slice replaced
  meanwhile is stopped too; its landing runs to its end.
- **A person's commit**: a slice that holds one is never rebased. Where main has moved under it,
  the landing is refused as a conflict and a new attempt waits for a worker.
- **Replays are bounded**: from the third replay on, a slice is the next one to land in its
  repository while it is being built, reviewed, checked or landed; only the repair of a red main
  goes before it. Waiting for a planner, a person or a hold, or given up, its place is free.
- **A lost commit**: the landing is tried `check_transport_limit` times; then the slice is held
  (`commit_lost`) and nothing is built again by itself.
- **No answer is no verdict**: a job whose program never ran (systemd did not start it, or
  `enter` could not confirm its scope after four tries) is released and started again after a
  growing wait, with no outcome and no repair round, and one `not_started` event after
  `check_transport_limit` tries. A `systemctl` that fails or is too slow never counts a running
  job as gone.
- **Truth of a landing**: the landing executor's `landed` command is asked before every landing
  and after any report but success (exit 0 contained, 1 not, else unknown). The attempt
  executor's `kept` command is asked before an attempt counts as passed.
- **Retries and bounds**: transport failures, invalid verdicts and queued landings wait
  `retry_wait_secs` (60), doubling up to `retry_wait_max_secs` (3600). A slice has
  `repair_rounds_max` (6) repair rounds; a check that cannot run `check_transport_limit` (6)
  times is held. Success needs exit status 0; an unknown outcome word is a failure.
- **Holds & self-check**: a ready item that is not started appends one JSON line to
  `holds.jsonl` when its reason changes and updates `holds.json`; any ready item that fits and stays unstarted for 5 seconds raises an
  `engine_fault` event in `events.jsonl` and triggers immediate reconciliation. A failure reason
  class that grows across completions (`reason_class_fault_threshold`, default 3 in 300 s) also
  raises an `engine_fault` event (`growing_failure_reason_class`) in `events.jsonl`.
- **`cida status`**: one lock-free screen showing items by state, landed per hour (1 h, 6 h, 24 h),
  unfinished work by reason, the oldest hold, engine faults, host CPU busy % from `/proc/stat`
  deltas (never load average), free memory, and paging rates (`swapin` and `swapout`).

## Running the factory

An operator needs four commands to run and observe the factory:

1. **Add or inspect work in the durable ledger** (`add-order`, `add-slice`, `list`, `why`, `reconcile`):
   ```text
   cida ledger add-slice --repo <host/org/repo> --title "<slice>" [--order <id>] [--after <prereq>]
   cida ledger why <item-id>
   ```
2. **Run the self-regulating dispatcher loop** with an executors file (the shipped one is
   [`executors/engine.toml`](executors/README.md)):
   ```text
   cida run --executors cida/executors/engine.toml
   ```
3. **Run the event-driven memory/PSI/TasksMax guard** (normally enabled via [`systemd/cida-guard.service`](systemd/cida-guard.service)):
   ```text
   cida guard
   ```
4. **Read the whole factory on one lock-free screen**:
   ```text
   cida status [--json]
   ```

Heavy `nix` invocations can also be booked through the same admission gate via `cida nix -- <args...>`
(or by placing a symlink named `nix` pointing to `cida` on `PATH`; `nix_check_mib` = 30720,
`nix_build_mib` = 4096, re-entry guarded by `CID_NIX_BOOKED=1`).

## Executors

[`executors/engine.toml`](executors/README.md) checks a commit on a fresh checkout and publishes it
by a fast-forward. cida starts no worker: an attempt and a review wait until somebody does them.
