# Ethos

Ethos 0.2.0 is a foreground Linux daemon for private workspaces, projects, saved agent definitions, and persistent session metadata. A host CLI manages the instance; authenticated clients use a local HTTP API through an HTTPS reverse proxy. Model execution, turns, tools, and live backup arrive in later milestones.

## Start an instance

Build with the pinned Rust toolchain and initialise a fresh home:

```sh
cargo build --workspace --release --locked
target/release/ethos init
target/release/ethos api token create
target/release/ethos run
```

Save the token printed by `api token create`. Ethos stores only its hash and prints the token once. Run the daemon in the foreground; it writes structured logs to stderr. In another terminal, check readiness or request a clean stop:

```sh
target/release/ethos status --json
target/release/ethos stop
```

The home path comes from `--home PATH`, then `ETHOS_HOME`, then `~/.ethos`. All host commands accept `--home` before the subcommand. A new home's parent directory must already exist. A second `init` validates an existing complete home without resetting it. An existing 0.1.0 database has schema version 1 and is rejected by `init` and `run` without modification; use a fresh home for 0.2.0.

| Host command | Purpose |
|---|---|
| `init` | Create or validate a private instance home. |
| `run` | Own the home until `SIGINT`, `SIGTERM`, or `stop`. |
| `status [--json]` | Read live status, or the last durable state after stop. |
| `config check`, `config show` | Validate the file; inspect effective values and their sources. |
| `reload` | Apply a valid change to the shutdown grace period. |
| `api token create`, `api token rotate` | Issue or replace the one active API credential, while stopped or running. |
| `maintenance enter`, `maintenance leave` | Close or reopen admission to new mutations. Reads remain available. |
| `stop` | Request shutdown and wait for ownership to be released. |

`api token rotate` revokes the old token for new requests. If a token is lost, rotate it; it cannot be recovered from the database. Use `ethos --help` for command syntax.

## Instance home and configuration

An instance home is private to one operating-system user. Ethos rejects unsafe ownership, file types, and permissions. The main layout is:

```text
~/.ethos/
  config.toml              # 0600; owner-edited configuration
  state.sqlite             # 0600; instance state and API credential hash
  instance.lock            # 0600; exclusive instance ownership
  run/control.sock         # 0600; host-only administration while running
  workspaces/              # 0700; portable workspace directories
    <workspace-id>/        # 0700; workspace.toml, workspace.sqlite, workspace.lock,
                           #       agents/, projects/default/, projects/<project-id>/
```

The home and other managed directories use mode `0700`. Workspace and project manifests and agent definitions use mode `0600`. Workspace directories contain no instance credential or absolute home path. The `default` project is internal and hidden from project lists. IDs are canonical lowercase UUIDs; names are editable labels.

`init` writes this `config.toml`:

```toml
schema_version = 1

[logging]
level = "info"

[shutdown]
grace_seconds = 30

[api]
listen = "127.0.0.1:8765"
```

| Field | Values and changes |
|---|---|
| `schema_version` | Required; currently `1`. This is the TOML schema, separate from the instance database version `2`. |
| `logging.level` | `off`, `error`, `warn`, `info`, `debug`, or `trace`; defaults to `info`; change requires restart. |
| `shutdown.grace_seconds` | Integer from `1` through `600`; defaults to `30`; can be reloaded. |
| `api.listen` | Loopback address with a nonzero port; defaults to `127.0.0.1:8765`; change requires restart. |

An omitted `[api]` section in a version-2 home uses the default without rewriting the file. `config show` labels each defaultable value `file` or `default`. `config check` validates without applying changes. `reload` validates the whole file and leaves the active snapshot intact if a restart-required field changed. Unknown fields and invalid values are rejected. Each concurrently running instance needs a distinct API port.

## HTTPS access

Ethos serves HTTP on loopback and requires `Authorization: Bearer <token>` on every `/v1` request, including health. Run an HTTPS reverse proxy on the same host or in the same network namespace. With the default listener, [Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve) can provide a tailnet-only HTTPS URL:

```sh
tailscale serve --bg http://127.0.0.1:8765
tailscale serve status
```

The proxy must forward the `Authorization` header. It terminates TLS on the client-facing side and sends local HTTP to Ethos. A proxy in a separate default Docker container has its own loopback address, so it cannot reach Ethos at `127.0.0.1:8765`. Use the host network namespace or another shared namespace. Keep the Ethos listener on loopback and do not publish its HTTP port directly. Browser CORS is disabled by default.

## API walkthrough

Set `API_BASE` to the HTTPS URL from your proxy. Paste the token at the `read` prompt so it stays out of shell history:

```sh
API_BASE=https://your-node.your-tailnet.ts.net
read -r ETHOS_TOKEN
curl -fsS -H "Authorization: Bearer $ETHOS_TOKEN" "$API_BASE/v1/health"
```

