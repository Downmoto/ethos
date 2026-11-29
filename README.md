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
| `maintenance enter` | Close the operation admission gate while keeping host administration available. |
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

## Status and interrupted runs

`status --json` returns the live daemon's snapshot when its control socket responds. With no owner, it reads the last durable state under the instance lock. A held lock with no responding control socket returns `unavailable`.

Admission is the lifecycle gate for starting a managed operation. An admitted operation holds a guard until it finishes, so maintenance and shutdown can close the gate and account for operations already running. Version 0.1.0 has no agent or workflow operations that use this gate; `admitting` reports whether the gate would accept one.

| Field | Meaning |
|---|---|
| `instance_id` | Stable identity created by `init` for this home. |
| `run_generation` | Number of runs whose startup marker was committed. It increases before service startup. |
| `config_generation` | Successful live reloads in the current run. It starts at `0` on each run. |
| `state` | Lifecycle state from the table below. |
| `live` | Whether the reporting daemon still owns a live lifecycle. |
| `ready` | Whether critical services have resolved and the instance can serve unaffected operations. |
| `admitting` | Whether the lifecycle gate would admit a new managed operation. |
| `degraded` | Array of `{service, code}` causes for isolated optional services and dependents. |
| `clean_shutdown` | Last durable shutdown marker, shown only when no daemon owns the home. |

| State | Meaning |
|---|---|
| `starting` | Services are starting or recovering; admission is closed. |
| `ready` | Critical services are healthy; admission is open. |
| `degraded` | An optional failure was isolated; the gate remains open for unaffected operations. |
| `maintenance` | Host administration remains available; admission is closed. |
| `stopping` | Shutdown is in progress; admission is closed. |
| `stopped` | No owner remains after a clean shutdown. |
| `failed` | No owner remains and the last run has a dirty marker. |

`init` creates a clean marker with run generation `0`. Starting a run commits a dirty marker and increases the generation before services start. A confirmed stop writes a clean marker. A crash, failed startup after that commit, unknown service outcome, or expired deadline leaves the marker dirty. The next run invokes recovery hooks before dependent services start or admission opens. An unresolved critical recovery failure keeps the instance unready. `init` does not clear a dirty marker.

An abrupt exit can leave the socket path behind. A new owner checks its type and ownership before removing that stale socket. Use `status --json` and stderr logs to inspect a failed run; repair invalid configuration or database state before restarting.

## Errors and exit status

Ethos operation errors print a stable code and a diagnostic to stderr. The local control protocol uses the same codes. Exit status `0` means success; `2` covers invalid input, configuration, or a restart-required reload; `3` covers an occupied or unavailable instance; `4` covers critical, dependency, or deadline failure.

| Code | Meaning |
|---|---|
| `invalid_request` | Invalid local control request or lifecycle transition. |
| `invalid_config` | Invalid configuration, home, or durable state. |
| `restart_required` | Reload rejected a field that needs a process restart. |
| `instance_busy` | Another process owns the selected home. |
| `unavailable` | A required live owner or its control response cannot be reached or confirmed. |
| `critical_failure` | A critical service or required shutdown outcome failed. |
| `deadline_expired` | Shutdown exceeded its configured grace period. |
| `dependency_unavailable` | A service depends on an isolated, unavailable service. |

`stop` reports success only after the daemon releases its lock. If the connection breaks before the final response, the CLI reports `unavailable` even if the process later exits. A blocked hook can force process exit at the deadline; the durable marker remains dirty for recovery.

## systemd supervision

Install the Linux `ethos` binary at `/usr/local/bin/ethos`. This example uses a Linux system user named `ethosUser` to run the daemon and own its private home. On a host with `useradd`, create that account and initialise the home before starting the service:

```sh
sudo useradd --system --user-group --home-dir /var/lib/ethos --no-create-home --shell /usr/sbin/nologin ethosUser
sudo install -d -o ethosUser -g ethosUser -m 0700 /var/lib/ethos
sudo -u ethosUser /usr/local/bin/ethos --home /var/lib/ethos init
```

The `nologin` path varies by distribution. An existing account also works when `User=` names it and that account owns the home directory. See the [useradd manual](https://man7.org/linux/man-pages/man8/useradd.8.html) and [systemd execution manual](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html) for the account and `User=` settings.

Save this example as `/etc/systemd/system/ethos.service`:

```ini
[Unit]
Description=Ethos instance

[Service]
Type=simple
User=ethosUser
Environment=ETHOS_HOME=/var/lib/ethos
ExecStart=/usr/local/bin/ethos run
Restart=on-failure
RestartSec=5s
TimeoutStopSec=35s

[Install]
WantedBy=multi-user.target
```

Enable and start the service. systemd runs `ExecStart=/usr/local/bin/ethos run`:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now ethos.service
```

Check the running instance's readiness:

```sh
sudo -u ethosUser /usr/local/bin/ethos --home /var/lib/ethos status
```

The longer command selects the service account and its instance home. `ETHOS_HOME` in the unit applies to the daemon process; a separate terminal does not inherit it. For repeated host commands, an interactive shell function keeps those choices together:

```sh
ethosctl() {
  sudo -u ethosUser /usr/local/bin/ethos --home /var/lib/ethos "$@"
}
ethosctl status
ethosctl config show
```

When Ethos runs under your own account with the default `~/.ethos` home, `ethos status` is sufficient once the binary is on your `PATH`.

Without `ExecStop`, systemd sends `SIGTERM` on stop, which Ethos handles through its shutdown coordinator. Keep `TimeoutStopSec` above the configured `shutdown.grace_seconds`; the example allows five extra seconds above the default grace of 30 seconds. `Type=simple` tracks the foreground process but does not signal application readiness, so use `ethos status` to check it. See the [systemd service manual](https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html) for these directives.

## Container

On a Linux Docker host, build the image and create a private home beside this repository:

```sh
docker build -t ethos:0.1.0 .
mkdir -p -m 700 ethos-home
docker run --rm --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD/ethos-home,dst=/data" \
  ethos:0.1.0 init
```

Run the daemon in the foreground:

```sh
docker run --rm --init --name ethos --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD/ethos-home,dst=/data" \
  ethos:0.1.0 run
```

In another terminal, check readiness and stop it:

```sh
docker exec --user "$(id -u):$(id -g)" ethos /usr/local/bin/ethos status
docker stop --timeout 35 ethos
```

The bind mount preserves the instance home across containers. The container uses your host UID and GID so Ethos can own the private files. It publishes no network port; the control socket stays in the mounted home. Docker's stop timeout allows five seconds beyond the default Ethos grace period. Increase it if you raise `shutdown.grace_seconds`. See the [Docker bind mount](https://docs.docker.com/engine/storage/bind-mounts/), [run](https://docs.docker.com/reference/cli/docker/container/run/), and [stop](https://docs.docker.com/reference/cli/docker/container/stop/) documentation for these options.
