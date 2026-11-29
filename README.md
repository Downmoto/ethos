# Ethos

Ethos 0.1.0 is a foreground Linux instance daemon with a host administration CLI. It manages one private instance home, a local control socket, lifecycle state, and graceful shutdown. Later milestones add workspaces, agents, and a network API.

## Build and start

Build with the pinned Rust toolchain:

```sh
cargo build --workspace --release --locked
```

Initialise the default home and run the daemon in the foreground:

```sh
target/release/ethos init
target/release/ethos run
```

In another terminal, inspect or stop the instance:

```sh
target/release/ethos status
target/release/ethos status --json
target/release/ethos stop
```

`run` writes structured logs to stderr. `stop` waits for the shutdown result after the daemon releases ownership. A second `init` validates an existing complete home without resetting its identity or configuration.

## Host commands

All commands accept `--home PATH`, including when it appears before a subcommand.

| Command | Action |
|---|---|
| `init` | Create and validate a private instance home without starting the daemon. |
| `run` | Own the home and run in the foreground until a signal or stop request. |
| `status [--json]` | Show live status, or the last durable state when stopped. |
| `config check` | Validate the configuration file without applying it. |
| `config show` | Show effective values and their sources. A running instance shows its active snapshot. |
| `reload` | Apply a valid live configuration change to a running instance. |
| `maintenance enter` | Close admission to new work while keeping host administration available. |
| `maintenance leave` | Reopen admission if critical services are healthy. |
| `stop` | Request shutdown and wait for the final result. |

Use `ethos --help` and `ethos <command> --help` for the CLI syntax. `SIGINT` and `SIGTERM` also request shutdown.

## Instance home

The home path comes from `--home`, then `ETHOS_HOME`, then `~/.ethos`. Ethos expands `~` using `HOME` and resolves the path to an absolute location. For a new home, its parent directory must already exist.

| Path under the home | Mode | Purpose |
|---|---:|---|
| Home directory | `0700` | Private instance boundary. |
| `config.toml` | `0600` | Owner-edited configuration. |
| `state.sqlite` | `0600` | Instance identity, run generation, and shutdown marker. |
| `instance.lock` | `0600` | Exclusive ownership while the daemon runs. The file remains after stop. |
| `run/` | `0700` | Runtime directory. |
| `run/control.sock` | `0600` | Local administration socket while the instance runs. |

Ethos rejects managed paths with unsafe types, ownership, or permissions. The local control socket is the only listener in 0.1.0.

## Configuration

`init` writes this file:

```toml
schema_version = 1

[logging]
level = "info"

[shutdown]
grace_seconds = 30
```

| Field | Accepted values | Source and change rule |
|---|---|---|
| `schema_version` | `1` | Required in the file. A different version is rejected. |
| `logging.level` | `off`, `error`, `warn`, `info`, `debug`, `trace` | Filters daemon events written to stderr. Defaults to `info` when omitted. A change requires restart. |
| `shutdown.grace_seconds` | Integer from `1` through `600` | Defaults to `30` when omitted. A valid change can be reloaded. |

`config show` labels each defaultable value as `file` or `default`. `config check` reads the file without changing the active daemon. After editing `config.toml`, run `reload` to apply a new grace period. Reload validates the whole file and rejects the entire change if a restart-class field changed. The active configuration remains in use after a rejected reload. Unknown fields, wrong types, and unsupported values are rejected.
