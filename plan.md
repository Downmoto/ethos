# Ethos 0.1.0–1.0 milestone map

Ethos is a free, open-source, self-hosted agent and automation platform.

The [0.3.2 implementation](https://github.com/Downmoto/ethos/tree/e71af869169e255f9ac96c57404134976fea95ea) is the baseline. 0.4.0 is next and has not started. Earlier files record milestone contracts. For current behaviour use the [release README](https://github.com/Downmoto/ethos/blob/e71af869169e255f9ac96c57404134976fea95ea/README.md). Releases close on evidence, without target dates.

Ethos owns capabilities and middleware. Add each implementation with the workload that needs it. External services expose tools through MCP. Clients like Vox use the authenticated HTTP API. Owners and authorised agents can compose workflows from available operations.

**Proposed sequence after 0.4.** Keep memory next so owners can correct persistent context before unattended runs begin. Bring MCP forward from 0.10 to 0.6 to exercise external effects before delegation and scheduling. Give browser reading its own gate before scheduled research. Use 0.12 for operating unattended workloads and webhook delivery. Backup rehearsals start with the first migration and continue through hardening.

| Version | Milestone | Exit gate |
|---|---|---|
| [0.1.0](plan/0.1.0-instance-foundation.md) | Instance foundation | A Linux daemon initialises, owns, configures, monitors, shuts down, and recovers its self-contained instance state. No agent is required. |
| [0.2.0](plan/0.2.0-core-domain-and-interface.md) | Core domain and interface | Workspaces live under the instance home and contain projects and agents. Every session belongs to a project, including a hidden default. Definitions and session state persist; a host-issued credential protects the network API. |
| [0.3.0](plan/0.3.0-model-are-and-context.md) | Model, ARE, and context | Built-in OpenAI and Ollama providers are selected by `provider/model` strings and support streaming and tool-call parsing. The ARE runs zero-capability conversations. The context manager reduces redundant material before summarising older conversation. A lifecycle service refreshes and caches model metadata; the ARE budgets with discovered bounds or a configurable fallback, defaulting to 128,000 tokens; a ledger tracks tokens and estimated cost. Vox integrates through its backend. |
| [0.4.0](plan/0.4.0-coding-agent.md) | Coding agent | An OpenAI Responses adapter supports tool-heavy reasoning with either direct API keys or eligible ChatGPT plans. Native Ollama chat and compatible Chat Completions endpoints remain available. Filesystem, sandboxed shell, skills, and first-party patch editing work through explicit capabilities and emit compact tool receipts. Tool calls pass one policy path for allow, approval, or deny; approvals survive restart. A project-scoped coding session can edit, test, and resume. |
| [0.5.0](plan/0.5.0-memory.md) | Memory | Extracted facts save automatically in their project. Corrections reach fresh sessions. Workspace sharing requires owner review. |
| [0.6.0](plan/0.6.0-mcp.md) | MCP tools | An owner selects remote Streamable HTTP tools, reviews a write and revokes access. A lost response leaves an uncertain outcome without automatic replay. |
| 0.7.0 | Delegation | A parent recovers a bounded child result or cancels the tree without widening permissions. |
| 0.8.0 | Agent Automation Engine (AAE) | User and agent graphs run on schedules and events, with or without model calls, and resume from checkpoints. |
| 0.9.0 | Browser reading | An isolated reader returns attributable evidence from permitted pages. |
| 0.10.0 | Scheduled research | A scheduled run saves one cited report through restart and partial source failure. |
| 0.11.0 | Email triage | An MCP workflow ranks mail and creates reviewable drafts without implicit sending. |
| 0.12.0 | Unattended operations | Owners can trace, stop and reconcile runs, including duplicate webhook deliveries. |
| 0.13.0 | Release hardening | Linux upgrade, restore, fault tests and a measured unattended pilot pass. |
| 1.0 | Release | Coding, research and email pass through the public API and Vox is usable for personal launch. |

## Accepted product decisions

The owner accepted D001–D019 in the product baseline on 2026-11-21. The owner’s first-party decision revises D007 and D008 and clarifies D017. D009 records the remaining workflow choice. The version assignments are planning guidance. A milestone may refine a decision, but changing one requires an explicit owner decision.

| ID | Decision | Primary milestone |
|---|---|---|
| D001 | Implement in Rust and support Linux only for 1.0. | 0.1.0 |
| D002 | Run a persistent, headless, single-owner service for external clients. | 0.1.0–0.2.0 |
| D003 | Keep the CLI for configuration, administration, and daemon lifecycle; user conversation belongs in external applications. | 0.1.0–0.3.0 |
| D004 | Own agent, workflow, capability, permission, context, session, and event semantics; use established infrastructure for commodity concerns. | All milestones |
| D005 | Define an agent by its model, options, and explicitly configured capabilities; support ordinary conversation and history with no capabilities. | 0.2.0–0.3.0 |
| D006 | Capabilities contribute instructions, tools, and optional configuration; optional functionality requires explicit enablement. | 0.4.0 onward |
| D007 | Ship capabilities individually as first-party Ethos code. Retire the native plugin loader, public ABI and extension SDK. | 0.4.0 onward |
| D008 | Keep prompt, tool and output middleware first-party. Validate and authorise effective requests after transformation. | 0.3.0 onward |
| D009 | Original plugin-based workflow actions and triggers depended on the retired SDK. **Proposed replacement** uses built-in actions and triggers with external tool calls via MCP. | 0.8.0, 0.12.0 |
| D010 | Keep the agent runtime and graph automation engine separate and interoperable; workflows can run without a model. | 0.8.0 |
| D011 | Make workspaces explicit boundaries for agents, automations, memory, files, tools, and permissions, with no implicit cross-workspace access. | 0.2.0 onward |
| D012 | Nest projects in workspaces to organise and further isolate sessions, automations, and files. | 0.2.0 onward |
| D013 | Support reusable agent definitions and disposable subagents or inline workflow agents. | 0.7.0–0.8.0 |
| D014 | Keep human-editable definitions and user files in workspace directories, with transactional runtime state and history in databases. | 0.2.0 onward |
| D015 | Make agent and workflow execution durable, with checkpoints, suspension, recovery, and approval waits across restarts. Do not assume arbitrary external effects execute exactly once. | 0.3.0–0.8.0 |
| D016 | Enforce permissions and human approvals in code, and communicate relevant restrictions through instructions. | 0.4.0 onward |
| D017 | Use MCP for third-party tool access under Ethos policy. | 0.6.0 |
| D018 | Keep Vox on a separate roadmap and Ethos client-independent; Vox catches up at integration milestones. | 0.3.0 onward |
| D019 | Let users and authorised agents author graph workflows. | 0.8.0 |

## Cross-cutting rules

- Rust and Linux only for 1.0. Own Ethos semantics; use established infrastructure for commodity concerns.
- Remote clients are a 1.0 requirement. Tailscale is one deployment path, not a required Ethos dependency; an authenticated API behind a standard HTTPS proxy is sufficient for 1.0. Direct public exposure and built-in TLS are outside the initial scope.
- One instance-wide API credential is sufficient for ordinary remote access in 1.0; high-trust host operations remain host-only. Agent and AAE runs continue after a client disconnects, with status and history available after reconnecting. Vox's backend holds the credential and relays requests to Ethos.
- All operations share scope checks, validation, approval and durable effect accounting. External content has no authority to change these rules. Host administrators provision connections and credentials. Workspace owners select permitted tools within those bounds.
- Store human-editable definitions and user files in workspace directories, and transactional execution state in databases. 0.2.0 fixes the first workspace layout and per-workspace SQLite foundation; later storage needs are resolved in their milestones.
- Through 0.3.0, schema changes may require a fresh instance home and workspace data. Existing databases are rejected without automatic deletion. Begin database migrations in 0.4.0, when retained user data becomes a compatibility requirement.
- A workspace directory must be portable with its projects, agents, memory, sessions, automations, and history. One instance owns it at a time; the instance must coordinate concurrent clients. Credentials remain instance-wide. Filesystem permissions and disk encryption cover data at rest for 1.0.
- Backups may pause new work until active writes finish or suspend. A concurrent turn on one session returns `session_busy`. File mutations reject stale content rather than silently overwriting a newer edit.
- Context is rebuilt for every model request from current instructions and stored session data. Full raw history remains available. Deterministic removal of redundant reasoning, stale instructions, and aged tool output precedes model-written summaries. Summaries record the raw source range they cover. Keep active security and agent instructions, enabled capability instructions, the latest request, and active tool exchanges together; budget older history, memory, and project material around them.
- Provider implementations and IDs are built in. Agents select a `provider/model` string; instance configuration may customise connections and ARE fallback policy. Runtime metadata refresh uses a validated local cache and HTTP validators. Missing metadata uses the configured fallback with visible assumptions, and provider context rejection produces a durable ARE failure.
- Every model call records provider-reported token usage when available, separate from preflight estimates. Estimated cost uses a price snapshot and identifies missing or estimated inputs; summarisation calls count too.
- Never report success for an incomplete or uncertain external effect. Retry only when repetition is safe or explicitly controlled.

## Implementation boundaries

The Cargo workspace contains `ethos`, `ethos-core`, `ethos-domain`, `model_provider`, `context` and `are`. Add `aae` for graph execution. Keep the existing Tokio, Axum, Reqwest/rustls, Serde, rusqlite, clap and tracing stack. Shell requires Bubblewrap and the controls in 0.4. Choose MCP and browser dependencies against their workload tests.

Each new built-in declares enablement, scope, limits, inputs, effects, recovery and receipts. Each middleware stage declares its position, permitted changes, failure behaviour and audit record. Test disabled behaviour, malformed input, denial and interrupted execution before enabling either. Keep the registry and stage interfaces internal.