Create a workspace, visible project, and saved agent. Copy each returned `id` into the corresponding shell variable:

```sh
curl -fsS -X POST "$API_BASE/v1/workspaces" \
  -H "Authorization: Bearer $ETHOS_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"Research"}'
WORKSPACE_ID='<workspace-id>'

curl -fsS -X POST "$API_BASE/v1/workspaces/$WORKSPACE_ID/projects" \
  -H "Authorization: Bearer $ETHOS_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"Notes"}'
PROJECT_ID='<project-id>'

curl -fsS -X POST "$API_BASE/v1/workspaces/$WORKSPACE_ID/agents" \
  -H "Authorization: Bearer $ETHOS_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name":"Assistant","model":{"provider":"example","name":"model"},"options":{},"capabilities":[]}'
AGENT_ID='<agent-id>'
```

The provider and model strings are saved identifiers; 0.2.0 does not execute a model. Create a session in the visible project and read it again:

```sh
curl -fsS -X POST "$API_BASE/v1/workspaces/$WORKSPACE_ID/sessions" \
  -H "Authorization: Bearer $ETHOS_TOKEN" -H 'Content-Type: application/json' \
  -d "{\"agent_id\":\"$AGENT_ID\",\"project_id\":\"$PROJECT_ID\"}"
SESSION_ID='<session-id>'

curl -fsS -H "Authorization: Bearer $ETHOS_TOKEN" \
  "$API_BASE/v1/workspaces/$WORKSPACE_ID/sessions/$SESSION_ID"
```

Omit `project_id` on session creation to select the hidden default project. The response then contains `"project_id":null`; the database retains the internal `default` ID.

## HTTP API reference

All routes below begin with `/v1`. Here `W`, `P`, `A`, and `S` are workspace, project, agent, and session UUIDs. Requests and responses use JSON. A create returns `201` with `Location`; other successful reads and updates return `200`. File-backed resource reads and writes carry an `ETag` with a quoted file revision.

| Method and path | Request | Response |
|---|---|---|
| `GET /health` | None | `{ "api_version": 1, "status": {...} }` |
| `GET /workspaces` | Optional `?cursor=W` | Page of `{id,name,status}`; isolated entries have `name:null`, `status:"isolated"`. |
| `POST /workspaces` | `{ "name": "..." }` | `{id,name}` |
| `GET /workspaces/W` | None | `{id,name}` |
| `PATCH /workspaces/W` | `If-Match`, `{ "name": "..." }` | `{id,name}` |
| `GET /workspaces/W/projects` | Optional `?cursor=P` | Page of `{id,workspace_id,name}`; hidden default omitted. |
| `POST /workspaces/W/projects` | `{ "name": "..." }` | `{id,workspace_id,name}` |
| `GET /workspaces/W/projects/P` | None | `{id,workspace_id,name}` |
| `PATCH /workspaces/W/projects/P` | `If-Match`, `{ "name": "..." }` | `{id,workspace_id,name}` |
| `GET /workspaces/W/agents` | Optional `?cursor=A` | Page of agent objects. |
| `POST /workspaces/W/agents` | Agent input | Agent object. |
| `GET /workspaces/W/agents/A` | None | Agent object. |
| `PUT /workspaces/W/agents/A` | `If-Match`, agent input | Agent object. |
| `GET /workspaces/W/sessions` | Optional `?cursor=S` and `?project_id=P` | Page of session objects. |
| `POST /workspaces/W/sessions` | `{ "agent_id": "A", "project_id": "P" }` | Session object. |
| `GET /workspaces/W/sessions/S` | None | Session object. |

An agent input is `{ "name":"...", "model":{"provider":"...","name":"..."}, "options":{}, "capabilities":[] }`. The returned agent object adds `id` and `workspace_id`. Provider and model identifiers must be nonempty; options and capabilities must remain empty in 0.2.0. Session input may omit `project_id` or set it to `null`. Session output contains `id`, `workspace_id`, `project_id`, `agent_id`, UTC RFC 3339 `created_at` and `updated_at`, and integer `revision`. Clients cannot supply server-assigned IDs, revisions, or timestamps.

Every list uses `{ "items": [...], "next_cursor": null }`, ordered by immutable ID, with at most 100 items per page. When `next_cursor` is an ID, pass it as `cursor` for the next page. An absent session `project_id` filter selects all projects; `project_id=default` selects sessions in the hidden default project. `GET /health` wraps the host status snapshot, which includes `state`, `ready`, `admitting`, and `degraded` causes. A cause contains `service` and `code`, plus `resource_id` when a workspace ID is known.

