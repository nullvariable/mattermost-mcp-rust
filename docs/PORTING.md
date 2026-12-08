# Port brief: mattermost-channel → Rust

You are porting janus's `mattermost-channel` MCP server (TypeScript on Bun) to **Rust**.
This repo is the Rust port. The reference implementation lives at
`/home/nullvariable/projects/janus-public/mattermost-channel/` — **READ-ONLY. Never
modify anything outside this repo.**

Read these first, in order:

1. `mattermost.ts` — Mattermost REST + websocket client, including the entire
   resilience stack (ping keepalive, single loss handler, backoff, last-seen
   persistence, backfill, live-hold, delivered-ids dedupe)
2. `server.ts` — the MCP server, tool handlers, and inbound pipeline
   (the tmux-inject paths are OUT of scope — see below)
3. `inbound.ts` — pure helpers, plus their tests in `inbound.test.ts`
4. `mattermost.test.ts` — the seven client behaviors this port MUST reproduce
5. `/home/nullvariable/projects/janus-public/docs/tui-mcp-bridge.md` — the
   production context that produced these behaviors

## What this server is

A stdio MCP server that bridges exactly one Mattermost channel to an agent
runtime. Inbound Mattermost posts become MCP `notifications/claude/channel`
notifications; the agent replies through MCP tools that call the Mattermost
REST API. It runs as a child process of an MCP client (Claude Code, Hermes,
anything speaking MCP over stdio) and is configured entirely by environment
variables.

## MCP layer

Use the **official MCP Rust SDK**: the `rmcp` crate from
`modelcontextprotocol/rust-sdk` (verify the current crate name and version on
crates.io — it is the official SDK from the Model Context Protocol org). Use
its stdio server transport. If the SDK doesn't support the experimental
`claude/channel` notification methods, emit them as raw JSON-RPC notifications
per the contract below.

Server info: `{name: "mattermost", version: "0.1.0"}`; declare capabilities
`tools` + experimental `claude/channel` and `claude/channel/permission`; port
the `instructions` text from `server.ts` `INSTRUCTIONS` (the five tools and
the "stay silent" rule).

**tools/list** must return these five tools with identical names, schemas, and
descriptions (see `server.ts`):

| tool     | required args       | optional |
|----------|---------------------|----------|
| `reply`  | `channel_id`, `text`| — |
| `post`   | `text`              | — |
| `react`  | `post_id`, `emoji`  | — |
| `history`| —                   | `limit` (number, default 50, max 200) |
| `search` | `query`             | — |

**tools/call** semantics:

- `reply`/`post`: empty or whitespace-only `text` returns
  `{content:[{type:"text",text:"error: <tool> text is empty. Do not call the <tool> tool with empty text — stay silent instead."}], isError:true}`.
  Otherwise POST to Mattermost; success → `{content:[{type:"text",text:"sent"}]}`.
  Failure → `error: <message>` with `isError:true`.
- `react`: needs both `post_id` and `emoji`; strip surrounding `:` from emoji.
- `history`: fetch recent posts, resolve usernames, format oldest→newest.
- `search`: empty query is an error; results filtered to this channel,
  prefixed with `N match(es) for "query":\n`.

**Outbound notifications** (server → client):

- `notifications/claude/channel` with
  `{content, meta: {channel_id, post_id, user_id, username, ts}}` for every
  inbound post that passes gating (below). `ts` is `create_at` as ISO 8601.
- `notifications/claude/channel/permission` with
  `{request_id, behavior: "allow"|"deny"}` when an inbound post matches the
  permission-verdict regex: `^\s*(y|yes|n|no)\s+([a-km-z]{5})\s*$` (case
  insensitive; note the alphabet excludes lowercase `l`). A matching post is
  consumed as a verdict and NOT forwarded as chat.

## Mattermost wire protocol

All REST calls: `Authorization: Bearer $MATTERMOST_BOT_TOKEN` header.

| call | method + path | body / notes |
|------|---------------|--------------|
| bot user id | `GET /api/v4/users/me` | returns `{id}`; used for echo-filtering and reactions |
| post message | `POST /api/v4/posts` | `{channel_id, message}` |
| react | `POST /api/v4/reactions` | `{user_id: botId, post_id, emoji_name}` |
| channel posts | `GET /api/v4/channels/{id}/posts?per_page=N` | returns `{order: [id…], posts: {id: post}}`, newest-first |
| channel team | `GET /api/v4/channels/{id}` | returns `{team_id}`; cache it |
| search | `POST /api/v4/teams/{teamId}/posts/search` | `{terms, is_or_search: false}`; filter results to this channel |
| usernames | `POST /api/v4/users/ids` | body is a JSON array of ids; best-effort, failures → empty map |
| typing | `POST /api/v4/users/{botId}/typing` | `{channel_id}`; best-effort, never fatal |

