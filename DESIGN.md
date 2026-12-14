# Design notes

`AGENTS.md` has the commands. This records the runtime invariants that are
easy to break when changing routing or backend lifecycle.

## One backend per workspace

The proxy exposes the OpenCode service API but owns no sessions. It starts one
`opencode serve` backend per allowed workspace and forwards each request to
it. The sandbox fixes a backend's cwd when it starts, so one server cannot
host several directories here; separate processes are required. Backends listen
on loopback ports from 49400 upward, are started on demand, and live until the
proxy stops. `OPENCODE_PASSWORD` is shared with them, and session tokens are
signed with that password, so a token issued by one backend works on all of
them.

`OPENCODE_PROXY_ALLOW` is the newline-separated workspace list. Paths are
canonicalized; subdirectories are accepted and anything else is rejected.
Directories missing at startup are skipped, and the first existing one is the
default unless `OPENCODE_PROXY_DEFAULT_DIR` overrides it.

## Routing

- `POST /api/session` carries the workspace in the body as `location.directory`.
  Other location-scoped calls use the `location[directory]` or `directory` query
  parameter or the `x-opencode-directory` header, with the backend cwd as
  fallback. Android sends the query form; web, TUI, and CLI send the header.
  OpenCode's worktree endpoints send `directory` as a query parameter.
- After creation, session routes carry only the session ID. The proxy reads the
  directory from OpenCode's SQLite `session_v2` table on every request, so
  sessions created before startup or by another client are routed correctly,
  and an archived or deleted session stops being routed. No session map is
  persisted.
- `session.move` is routed by its destination `directory`, not the session's
  current one: the current backend's sandbox cannot see a parent workspace.
  Every session stays inside its project directory; one in a worktree may only
  move to the project's main directory. Destinations outside the project are
  rejected even when they are allowed workspaces. OpenCode then updates the
  session row and normal routing follows the move.
- A location equal to the home directory is treated as unscoped and served by
  the default backend. Mobile clients use it for global endpoints such as
  `/api/form`.
- Automation routes resolve their directory from the `automation` table and
  reject a target session in a different workspace, since the runner's sandbox
  is chosen from the automation's directory.
- OpenCode has no built-in multi-server router: `machine` pairs remote workers
  to one server, and Android can hold several independent servers, but neither
  routes within one endpoint.

## Registration and transport

- The proxy writes the local service registration (`id`, `url`, `pid`,
  `version`, `password`) and rewrites it if another process replaces it.
  `GET /api/info` answers with the proxy's own pid and version, not a backend's.
  The version is the CLI's output with the leading `v` removed: a mismatch made
  clients spawn a bare replacement service.
- A stray `serve --service` registration is stopped before takeover, but only
  while its command line still identifies it.
- The proxy binds the configured host and 127.0.0.1 on the same port. With
  `hostCommand`, the address is read in the service wrapper at startup; a
  failure leaves nothing to bind and `Restart=on-failure` retries. The bind is
  never widened.
- Pairing and code redemption are forwarded to the default backend, and the
  bound address is advertised in `/api/info`.
- Regular responses are buffered so `Content-Length` survives; clients that
  cannot decode chunking otherwise stall. `/api/event` merges every backend's
  stream into one connection, synthesizes one `server.connected`, deduplicates
  space events by space and, for revisioned events, revision, and replays the
  last space subscription
  to backends started later. WebSocket upgrades are relayed over raw TCP.

## Automations

The proxy claims OpenCode's leader lease (`automation:leader` in SQLite `kv`)
so backends stay followers. Only the leader fires due automations, in the
backend that owns each automation's directory. Event automations are excluded:
the displaced leader loop would have watched them, and polling cannot fire
them. A failed run keeps a near-term retry.

## Sandbox boundary and deployment

Rust knows nothing about a particular sandbox tool. `OPENCODE_PROXY_SANDBOX`
and `OPENCODE_PROXY_SANDBOX_INIT` are operator-supplied command prefixes; the
CLI and its `serve` arguments are appended to the first, nothing to the second.
The NixOS module sets `SQLITE_TMPDIR=/tmp` because sandboxes may reject
SQLite's default temp location. nono is an example, not a requirement.

The flake exposes `packages.opencode-proxy` and `nixosModules.default`. The
module defaults to a system unit running as `user`; `userService = true`
installs the same unit as a systemd user service. The modules pass runtime
configuration through the generated wrapper's environment. Outside Nix, the
same values can live in a JSON file named by `OPENCODE_PROXY_SETTINGS`, with
environment variables taking precedence. No settings go on the command line.
