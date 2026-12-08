# mattermost-mcp

A Rust stdio MCP server bridging one Mattermost channel to an agent. Incoming posts become `notifications/claude/channel` notifications; the agent uses `reply`, `post`, `react`, `history`, and `search` to interact with Mattermost.

The core port is implemented and covered by 30 passing tests against local HTTP/websocket servers, subprocesses, and an official MCP SDK client over stdio. Uses the official `rmcp` 3.12.1 SDK. No required behavior is stubbed. Production Mattermost and interactive agent applications have not been tested. A client must support the experimental channel notifications to receive inbound chat; ordinary MCP tool support alone is insufficient.

## Build and run

Rust **1.95+**, edition 2024. The lockfile is committed. No Bun, Node.js, native TLS installation, or JavaScript runtime is needed.

```sh
cargo build --locked
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

Configure the required environment variables, then let your MCP client launch `target/release/mattermost-mcp`. Direct invocation expects newline-delimited MCP JSON-RPC on stdin; stdout is reserved for that protocol. Diagnostics go to stderr. Closing stdin or pressing Ctrl-C stops the connection worker and typing task.

Example MCP client configuration (replace all placeholders):

```json
{
  "mcpServers": {
    "mattermost": {
      "command": "/absolute/path/to/mattermost-mcp",
      "env": {
        "MATTERMOST_URL": "https://mattermost.example.invalid",
        "MATTERMOST_BOT_TOKEN": "TOKEN_PLACEHOLDER",
        "MATTERMOST_CHANNEL_ID": "CHANNEL_ID_PLACEHOLDER",
        "MATTERMOST_STATE_DIR": "/absolute/path/to/mattermost-state"
      }
    }
  }
}
```

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `MATTERMOST_URL` | Required | Mattermost base URL; trailing slashes are removed. |
| `MATTERMOST_BOT_TOKEN` | Required | Bot bearer token, used for REST and websocket authentication. |
| `MATTERMOST_CHANNEL_ID` | Required | Channel to subscribe to and use for `post`, `history`, and `search`. |
| `MATTERMOST_STATE_DIR` | `~/.claude/channels/mattermost` | State directory; created at startup. |
| `MATTERMOST_PING_INTERVAL_MS` | `30000` | Application ping interval; `0` disables it. |
| `MATTERMOST_ALLOW_SYSTEM_EVENTS` | Unset | Suppress system posts by default; `all` or a comma-separated type list permits them. Case-insensitive. |
| `MATTERMOST_INBOUND_PREFIX` | Unset | Trimmed standing instruction prepended with a blank line; blank leaves the original body unchanged. |

Missing/empty required configuration prints an error to stderr and exits with status 1. Invalid ping intervals also fail startup. Channel IDs must contain only ASCII letters, digits, underscores, or hyphens.

The selected state directory may contain `.env`, using literal `KEY=VALUE` lines. Existing environment variables win. There is no shell expansion, quote removal, or `export` syntax. Choose `MATTERMOST_STATE_DIR` in the process environment, before `.env` is read.

State files:

- `last-seen-CHANNEL_ID.json`: `{ "create_at": 123, "post_id": "POST_ID_PLACEHOLDER" }`. Updated atomically under a portable file lock, never backwards. A `.lock` sidecar remains alongside it.
- `access.json`: optional sender policy, re-read for each inbound post. Missing or unreadable/corrupt JSON defaults to open access.

```json
{
  "policy": "allowlist",
  "allowFrom": ["USER_ID_PLACEHOLDER"]
}
```

Set `policy` to `open` to allow everyone. Atomic per-post dedupe claims live in `/tmp/mm-channel-dedup-CHANNEL_ID`, pruned to approximately 500 entries. The standard `TMPDIR` environment variable can relocate that directory; instances needing shared dedupe must use the same location. Tests use directories inside this repository.

## Behavior

| Tool | Arguments | Result |
| --- | --- | --- |
| `reply` | `channel_id`, `text` | Posts to the supplied channel without threading; returns `sent`. |
| `post` | `text` | Posts to the configured channel; returns `sent`. |
| `react` | `post_id`, `emoji` | Removes surrounding colons; returns `reacted`. |
| `history` | Optional numeric `limit` | Default 50, clamped to 1–200; oldest-first transcript. |
| `search` | `query` | Team search filtered to this channel, with match count and oldest-first transcript. |

Blank text/query returns an MCP tool error. History resolves usernames best-effort and labels unknown users `user:<first 8 chars>`. Every reply/post/react invocation stops local typing, including failed/invalid calls.

The websocket sends numbered authentication and ping actions. Any inbound frame proves liveness. Unanswered pings force reconnection; failed connections back off from 1 to 30 seconds, resetting after a successful connection. First connection without valid state records the newest post without replaying history. Reconnects fetch the newest 50 posts, delivering newer posts oldest-first while holding live arrivals and deduplicating overlap.

System-event and sender checks precede disk claims, typing, and notification routing. Accepted posts start typing immediately, every four seconds, for at most five minutes. Permission requests from the client become channel prompts; matching `yes abcde` / `no abcde` replies become permission notifications instead of chat. The five-letter ID alphabet excludes `l`.

## Limits and excluded scope

Backfill is one page of 50 posts. It does not recover arbitrarily long outages or distinct posts sharing the saved timestamp. State and dedupe claims precede notification delivery: a crash in that gap can lose a notification. This is not a durable exactly-once queue. See [PORT-NOTES.md](PORT-NOTES.md) for test mapping, engineering findings, measurements, and differences from the reference.

Not implemented: tmux injection and direct-command handling, attachment downloads/references, GlitchTip/Sentry, cross-process typing stop markers, or the optional Tailscale HTTP/SSE transport. Attachment-only posts retain empty chat content; history shows `(no text / attachment)`. Typing cancellation is local to each process.

MIT licensed; the original [LICENSE](LICENSE) is preserved.
