# Changelog

Releases of the `cida` package (`cida` and `fleet-wait`).

## Unreleased

- `cida work open` and `add` refuse an address that carries a user or a password (for http and https any user part, for another scheme a password), without repeating it: use git's credential helper.

## 0.5.0

### New: `cida work`, workspaces that are closed again

A workspace is a folder with one or more clones, opened and closed by the same hand, so
that no clone is forgotten.

- `cida work open <git-url>...` clones main into a new workspace; `cida work add` puts one
  more repository into it.
- `cida work close` deletes a workspace only when everything in it is proved to be on main
  where it came from: no uncommitted or untracked files, no stash, no commit or ref of its
  own, an empty `keep/`, and nothing beside the clones. Otherwise it stays, and each thing
  still open is named. `--give-up <reason>` deletes it anyway and records the reason.
- `cida work list` shows the open workspaces; `cida work remind` prints one short line for
  a hook.
- `cida work drop-build` deletes build output that no running process uses, and leaves the
  workspace open.
- `cida work sweep` is the safety net for a nightly run: it finishes interrupted closes and
  lists what is left; with `--unused <duration>` it also closes old workspaces that are all
  on main and drops old build output.

See the `work` section of `cida/README.md` for the exact rules.
