# cida

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

The agent letter of the forge family `cid`: what an agent or a person runs at the two ends of a change, to land it and to ask for its state.

The workspace also holds `cfrga`, the `cfrg land` and `cfrg observe` commands of `cfrg`. It moved here from the `cfrg` repository with its history.

The packages of this letter are the members of one Cargo workspace, each in a directory of its own.

| Package | Kind | What | Where |
|---|---|---|---|
| `cida` | library and three binaries (`cida`, `fleet-wait`, `cida-order-replay`) | Put commits into a repository's push queue (`cida push`, `cida main-push`), wait for a fact of a deployment (`fleet-wait`, `cida wait`), the memory admission gate, watcher and event-driven guard (`cida admit`, `cida guard`), the one lock-free state reading for humans and the desktop bar (`cida status`), the durable work-item ledger (`cida ledger`), the self-regulating dispatcher loop (`cida run`), and runner job ordering and preemption (`cida::order`, `cida-order-replay`) | [`cida/`](cida/README.md) |
| `cfrga` | library | The `cfrg land` and `cfrg observe` commands, consumed by `cfrg` | [`cfrga/`](cfrga/) |

CI is declared once, in `.ci/ccid.toml`.

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception (see `LICENSE` and `LICENSES/`).