Websocket: connect to `{MATTERMOST_URL with http→ws}/api/v4/websocket`, then send
`{"seq": N, "action": "authentication_challenge", "data": {"token": …}}` where
`seq` is a monotonically increasing counter starting at 1. Inbound frames are
JSON; relevant event: `event == "posted"` with `broadcast.channel_id` matching
ours, and `data.post` a **string** containing JSON: `{id, channel_id, user_id,
message, create_at (ms epoch), root_id, type?, file_ids?, metadata?}`, plus
`data.sender_name`. Any parse failure is silently ignored.

Websocket library: use `tokio-tungstenite` (the standard async websocket crate
for Tokio). If you choose a different crate, document why in PORT-NOTES.md.

## Resilience behaviors — the point of this port

These are enumerated in `mattermost.ts` and tested in `mattermost.test.ts`.
Every one must be ported and each must have a test proving it:

1. **Ping keepalive**: every `MATTERMOST_PING_INTERVAL_MS` (default 30000) send
   `{"seq": N, "action": "ping"}`. ANY inbound frame (not just pong replies)
   clears the awaiting-flag. If a tick fires while still awaiting, the socket
   is half-dead (e.g. server bounced without a TCP reset): tear it down and
   reconnect. `0` disables keepalive.
2. **Exactly one loss handler per socket**: a real close event and a
   keepalive teardown share a single loss path; reconnect is scheduled at most
   once per socket. (The reference impl guards with a `lost` boolean — in Rust,
   `std::sync::atomic::AtomicBool` or a `tokio::sync::Mutex<bool>` is the
   idiomatic equivalent; `tokio::sync::Once` or a one-shot channel also work.)
3. **Exponential backoff**: reconnect delay starts at 1s, doubles per failure,
   caps at 30s, and RESETS to 1s on a successful connection.
4. **Last-seen persistence**: after every delivered post, write
   `{create_at, post_id}` to the state file. Never move the position backwards.
5. **Backfill on every (re)connect**: fetch the newest-first channel posts
   (per_page 50). First-ever connect (no state file): record the current
   newest position WITHOUT replaying history. Otherwise deliver posts with
   `create_at > last.create_at`, `id != last.post_id`, and not the bot's own,
   oldest-first.
6. **Live-hold**: posts arriving from the websocket while a backfill is
   running are queued, then flushed after backfill completes (ordering
   preserved; delivered-ids dedupes overlap).
7. **Delivered-ids dedupe**: in-memory set of delivered post ids (cap ~500,
   evict oldest) — prevents double delivery from echo, backfill+live overlap.
8. **Cross-process dedupe**: some runtimes start this MCP server twice with
   its own child each. Claim each post_id atomically by creating
   `/tmp/mm-channel-dedup-$CHANNEL_ID/$POST_ID` with `O_EXCL` / `O_CREAT|O_EXCL`
   semantics — create wins, `EEXIST` means another process claimed it: skip.
   Prune the dir to the 500 newest entries.
9. **System-event filter**: posts whose `type` starts with `system_` (join/
   leave/header-change noise) are dropped, unless `MATTERMOST_ALLOW_SYSTEM_EVENTS`
   is `all` or a comma-separated type list. Checked before anything else.
10. **Sender gating**: `access.json` in the state dir holds
    `{allowFrom: [userId…], policy: "open"|"allowlist"}`. `open` lets
    everyone through; `allowlist` only listed ids. Missing/corrupt file → open.
11. **Typing indicator**: while waiting for the agent, POST typing every 4s,
    hard stop at 5 minutes, cleared by any reply/post/react tool call.
    (The cross-process stop-marker file broadcast is OPTIONAL — see below.)
12. **Empty text is an error** (see tools/call above).
13. **Permission relay**: on a `notifications/claude/channel/permission_request`
    notification from the client, POST a prompt to the channel asking the user
    to reply `yes <id>` / `no <id>`; inbound verdict replies map back to
    `notifications/claude/channel/permission` (above).
14. **formatChannelPosts**: history/search render oldest→newest as
    `[YYYY-MM-DD HH:MM] username: text`, newlines collapsed, unknown users as
    `user:<first 8 chars>`, blank messages as `(no text / attachment)`.

## Configuration (env vars; same names and defaults as the TS reference)