For `PATCH` and `PUT`, send the exact quoted `ETag` from a current GET as `If-Match`. A missing header returns `428`; a stale revision returns `412`. For example, `curl -i` shows the `ETag` response header. JSON bodies are limited to 64 KiB; unknown fields are rejected.

Errors use `{ "error": { "code": "...", "message": "..." } }`. The message currently equals the code. HTTP responses never include a filesystem path.

| HTTP status | Codes | Meaning |
|---|---|---|
| `400` | `invalid_json`, `invalid_query`, `invalid_cursor`, `invalid_project_id`, `invalid_precondition` | Malformed body, query, cursor, or `If-Match`. |
| `401` | `unauthorized` | Missing, malformed, or invalid bearer token. |
| `404` | `not_found` | Unknown route or resource, including hidden default project paths. |
| `405` | `method_not_allowed` | Unsupported method on a known route. |
| `412` | `stale_revision` | Definition changed since the supplied revision. |
| `413` | `body_too_large` | JSON body exceeds 64 KiB. |
| `422` | `invalid_request` | Invalid domain values or cross-workspace references. |
| `428` | `precondition_required` | Update missing `If-Match`. |
| `503` | `maintenance`, `workspace_isolated`, `project_unavailable`, `agent_unavailable`, `session_unavailable`, `workspace_overloaded`, `unavailable` | Admission closed, a damaged resource, a full work queue, or unavailable service. |
| `500` | `internal_error` | Unexpected server failure. |

Host-only operations such as token rotation, configuration, maintenance, and stop have no HTTP route. An unauthenticated request receives `401` before route handling.

## Workspace files and copying

On disk, `workspace.toml` and each visible `project.toml` use `schema_version = 1`, an immutable `id`, and a mutable `name`. The default project has `id = "default"` and `name = "Default"`. Each `agents/<agent-id>.toml` uses this strict schema:

```toml
schema_version = 1
id = "<agent-id>"
name = "Assistant"
model = { provider = "example", name = "model" }
options = {}
capabilities = []
```

The workspace database (`workspace.sqlite`, schema version 1) stores its workspace ID, sessions, and append-only session history. The instance database (`state.sqlite`, schema version 2) stores instance state and the API credential hash. Do not edit SQLite files while the daemon owns them. Invalid individual workspace directories are isolated; other workspaces can stay available and health reports a degraded cause.

To move a workspace, stop both source and destination instances cleanly. Copy the entire `workspaces/<workspace-id>/` directory into the destination `workspaces/` directory while both instances are stopped. Never overwrite an existing directory with that ID. Copy as the destination owner or restore its ownership and private file modes afterwards. On the next start, the destination discovers the workspace with its original ID, project, agent, session, and history. It keeps its own API credential.

Live or uncleanly stopped workspaces are unsupported copy sources. Version 0.2.0 has no consistent live backup or export; stop cleanly before taking a copy. If shutdown was interrupted, inspect `status --json` and the daemon logs before restarting.

## Lifecycle and deployment

`status --json` reports the instance ID, run and config generations, lifecycle state, readiness, admission, and degraded causes. States are `starting`, `ready`, `degraded`, `maintenance`, `stopping`, `stopped`, and `failed`. Starting a run commits a dirty marker. A confirmed stop writes a clean marker; a crash, critical failure, or expired shutdown deadline leaves it dirty for recovery on the next run. Accepted mutations finish or reach the deadline while new ones are refused during maintenance and shutdown. `stop` reports success only after the daemon releases its lock.

For systemd, run the daemon as the user who owns the private home. For example, with an existing `ethosUser` account and `/var/lib/ethos` home:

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

Initialise `/var/lib/ethos` as that user before starting the service. Keep `TimeoutStopSec` above `shutdown.grace_seconds`; the example allows five seconds beyond the default. Check readiness with `sudo -u ethosUser /usr/local/bin/ethos --home /var/lib/ethos status`. The daemon's `ETHOS_HOME` does not carry into a separate terminal. `SIGTERM` starts orderly shutdown.

For a Linux Docker host, the repository Dockerfile builds the binary. Host networking lets a proxy on that host reach the container's loopback listener:

```sh
docker build -t ethos:0.2.0 .
mkdir -p -m 700 ethos-home
docker run --rm --network host --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD/ethos-home,dst=/data" ethos:0.2.0 init
docker run --rm --init --network host --name ethos --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD/ethos-home,dst=/data" ethos:0.2.0 run
```

The bind mount preserves the home. Run host CLI commands as its owner, for example `docker exec --user "$(id -u):$(id -g)" ethos /usr/local/bin/ethos status` and the same prefix with `api token create`. Stop with `docker stop --timeout 35 ethos`. On a host where the API port is already in use, configure another loopback port before starting. Docker's default network mode would give the container a separate loopback address from the host proxy.
