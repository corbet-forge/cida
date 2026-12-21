# Claude executors

`claude.toml` and the scripts beside it run one `cida` work item each. Needed: `bash`, `git`
(with commit signing configured for the account the dispatcher runs as), `jq`, and `claude`
logged in.

```
export CIDA_FORGE_URL=https://forge.example        # a repository is <url>/<org>/<repo>.git
export CIDA_REVIEW_CMD='my-reviewer --strict'      # request on stdin, first line LAND or FIX
export CIDA_REVIEW_NAME=my-reviewer CIDA_REVIEW_MAKER=not-anthropic
cida ledger add-order --repo org/repo --title "..."
cida ledger add-slice --repo org/repo --order ord-... --title "..." --brief "..."
cida run --executors claude.toml --until-idle
```

| Variable | Meaning | Default |
|---|---|---|
| `CIDA_FORGE_URL` | forge base URL or directory | required |
| `CIDA_REVIEW_CMD`, `_NAME`, `_MAKER` | reviewer command, its name and maker | required |
| `CIDA_CHECK_CMD` | check run on a fresh checkout | `cargo test` |
| `CIDA_LAND_CMD` | publishing command (`CIDA_LAND_URL`, `CIDA_ITEM_COMMIT_ID`) | fast-forward `git push` |
| `CIDA_CLAUDE_CMD` | builder program | `claude` |
| `CIDA_WORK_ROOT` | clones, logs, kept commits | `~/.local/state/cida/work` |
| `CIDA_TRANSPORT_BACKOFF_SECS` | pause before a failure the engine retries at once | `60` |

Models, effort and the builder's allowed tools are arguments in `claude.toml`. Built commits are
kept in `$CIDA_WORK_ROOT/keep/<org>/<repo>.git` under `refs/cida/attempts/`; logs are in
`$CIDA_WORK_ROOT/logs`. The builder is not sandboxed: its tool list limits it, nothing else.

The reviewer's maker must differ from the builder's (`anthropic`), or the ledger rejects every
`LAND` and asks for a new review.