| var | default | meaning |
|-----|---------|---------|
| `MATTERMOST_URL` | required | base URL, no trailing slash |
| `MATTERMOST_BOT_TOKEN` | required | bot bearer token |
| `MATTERMOST_CHANNEL_ID` | required | the one channel this server bridges |
| `MATTERMOST_STATE_DIR` | `~/.claude/channels/mattermost` | state dir (below) |
| `MATTERMOST_PING_INTERVAL_MS` | `30000` | keepalive interval; `0` disables |
| `MATTERMOST_ALLOW_SYSTEM_EVENTS` | unset | `all` or comma-separated `system_*` types |
| `MATTERMOST_INBOUND_PREFIX` | unset | standing instruction prepended to every inbound post (blank line separator; empty prefix is a byte-identical no-op) |

Missing any required var at startup → clear error to stderr, exit 1.

State dir contents (create as needed): `.env` (optional KEY=VALUE loader —
real env vars win), `last-seen-$CHANNEL_ID.json`, `access.json`.
Also create `/tmp/mm-channel-dedup-$CHANNEL_ID` and `/tmp/mattermost-typing`
if you implement the optional typing broadcast.

## Out of scope (do NOT port; document in PORT-NOTES.md)

- **tmux inject mode** — everything gated on `MATTERMOST_INJECT_TARGET`:
  pane idle detection, `/queue` prefix, send-keys Enter-gap dance, `!`
  direct commands, `classifyInbound`. It exists to drive TUI runtimes and is
  container-specific. This port delivers inbound posts ONLY via
  `notifications/claude/channel`.
- **Attachment downloads** (`MATTERMOST_FILE_DIR`, image/file refs,
  `getFileInfo`/`downloadFile`) — stretch goal only; the REST plumbing for it
  may be omitted. If you do it, keep it cleanly separated.
- **GlitchTip/Sentry** — replace with stderr logging (use the `tracing` crate
  or plain `eprintln!`). Do not add a dependency on a Sentry SDK.
- **Cross-process typing stop-marker** (fs watch on /tmp/mattermost-typing) —
  optional; the single-process typing indicator IS in scope.

## Tests

Port every behavior tested in `mattermost.test.ts` (the 7 client behaviors)
and the in-scope parts of `inbound.test.ts` (system-event allowlist/suppression,
inbound prefix, formatChannelPosts). The reference tests run against an
in-process fake Mattermost server — exercise the real client code paths, don't
test mocks. Use `wiremock` or a raw `tokio::net::TcpListener` for the fake
HTTP server. `cargo test` must pass with zero failures; `cargo clippy` must be
clean (no warnings).

## Rust project shape

- Crate name: `mattermost-mcp` (binary), module path `mattermost_mcp`
- `src/main.rs` entry point, `src/` modules for the client, server, inbound
  helpers — idiomatic layout, not a single main.rs dump
- Use `tokio` as the async runtime
- Use `reqwest` for HTTP, `tokio-tungstenite` for websocket, `serde`/`serde_json`
  for JSON, `tracing` for logging
- Use `rmcp` (official MCP Rust SDK) if it supports the needed features;
  otherwise hand-roll the MCP JSON-RPC layer and document why in PORT-NOTES.md
- Rust edition 2024 (or 2021 if 2024 has issues — document your choice)
- No platform-specific code unless necessary (file locking for cross-process
  dedupe uses Unix APIs — guard with `#[cfg(unix)]`)
- Stretch goal (optional, clearly separated, behind a cargo feature flag):
  an HTTP/SSE MCP transport served over Tailscale. Rust has no native tsnet
  crate; the acceptable honest outcome is documented infeasibility with
  evidence, or using `libtailscale` C bindings via FFI — your call, but
  document it honestly in PORT-NOTES.md. Do NOT let this distract from the
  core port; it's a bonus.

## PORT-NOTES.md (required deliverable)

An honest engineering log of the port, written for a writeup that will be
published: SDK version and any API friction, websocket/HTTP library choices
and why, every wall you hit with how you got around it, final LOC (port vs.
reference), binary size, build time, startup characteristics, async task/
channel design notes, borrow-checker fights and how you resolved them, and a
short "what Rust made easy / what Rust made hard" list. No fluff; findings only.

## Definition of done

- `cargo build` and `cargo clippy` clean; `cargo test` green (all ported tests)
- The server runs under a real MCP stdio client: initialize → tools/list →
  tools/call all work
- README.md: what it is, status, build & run instructions, the env table,
  an example MCP client config, explicitly listed out-of-scope items
- PORT-NOTES.md complete
- Everything committed to main with meaningful messages; no secrets (placeholders
  only); MIT license file preserved

When you are done, print a summary of: test results, what passed, what's
stubbed, what's missing, and the honest gaps.
