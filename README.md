# Ethos

Ethos 0.3.0 runs persistent text conversations with local Ollama models or OpenAI Chat Completions. A foreground daemon owns private workspaces, projects, agents and sessions. Use the host CLI to manage the instance and the authenticated HTTP API or the [Vox prototype](#vox-prototype) to chat. Agents have no tools in this release.

## Start an instance

From the repository root, build with the pinned Rust toolchain. For a fresh home, run the following commands. Skip token creation if you already have an active Ethos token.

```sh
cargo build --workspace --release --locked
target/release/ethos init
target/release/ethos api token create
target/release/ethos run
```

Save the token printed by `api token create`. Ethos stores only its hash and prints the token once. Run the daemon in the foreground; it writes structured logs to stderr. In another terminal, check readiness. Leave the daemon running during the walkthrough.

```sh
target/release/ethos status --json
```

The home path comes from `--home PATH`, then `ETHOS_HOME`, then `~/.ethos`. All host commands accept `--home` before the subcommand. A new home's parent directory must already exist. A second `init` validates an existing complete home without resetting it. An existing 0.1.0 database has schema version 1 and is rejected by `init` and `run` without modification; use a fresh home for 0.3.0. An existing version-2 instance can start, but **version-1 workspace databases are isolated**. Keep a clean backup of older workspaces. There is no automatic conversion of their history.

| Host command | Purpose |
|---|---|
| `init` | Create or validate a private instance home. |
| `run` | Own the home until `SIGINT`, `SIGTERM`, or `stop`. |
| `status [--json]` | Read live status, or the last durable state after stop. |
| `config check`, `config show` | Validate the file; inspect effective values and their sources. |
| `reload` | Apply live configuration changes and force a metadata refresh. |
| `api token create`, `api token rotate` | Issue or replace the one active API credential, while stopped or running. |
| `maintenance enter`, `maintenance leave` | Close or reopen admission to new mutations. Reads remain available. |
| `provider credential set ID TOKEN`, `provider credential remove ID` | Replace or remove the instance key for `openai` or `ollama`. |
| `model inspect PROVIDER/MODEL` | Inspect connection settings, metadata sources, limits and the default budget. |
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
  secrets/providers/       # optional 0600 bearer tokens named openai or ollama
  cache/model-metadata/    # catalogue and provider observations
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

## Choose a model

Use `provider/model` in the saved agent. Only the first slash separates the case-sensitive provider ID from the model name. Names such as `ollama/namespace/model:tag` work without registration.

- **Ollama** runs locally by default. Start Ollama and use an installed model from `ollama list`. The walkthrough uses `ollama/llama3.2:3b`. A stored Ollama credential is optional.
- **OpenAI** requires a provider API key. Calls can incur charges, including automatic summaries. Use a model available to your account, for example `openai/gpt-5.4-mini`.

The Ethos API token authenticates clients to your instance. Provider keys authenticate outbound model requests and stay on the host. To configure OpenAI in Bash or Zsh, paste the key at the hidden prompt. The CLI takes the value as an argument, so it can briefly appear in the process list.

```sh
read -rs OPENAI_KEY
target/release/ethos provider credential set openai "$OPENAI_KEY"
unset OPENAI_KEY
target/release/ethos model inspect openai/gpt-5.4-mini
```

Keys must be printable ASCII without whitespace. Use `target/release/ethos provider credential remove openai` to remove a key. Changes apply to new turns without a restart. Each admitted turn keeps its original credential and agent definition.

Both providers work with their default connections. To override them, add the relevant sections to `config.toml`. These are the defaults.

```toml
[ollama]
base_url = "http://127.0.0.1:11434/v1"
timeout_seconds = 120
trusted_local_transport = false

[openai]
base_url = "https://api.openai.com/v1"
timeout_seconds = 120
trusted_local_transport = false

[are]
fallback_context_tokens = 128000
```

Restart after changing provider settings. Timeouts range from 1 to 3,600 seconds. Use HTTPS outside loopback. Setting `trusted_local_transport = true` explicitly permits cleartext HTTP to a non-loopback destination. Keep credentials, queries and fragments out of URLs. Ollama replaces the trailing `/v1` with native paths such as `/api/chat` and preserves proxy prefixes.

### Limits and refresh

At startup Ethos loads its validated Models.dev catalogue and checks for updates with the cached ETag when available. A `304` keeps the current revision. A valid `200` replaces it. Ollama also supplies model limits through `/api/show` and, when available, the loaded context through `/api/ps`. Ethos checks saved models at startup and reload, and unseen models on first use.

Run `target/release/ethos model inspect ollama/llama3.2:3b` to see limits, assumptions, pricing data and refresh errors. Stopped inspection reads the cache only. The default budget excludes your prompt and agent options. Use the turn context endpoint below for an actual request.

`reload` applies valid live changes to the shutdown grace period and positive fallback size and forces a catalogue GET without the ETag. If refresh fails, the command exits nonzero and reports the applied configuration and retained metadata. Check `status --json` for degraded services. Previously prepared calls keep their limits and prices.

Missing metadata does not block generation. Ethos uses the tighter compatible limits and assumes 128,000 tokens by default when no usable context or input bound exists. A server may enforce a smaller window. Lower `are.fallback_context_tokens` for an unknown model and reload if needed.

## HTTPS access

Ethos serves HTTP on loopback and requires `Authorization: Bearer <token>` on every `/v1` request, including health. Run an HTTPS reverse proxy on the same host or in the same network namespace. With the default listener, [Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve) can provide a tailnet-only HTTPS URL:

```sh
tailscale serve --bg http://127.0.0.1:8765
tailscale serve status
```

The proxy must forward the `Authorization` header. It terminates TLS on the client-facing side and sends local HTTP to Ethos. A proxy in a separate default Docker container has its own loopback address, so it cannot reach Ethos at `127.0.0.1:8765`. Use the host network namespace or another shared namespace. Keep the Ethos listener on loopback and do not publish its HTTP port directly. Browser CORS is disabled by default.

## API walkthrough

These Bash or Zsh examples use `curl`, `jq` and `uuidgen` in a second terminal on the daemon host. For remote access set `API_BASE` to your proxy's HTTPS origin. Paste the Ethos token at the hidden prompt.

```sh
API_BASE=http://127.0.0.1:8765
read -rs ETHOS_TOKEN
api() {
  curl -fsS -H "Authorization: Bearer $ETHOS_TOKEN" -H 'Content-Type: application/json' "$@"
}
api "$API_BASE/v1/health" | jq .status.ready
```

Create a workspace, saved agent and session once. Change `MODEL` before running the block if needed. Omit `project_id` to use the hidden default project or supply an existing visible project UUID alongside `agent_id`.

```sh
MODEL=ollama/llama3.2:3b
ETHOS_WORKSPACE=$(api "$API_BASE/v1/workspaces" -d '{"name":"Research"}' | jq -er .id)
W="$API_BASE/v1/workspaces/$ETHOS_WORKSPACE"
AGENT_ID=$(api "$W/agents" -d "$(jq -nc --arg model "$MODEL" \
  '{name:"Assistant",model:$model,options:{},capabilities:[]}')" | jq -er .id)
ETHOS_SESSION=$(api "$W/sessions" -d "$(jq -nc --arg id "$AGENT_ID" '{agent_id:$id}')" | jq -er .id)
S="$W/sessions/$ETHOS_SESSION"
api "$S" | jq
```

Send a message and follow the response. Use a fresh key for every new message. If submission times out, retry with the **same key and content** to recover the original turn ID without starting a second call.

```sh
KEY=$(uuidgen)
TURN_ID=$(api "$S/turns" -H "Idempotency-Key: $KEY" -d '{"content":"Say hello."}' | jq -er .id)
T="$S/turns/$TURN_ID"
api -N "$T/events"
api "$T" | jq
```

The stream uses server-sent events (SSE). Each `id` is a durable session sequence, `event` is the kind and `data` is JSON. Append `assistant_delta` text, then replace it with `assistant_final`. The last `turn_state` closes the stream. Disconnecting leaves the turn running. To resume, set `LAST_ID` to the last processed ID from **this turn** and run `api -N -H "Last-Event-ID: $LAST_ID" "$T/events"`. Replay starts strictly after that ID. Omit the header for full replay. Disable response buffering in a proxy.

A turn progresses through `queued`, `preparing` and `streaming`. Terminal states are `completed`, `failed`, `cancelled` and `interrupted`. Check `terminal_cause`, partial output and `finish_reason` on the status response. A length limit can truncate a completed reply. To stop generation, run `api -X POST "$T/cancel"`. After a crash Ethos marks unfinished turns interrupted and uncertain requests unknown without resending them.

A `202` confirms admission. If a turn later fails, use `api "$T" | jq` to inspect its cause.

| Cause | What to check |
|---|---|
| `authentication`, `model_not_found` | Verify the provider key, access and exact model name. For Ollama, check `ollama list`. |
| `rate_limit`, `timeout`, `unavailable` | Check provider availability and limits. Inspect recorded output and usage before sending a new turn. |
| `malformed_stream`, `interrupted` | The stream ended incorrectly or execution stopped. Partial output may be available. |
| `summary_failed`, `context_overflow` | Inspect context and budget. Try a shorter message or start a new session. |
| `unsupported_tool_call` | The model requested a tool. This release only supports text conversations. |

### Inspect context and usage

```sh
api "$T/context" | jq '{snapshot_revision,current_revision,requests,summaries}'
api "$S/events" | jq
api "$API_BASE/v1/usage?session_id=$ETHOS_SESSION" | jq
api "$API_BASE/v1/usage/requests?session_id=$ETHOS_SESSION" | jq
```

The context response traces the sources and budget for each call, including summaries. Inspect `summaries` for covered sequences, parents, source IDs and before/after token estimates. Use session events to inspect original inputs and partial output. **Reduction and summarisation never delete raw history.** Treat these responses and workspace copies as private.

- Current system and security instructions, the admitted agent instructions, latest effective input and any unresolved tool exchange take priority. Next come recent complete turns, relevant summaries, then optional older material, project sources and memory candidates. Agent edits apply on the next turn.
- Ethos removes redundant deltas, obsolete revisions and superseded summaries before asking a model to summarise the oldest eligible complete turns. Provider reasoning stays available for inspection when returned and is excluded from future prompts. Cancelled and overflow-rejected inputs stay in history but are omitted from later prompts.
- Tests simulate tool exchanges, project material and memory candidates in 0.3.0. A tool result stays complete through the successful call that consumes it and the next two completed turns. A compact receipt can replace it afterwards, or earlier under pressure once consumed. This release does not execute tools.

Preflight assumes roughly four UTF-8 bytes per token plus message framing. It reserves 10% of the budget with a 256-token minimum for safety and up to 1,024 output tokens by default. An explicit output limit is never silently reduced. If mandatory input cannot fit or the provider rejects the context, check `context_overflow`, shorten the input or adjust the reserve and start a new turn. The session remains usable.

Use `input_tokens` and `output_tokens` for provider-reported counts. Missing counts remain null on individual requests. The separate `*_tokens_estimate` fields are approximations. Cached input and reasoning output are portions of the totals. Usage includes summary calls and retries. `estimated_cost_usd` uses the captured rates, tier, batch status and region when known. The `cost_basis` distinguishes `provider_usage`, `estimated_usage`, `partial` and `unknown`. Check missing and partial counts before relying on totals. A null cost does not imply a free call.

### Vox prototype

The disposable Vox relay runs on the same host as Ethos. It has no separate user login. Keep it on a private machine. It holds the Ethos token server-side and limits browser access to the configured workspace. From the walkthrough shell, with Node.js 24.9 or later and a sibling Vox checkout, run the following.

```sh
export ETHOS_TOKEN ETHOS_WORKSPACE ETHOS_SESSION
cd ../vox
npm start
```

Open [Vox on loopback](http://127.0.0.1:3000). Set `ETHOS_PORT` if the daemon uses another port. `ETHOS_SESSION` is optional. The sidebar opens existing conversations and creates sessions with the selected agent and project. Switching away leaves generation running. Select the session again to resume. Use **Stop** to cancel.

## HTTP API reference

All routes below begin with `/v1`. Here `W`, `P`, `A`, `S` and `T` denote workspace, project, agent, session and turn UUIDs. Requests and responses use JSON except for SSE and empty responses. Resource creation returns `201` with `Location` unless indicated. File-backed resource reads and writes carry an `ETag` with a quoted file revision.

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
| `GET /workspaces/W/sessions/S/events` | Optional numeric `?cursor=` | Raw events in ascending sequence order. |
| `POST /workspaces/W/sessions/S/turns` | `Idempotency-Key`, `{"content":"..."}` | `202`, `{id}` and `Location`. |
| `GET /workspaces/W/sessions/S/turns/T` | None | State, timestamps, output, finish reason, token counts and terminal cause. |
| `GET /workspaces/W/sessions/S/turns/T/events` | Optional `Last-Event-ID` | SSE replay and live updates. |
| `POST /workspaces/W/sessions/S/turns/T/cancel` | None | `204` when terminal, including repeated calls. |
| `GET /workspaces/W/sessions/S/turns/T/context` | None | Agent revisions, request traces, budgets and summary ancestry. |
| `GET /usage` | Optional usage filters | Totals and counts of missing or partial data. |
| `GET /usage/requests` | Optional usage filters and cursor | Page of individual model attempts. |

Both usage routes accept `workspace_id`, `project_id`, `session_id`, `model` (full `provider/model`), `from` (inclusive) and `until` (exclusive). Times refer to the start of a request and use RFC 3339 with up to millisecond precision. Without a workspace filter Ethos queries all workspaces. If one is isolated, narrow the query to an available workspace.

An agent input is `{"name":"Assistant","model":"ollama/llama3.2:3b","options":{},"capabilities":[]}`. The returned object adds `id` and `workspace_id`. Keep `capabilities` empty. Optional settings are `instructions` (text), `temperature` (nonnegative number where supported) and `max_output_tokens` (positive integer). Session input may omit `project_id` or set it to `null`. Session output contains `id`, `workspace_id`, `project_id`, `agent_id`, UTC RFC 3339 `created_at` and `updated_at`, and integer `revision`. Clients cannot supply server-assigned IDs, revisions, or timestamps.

Lists return `{"items":[...],"next_cursor":null}` with at most 100 items. Pass a non-null `next_cursor` unchanged as `cursor` to continue. An absent session `project_id` filter selects all projects; `project_id=default` selects sessions in the hidden default project. `GET /health` wraps the host status snapshot, which includes `state`, `ready`, `admitting`, and `degraded` causes. A cause contains `service` and `code`, plus `resource_id` when a workspace ID is known.

For `PATCH` and `PUT`, send the exact quoted `ETag` from a current GET as `If-Match`. A missing header returns `428`; a stale revision returns `412`. For example, `curl -i` shows the `ETag` response header. JSON bodies are limited to 64 KiB; unknown fields are rejected.

Errors use `{ "error": { "code": "...", "message": "..." } }`. The message currently equals the code. HTTP responses never include a filesystem path.

| HTTP status | Codes | Meaning |
|---|---|---|
| `400` | `invalid_json`, `invalid_query`, `invalid_cursor`, `invalid_project_id`, `invalid_precondition`, `invalid_idempotency_key`, `invalid_last_event_id` | Check the body, query and required headers. |
| `401` | `unauthorized` | Missing, malformed, or invalid bearer token. |
| `404` | `not_found` | Unknown route or resource, including hidden default project paths. |
| `405` | `method_not_allowed` | Unsupported method on a known route. |
| `409` | `session_busy`, `idempotency_conflict` | Wait for the active turn or cancel it. Reuse a key only for identical content in that session. |
| `412` | `stale_revision` | Definition changed since the supplied revision. |
| `413` | `body_too_large` | JSON body exceeds 64 KiB. |
| `422` | `invalid_request`, `context_overflow` | Invalid values, references, budget or replay ID for the selected turn. |
| `428` | `precondition_required` | Update missing `If-Match`. |
| `503` | `provider_credential_missing`, `provider_credential_invalid` | Set or replace the provider key on the host before retrying. |
| `503` | `turn_unavailable`, `usage_unavailable`, `maintenance`, `workspace_isolated`, `project_unavailable`, `agent_unavailable`, `session_unavailable`, `workspace_overloaded`, `unavailable` | Admission closed, a damaged resource, a full work queue, or unavailable service. |
| `500` | `internal_error` | Unexpected server failure. |

Host-only operations such as token rotation, configuration, maintenance, and stop have no HTTP route. An unauthenticated request receives `401` before route handling.

## Workspace files and copying

On disk, `workspace.toml` and each visible `project.toml` use `schema_version = 1`, an immutable `id`, and a mutable `name`. The default project has `id = "default"` and `name = "Default"`. Each `agents/<agent-id>.toml` uses this strict schema:

```toml
schema_version = 1
id = "<agent-id>"
name = "Assistant"
model = "ollama/llama3.2:3b"
options = {}
capabilities = []
```

Legacy agent files with a `{ provider, name }` model table can still be read. Use the string form for updates. The workspace database (`workspace.sqlite`, schema version 2) stores workspace identity, sessions, turns, append-only history, context snapshots, summaries and usage. The instance database (`state.sqlite`, schema version 2) stores instance state and the API credential hash. Do not edit SQLite files while the daemon owns them. Invalid individual workspace directories are isolated; other workspaces can stay available and health reports a degraded cause.

To move a workspace, stop both source and destination instances cleanly. Copy the entire `workspaces/<workspace-id>/` directory into the destination `workspaces/` directory while both instances are stopped. Never overwrite an existing directory with that ID. Copy as the destination owner or restore its ownership and private file modes afterwards. On the next start, the destination discovers the workspace with its original ID, project, agent, session, and history. It keeps its own API credential.

Live or uncleanly stopped workspaces are unsupported copy sources. Version 0.3.0 has no consistent live backup or export; stop cleanly before taking a copy. If shutdown was interrupted, inspect `status --json` and the daemon logs before restarting.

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
docker build -t ethos:0.3.0 .
mkdir -p -m 700 ethos-home
docker run --rm --network host --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD/ethos-home,dst=/data" ethos:0.3.0 init
docker run --rm --init --network host --name ethos --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD/ethos-home,dst=/data" ethos:0.3.0 run
```

The bind mount preserves the home. Run host CLI commands as its owner, for example `docker exec --user "$(id -u):$(id -g)" ethos /usr/local/bin/ethos status` and the same prefix with `api token create`. Stop with `docker stop --timeout 35 ethos`. On a host where the API port is already in use, configure another loopback port before starting. Docker's default network mode would give the container a separate loopback address from the host proxy.
