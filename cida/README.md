# cida

What an agent or a person runs at the two ends of a change.

```text
cida push <lane> <topic> [REV]                       # put REV (default HEAD) into the push queue: refs/heads/queue/<lane>/<topic> on origin
cida main-push <rev> <lane> <topic> [--wait SECONDS] # the same for scripts; with --wait, block until the commit is in main
```

## push and main-push

A repository whose main takes pushes from a queue only is changed by pushing a queue ref. `cida push` refuses a lane or topic that is not a
`[A-Za-z0-9._-]` word (exit 2), refuses while a rebase is in progress and a ref with no commit ahead of `origin/main` (exit 2), and checks every
push error against what the forge holds: the pushed sha means the push landed, the value from before the push means it did not arrive and is
retried once after `QUEUE_PUSH_BACKOFF` seconds (default 3), anything else is a real error (exit 1). On success it prints
`queue-push: <sha> is queued as queue/<lane>/<topic>`.

`cida main-push` is the same for scripts (all its output goes to stderr). With `--wait SECONDS` it looks every 20 seconds until the commit is part of
`origin/main` (exit 0), is the tip of `queue-rejected/<lane>/<topic>` (exit 1) or the time is over (exit 2).
