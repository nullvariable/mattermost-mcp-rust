# Port notes

Implemented from `docs/PORTING.md` and the read-only TypeScript reference: `mattermost.ts`, `server.ts`, `inbound.ts`, their tests, `access.ts`, and the production TUI bridge document. All writes, build caches, and test state for this work stayed inside the Rust repository. No production credentials or deployment endpoints were used.

## SDK and dependency findings

`CARGO_HOME="$PWD/.cargo-home" cargo info rmcp` queried crates.io and downloaded **rmcp 3.12.1**. Registry metadata identifies `modelcontextprotocol/rust-sdk` as its repository, Apache-2.0 licensing, and Rust 1.88 as its minimum. The crate is pinned exactly, with resolved transitive versions in Cargo.lock. The crates.io HTML page required JavaScript and a direct registry API request returned HTTP 403; Cargo's registry lookup succeeded. No version was guessed.

SDK source inspection found `CustomNotification`, `ServerNotification::CustomNotification`, `ClientNotification::CustomNotification`, `Peer::send_notification`, and `ServerHandler::on_custom_notification`. Both experimental methods and the incoming permission request use these APIs. Stdio, JSON-RPC dispatch, initialization, and tool responses remain SDK-owned. No hand-written protocol fallback or extra transport layer was needed.

A final regex review also restricted case folding of verdict words and IDs to ASCII. Rust regex Unicode case folding would otherwise admit non-alphabet characters such as the Kelvin sign or long s; regression cases now reject them.

Concrete SDK friction: the first build failed because the older `Content::text` spelling no longer exists; 3.12.1 uses `ContentBlock::text`. `call_tool` returns `CallToolResponse`, so a `CallToolResult` is converted with `.into()`. `get_info` returns `ServerConfig`. These were resolved by reading the downloaded SDK source. Exact tool schemas/descriptions and instructions are separate static assets, transcribed from the reference, avoiding macro-generated schema differences. The real SDK client's stdio test compares the wire definitions against those assets. Client/child-process SDK features are development dependencies only; the production dependency enables server and stdio features without SDK defaults.

Library choices:

- Tokio owns tasks, timers, channels, cancellation, and network I/O.
- reqwest 0.12.28 supplies pooled REST requests with Rustls and JSON. Requests have a 30-second timeout, carry bearer authentication, reject redirects, and ignore `*_PROXY` environment variables (added in the review pass; see below). Error text reports HTTP status without copying remote bodies or configured URLs into logs.
- tokio-tungstenite 0.28.0 supplies the production websocket and Rustls/WebPKI TLS support. It offers stream/sink integration with Tokio, so no alternative websocket stack or manual framing was needed. The test-only Axum server transitively uses a separate tungstenite version.
- serde/serde_json handle wire structures; regex handles the exact verdict pattern and transcript newline collapsing; chrono renders UTC timestamps.
- tracing writes to stderr. SDK logs are filtered to warnings because its informational notification logs include payload contents.

Rust 1.95.0 / Cargo 1.95.0, edition 2024, compiled successfully. No edition fallback or unsafe code was necessary. `std::fs::File::lock` and `OpenOptions::create_new` avoid direct Unix APIs; no platform-specific locking implementation is present. Only Linux was exercised.

## Task, ordering, and state design

One websocket supervisor owns the socket, sequence counter, backoff, and delivered-ID cache. Both a close and a keepalive failure break the same loop into one reconnect delay. Ownership eliminates the callback race that needed the reference's per-socket `lost` flag. The delay sequence is 1, 2, 4, 8, 16, 30, 30… seconds; successful websocket connection resets it.

The supervisor polls a pinned backfill future alongside incoming frames and ping ticks. Live posts are held in arrival order until the snapshot and username lookup complete. Backfill posts are sorted oldest-first, then the held queue passes through the same 500-ID delivery cache. An implementation review caught an ordering hazard: on socket loss during backfill, flushing newer live posts first could move the saved position past history. The supervisor now finishes that backfill attempt before flushing held posts; a dedicated regression test covers it.

A bounded 512-event Tokio channel connects the websocket worker to the serial inbound pipeline. The latter applies system filtering, sender access, disk claims, typing, and permission/chat routing before calling the SDK peer. This serial path makes delivery order explicit. The held-live vector is not bounded; prolonged/large bursts during backfill can consume memory. A blocked MCP consumer can fill the bounded channel and stall websocket processing. These are throughput limits, not claims of unlimited buffering.

The bot ID and the channel team cache are async OnceCells. Clones share the HTTP pool and caches. The typing task sends immediately and every four seconds, with a separate five-minute deadline that also interrupts an in-flight typing request. Its handle is aborted on every reply/post/react invocation and on normal server shutdown. Client disconnect or Ctrl-C cancels the websocket supervisor and drops the socket. SIGTERM uses the platform's normal process termination rather than an explicit graceful handler.

Last-seen writes lock a sidecar, reload and compare the current timestamp, then atomically rename a temporary JSON file. This strengthens the reference's plain write against torn files and competing processes. Small filesystem operations are synchronous; they can block an executor thread on a slow filesystem. File handles release locks on drop. Writes are not fsynced, so crash/power-loss durability is not promised.

Disk claims use atomic `create_new(true)`; `AlreadyExists` skips delivery, other errors log and fail open, as in the reference. Pruning sorts filesystem modification times and retains approximately 500 files. The directory is `$TMPDIR/mm-channel-dedup-CHANNEL_ID`, falling back to the brief's `/tmp/...` path only when `TMPDIR` is unset. Tests use this to keep claims inside the repository; in production any inherited `TMPDIR` (always set on macOS, for example) relocates it, so instances that should share dedupe must share `TMPDIR`. Channel and post IDs used in paths are restricted to safe ASCII components.

Borrow-checker friction was small and concrete: the fake HTTP handler moved its `Method` into a recorded request, then needed it for routing. Cloning that small value resolved E0382. The backfill future borrows an immutable client while mutable socket/cache state stays local to the supervisor. Shared `Arc` state and owned events avoided callback lifetime or self-referential-struct machinery. No unsafe workaround was used.

## Contract decisions and reference differences

The brief takes precedence where its contract differs from the TypeScript source:

- `post` returns `sent`, rather than `sent to CHANNEL_ID`.
- Search always prefixes the match count, including zero matches; the source omits the header for zero.
- Cross-process dedupe applies to the notification path; the reference calls it only from tmux injection.
- Every reply/post/react invocation cancels typing, including empty inputs and failed REST calls; the source cancels after success.

Other deliberate differences: transcripts explicitly sort by timestamp instead of reversing API order; access.json is re-read per post instead of only at startup; state uses locking and atomic replacement; HTTP errors omit potentially sensitive response bodies; invalid ping settings and unsafe channel IDs fail startup. Emoji stripping removes all surrounding colons. Optional `.env` values are merged into configuration without mutating global process environment (which would require unsafe environment mutation in edition 2024).

As in the reference, client-level echo/delivered-ID filtering and position persistence precede the server's inbound gating. The system filter is the first operation in that server pipeline. A suppressed or denied post can therefore advance the replay position without starting typing, claiming a disk marker, or notifying the agent. Permission verdicts start local typing just as accepted chat does; they are consumed as verdicts and never also forwarded as chat. The relay does not maintain an additional pending-request registry; the MCP client correlates request IDs.

## Verification

28 tests pass; zero failures and zero ignored tests. All seven reference client test behaviors and every in-scope inbound helper behavior are represented. The fake Mattermost server binds a Tokio TCP listener with Axum HTTP/websocket handling; the actual reqwest and websocket client paths run against it. It records bearer headers, bodies, query strings, socket actions, and connection attempts. No production-client methods are mocked.

| Required behavior | Test evidence |
| --- | --- |
| 1. Ping and any-frame liveness | Configured ping interval, arbitrary invalid-JSON replies keeping the connection alive, and interval zero disabling pings. |
| 2. Single loss path | Close near an unanswered ping produces one new connection; maximum concurrent connections remains one. |
| 3. Backoff and reset | Real failed handshakes measure 1/2/4-second retry delays, then a successful connection resets the next delay to 1 second; a direct backoff test covers the 30-second cap. |
| 4. Last-seen persistence | Live delivery advances state, older posts do not regress it, and competing writers retain the highest timestamp. |
| 5. Backfill | Oldest-first replay, usernames, bot exclusion, every reconnect, fresh/corrupt state seeding without replay. |
| 6. Live-hold | HTTP snapshot deliberately blocked while live posts arrive; ordering retained, including socket loss during backfill. |
| 7. Delivered IDs | Live/backfill overlap and repeat frames deliver once; cache eviction at 500 entries. |
| 8. Cross-process dedupe | Eight actual subprocesses race one claim: exactly one wins; pruning and path rejection tested. |
| 9. System-event filtering | Default suppression, `all`, case-insensitive comma list, regular/custom posts, and gating before disk claims. |
| 10. Sender gating | Missing/corrupt/open/allowlist cases, plus pipeline denial before claims. |
| 11. Typing | Real HTTP calls under Tokio virtual time: exactly 75 sends before five minutes, then no more; every write tool cancels it. |
| 12. Empty text | Both tools return exact errors without HTTP posts; also verified through real stdio. |
| 13. Permissions | Prompt POST, nonfatal POST failure, allow/deny parsing, excluded `l`, and bidirectional stdio notifications. |
| 14. Formatting | UTC minute timestamps, oldest-first ordering, names/fallback IDs, newline collapse, blank and empty histories. |

Additional tests cover REST auth/bodies, history limits, search channel filtering and team caching, username failure fallback, malformed frames, inbound prefix preservation, environment precedence, and missing-config exit status/stdout cleanliness.

The official SDK client launches the real compiled binary with `TokioChildProcess`, initializes it, checks all five tool definitions, calls every tool, receives chat, sends a permission request, and receives the verdict. This verifies stdio interoperability with a real protocol client. No manual Claude Code, Hermes, or other interactive UI session was tested. One early startup assertion incorrectly expected URL to be the first missing variable; configuration validates channel ID first. The assertion was corrected; startup already exited with the required status and a clear message.

Final checks after the ASCII verdict-alphabet correction (Cargo cache kept under `.cargo-home`):

```text
cargo build
Finished `dev` profile [unoptimized + debuginfo] target(s) in 2.29s

cargo clippy --all-targets -- -D warnings
Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.74s

cargo test
Finished `test` profile [unoptimized + debuginfo] target(s) in 1.73s
client:  12 passed; 0 failed; 0 ignored; finished in 8.07s
inbound: 10 passed; 0 failed; 0 ignored; finished in 0.26s
server:   4 passed; 0 failed; 0 ignored; finished in 0.06s
stdio:    2 passed; 0 failed; 0 ignored; finished in 0.07s
```

The library/binary unit and doc-test harnesses also passed, with zero tests; the 28 tests live in integration targets. All commands exited 0. Clippy emitted no warnings. `cargo fmt --all` was applied.

## Measurements

Measured locally on Linux with Rust 1.95.0; these are individual observations, not benchmark distributions.

| Item | Observed result |
| --- | --- |
| Rust production source, `wc -l src/*.rs` | 835 lines, including comments/blank lines. |
| Static contract assets | 89-line tools.json and 13-line instructions text (no final newline). |
| Rust test source including shared TCP fixture | 1,071 lines. |
| Reference production files: mattermost.ts/server.ts/inbound.ts/access.ts | 1,590 lines. |
| Reference mattermost.test.ts/inbound.test.ts | 401 lines. |
| Final stripped release binary | 9,366,600 bytes (8.93 MiB). |
| Debug binary after test-feature unification | 132,101,936 bytes (125.98 MiB), including debug information. |
| First release-profile build, dependencies already downloaded | Cargo reported 23.06 s; `/usr/bin/time -p` reported `real 22.00`, `user 209.53`, `sys 23.14`. |
| Final release rebuild after the verdict correction | Cargo reported 9.65 s. |
| Final incremental debug build | Cargo reported 2.29 s. |
| One debug-binary launch + SDK initialize handshake | 7.175491 ms in the stdio test. |

Release settings are `strip = true`, `lto = "thin"`. The two build timing instruments differ; the literal readings above are retained rather than reconciling them into a claimed benchmark. No fully cold download/build or TypeScript runtime performance benchmark was made. Source counts exclude Cargo.lock, documentation, and generated dependencies. The reference includes substantial excluded tmux/attachment code, so the smaller Rust source count is not a language-efficiency comparison.

MCP initialization does not wait for Mattermost networking: the client starts the HTTP identity lookup/websocket worker after the MCP handshake. Actual inbound readiness additionally depends on REST, websocket connection, backfill, and username lookup latency. The startup sample measures MCP readiness only. There is no external runtime or child process on the default production path (TSNET mode adds a child `tailscaled`; see the addendum).

## Limits, omitted scope, and Rust findings

No core tool or required behavior is stubbed. No live production integration, sustained load test, power-loss test, Windows/macOS run, or adversarial filesystem test was performed. TLS code builds, but local fixture traffic is plaintext; certificate deployment behavior is unverified. Ambient proxies are never used: REST ignores `*_PROXY` and tokio-tungstenite has no proxy support. The only proxy is the TSNET service-auth loopback CONNECT proxy described in the addendum.

Inherited delivery limits matter: a single newest-50 backfill page cannot recover longer outages; strict `create_at > last.create_at` excludes distinct posts at the saved timestamp. Initial seeding can similarly miss history if the initial REST fetch fails before a newer live post advances state. State persistence and disk claiming happen before the MCP notification is acknowledged: a crash or failed output in that window can suppress replay. Pruned claims allow old duplicates to be delivered again. Exactly-once delivery is not guaranteed. There is no explicit websocket handshake timeout beyond underlying network behavior, although cancellation interrupts a pending connect. Typing is best-effort.

Excluded and absent: all tmux injection/idle detection/queue/direct-command paths, attachment downloads and file refs, GlitchTip/Sentry, and cross-process typing stop-marker broadcasting. Attachment-only live events remain empty messages, matching the source with downloads disabled. The optional Tailscale identity feature was added later; see the addendum at the end of this file.

Rust made socket lifecycle ownership, typed malformed-event rejection, cancellation, portable atomic claims, and shared caches straightforward. Rust made SDK version-specific response types and async ownership boundaries more explicit work; compile times and dependency feature unification also required attention. Those costs are visible in the measured builds. There were no unresolved borrow-checker blockers and no need to abandon the official SDK.

## Review pass

A second agent reviewed the port against the 14 behaviors in `docs/PORTING.md` (the brief, not the TypeScript source). It also checked panic and concurrency safety, the security posture, and Rust idioms. The contract decisions listed above were treated as intentional and left alone.

**Behaviors.** All 14 conform to the brief. Evidence was read in `src/client.rs` (supervisor/session, backoff, backfill, live-hold, deliver), `src/state.rs` (locked last-seen, delivered cache, `create_new` claims), `src/inbound.rs` (system filter, access, verdict regex, formatting), and `src/server.rs` (pipeline order, typing, tools, permission relay). Each one is backed by an existing test. Behavior 8 has one documented divergence: the claim directory follows `TMPDIR` (see above). It was kept because both copies of the server inherit the same environment and the subprocess tests depend on it. The wording above was corrected to say this applies in production too, not only in tests.

**Bugs fixed (failing test first, then fix):**

- REST honoured ambient `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (reqwest's default), while the websocket always connected directly. An inherited plaintext proxy would have seen the bearer token. The client is now built with `.no_proxy()`. Test: `stdio::ambient_proxy_environment_is_ignored` runs the real binary with a dead proxy in its environment.
- The websocket URL used `replacen("http", "ws", 1)`, which is unanchored and case-sensitive. With a base URL that REST accepts, such as an upper-case scheme, the websocket got an unsupported scheme. Connect errors are not logged, so the supervisor retried forever without connecting and without any diagnostic. Now only a leading, case-insensitive `http` is swapped (`websocket_url`). Test: `client::websocket_url_swaps_only_a_leading_http_scheme`.

**Cleanups (no behavior change):** the per-connection body of `run()` (seven levels of nesting) became `session()`, and the duplicated backfill-delivery block became `deliver_backfill()`. Ownership is unchanged: one socket owner, one path to the backoff delay, and backfill finishes before held posts flush. The socket is now dropped as soon as it is lost instead of after that flush. The team-id cache is a `OnceCell` like the bot id, which removes a `Mutex<Option>` and an `unwrap`. Tool dispatch moved out of an inline async block into `Server::dispatch`, which rustfmt can format. `parse_posts` now borrows its input. A bad `MATTERMOST_PING_INTERVAL_MS` now names the variable in the startup error; the existing config test asserts this.

**Checked and left as is:**

- Malformed frames cannot cause a panic. `serde_json::Value` indexing returns `Null`. `&when[..16]` always slices ASCII RFC 3339 text of at least 16 bytes, and out-of-range timestamps fall back to the epoch. The `Delivered` eviction `unwrap` is guarded by `len > 500`. The remaining `unwrap`/`expect` calls parse static assets or static regexes, and the stdio test exercises them.
- The token appears only in `bearer_auth` (which marks the header sensitive) and in the websocket authentication frame. `Config` and `Client` do not derive `Debug`. REST errors carry only the status code. In the reqwest 0.12.28 source, body/decode errors attach no URL. Post and channel IDs are validated before they are used in paths.
- Ping and auth frames are sent inside the `select!` arm. A send stuck on a full TCP buffer would delay keepalive detection until the kernel reports an error. The frames are tens of bytes, so this was not changed.
- The typing interval keeps Tokio's default `Burst` tick behavior. After a slow typing POST, missed 4-second ticks fire back to back. This is cosmetic for a best-effort indicator, and the exact-count typing test under paused time depends on the current schedule.
- An unknown tool name returns an `isError` result rather than a JSON-RPC error. The brief does not specify this case.

**Final verification** (`CARGO_HOME=$PWD/.cargo-home`): `cargo fmt --all --check` clean, `cargo build` clean, `cargo clippy --all-targets -- -D warnings` clean, and `cargo test` reports 30 passed, 0 failed, 0 ignored (client 13, inbound 10, server 4, stdio 3). That is the 28 original tests, none deleted or weakened, plus the two new regression tests. The ping-interval assertion extends an existing config test.

## Addendum: Tailscale identity authentication

The optional Tailscale identity feature (brief: `docs/TAILSCALE-AUTH.md`; locked contract: `janus-public/docs/tailscale-auth.md`) is implemented in full: config contract, client auth (`LISTEN`/`ALLOW`) and service auth (`EXPECT_MM_DEVICE`). User-facing mechanism, deployment and validation details are in [docs/tailscale-auth.md](docs/tailscale-auth.md). Nothing is stubbed. The feature was built by one agent (commit `646db37`), which stopped at its usage limit with the child-monitor fix uncommitted; a second agent reviewed, committed (`bf57e95`) and documented it. The first agent left no engineering log, so the walls below are reconstructed from the code, its comments and the uncommitted diff, not from a record of attempts.

**Mechanism.** A child `tailscaled --tun=userspace-networking` with the reference's exact flags, the `tailscale` CLI for `serve reset`/`up`/`serve --bg`, and the LocalAPI over the child's Unix socket for status, WhoIs and `ts-dial`. The investigation of `tailscale` 0.7.1 (tailscale-rs preview) and `tsnet` 0.1.0 (libtailscale FFI) is in the doc's "Mechanism investigation" section, with source evidence. In short: tailscale-rs lists HTTPS certificates, Serve and MagicDNS as unsupported, so it cannot serve the inbound half, and its peer-lookup API was not shown to carry the WhoIs fields. `tsnet`'s C API has no WhoIs, certificate or Serve call and needs Go at build time. It might reach WhoIs through `tailscale_loopback`'s LocalAPI, but it was not built or tested. Child `tailscaled` was the only path known to deliver the whole contract.

**What the integration required.**

- `Config::load_environment` was split out of `Config::from_map`, so TSNET values come from the same state-dir `.env` loader with process precedence. `main.rs` parses the TSNET config after the base config and only then enters `tailscale::runtime`.
- rmcp's `transport-streamable-http-server` feature plus `axum` for the backend, `nix` for SIGTERM and `tempfile` for the key directory. No native or Go dependency.
- `Server::with_notifications` plus `on_initialized`. Each initialized session (stdio and every remote one) subscribes to a 512-slot broadcast of inbound Mattermost notifications. In the default build `notifications` is `None`, so this does nothing.
- `Client::with_proxy`: REST through `reqwest::Proxy::https(<loopback>)`, with ambient proxies and redirects still disabled. WSS goes through the same proxy via `connect_proxy` and then `client_async_tls`.

**Walls and workarounds.**

1. **rmcp's Host allowlist.** `StreamableHttpServerConfig` defaults to loopback-only `allowed_hosts`. Serve keeps the external `Host`, so every proxied request would be rejected. The list is cleared (`http.rs`); the mandatory WhoIs, `/mcp` and `Origin` checks run before rmcp sees the request.
2. **Body cap before dispatch.** rmcp's `max_request_body_bytes` applies inside the SDK. To bound chunked bodies before a session slot is reserved, the backend reads POST bodies itself with `to_bytes(body, 1 MiB)` and a 30 s timeout, then rebuilds the request.
3. **Atomic session cap.** Concurrent `initialize` requests could each see 127 sessions. A creation mutex serializes session creation only; `http_concurrent_session_cap_is_atomic` checks 128 accepted and 4 refused.
4. **`ts-dial` upgrade framing.** No hyper upgrade client over a Unix socket was used. The request is written by hand and the response head is read one byte at a time up to `\r\n\r\n` (8 KiB cap), so tunnel bytes coalesced with the `101` are not swallowed by a buffered reader.
5. **tokio-tungstenite has no proxy support.** The websocket opens the CONNECT tunnel itself (`connect_proxy`) and runs TLS over it, so the WSS and REST paths share one verified proxy and keep hostname validation.
6. **Child monitor rework (the uncommitted fix).** Originally `Node` owned the `Child`. Death was only noticed by `try_wait` in the readiness loop and by `node.exited()` in the runtime's final `select!`. That select is reached only after `PinnedService::new`, `client.bot_id()` and `serve --bg` finish. A child that died during `serve reset`/`up` went unnoticed until the 35 s CLI timeout. A child that died while Mattermost startup was pending was not noticed at all. `exited(&mut self)` also needed a mutable borrow of the node that the work future already borrowed. Now a monitor task owns the `Child` and cancels a `dead` token on exit, or SIGTERMs it with a 3 s kill fallback when `shutdown` fires. Startup selects on `dead` (`node.rs`) and so does the whole runtime (`runtime.rs`), which exits 1 with `[tsnet] child tailscaled exited; terminating bridge`. `Drop` now cancels `shutdown` rather than `start_kill`, and `kill_on_drop(true)` remains as a fallback if the runtime drops the monitor. The fix added the end-to-end runtime test (real binary, fan-out to stdio and SSE, stdin EOF keeps serving, SIGKILL of the child exits 1 without the key in stderr), a cancellation-during-`up` test and a `.env`-precedence test. The fake `tailscaled` gained a WhoIs answer for the end-to-end test.
7. **`serve reset` on a fresh node.** Matches the reference after its fix `d3f9f0b`: tolerated only when `tailscaled.state` was absent before launch. The Roc port reproduced the real failure (`netMap is nil`) against tailscale 1.104.5; this port did not run a real daemon.

**Contract review (second agent).** Each area was checked against the brief and the reference's `tailscale-auth.ts`, and all conform: empty vs unset, unknown names, ALLOW grammar and the user/tag rule, WhoIs deny-and-log even for `*`, stable-ID session binding with per-request reauth, `Origin`, `/mcp` only, the 1 MiB and 128 limits, IP+ID pinning with WhoIs before and after each dial, fail-closed `403` before the tunnel opens, no direct fallback, the key never in argv or logs, the 0600 key file removed on every path, the reset rule, and child death ending the bridge. No code change was needed beyond committing the monitor fix. Two parser edge cases match the reference rather than the prose: `LISTEN=:0080` is port 80, and `device:host.` (trailing dot) is rejected at parse time.

**Tests.** `cargo test` reports 46 passed, 0 failed: client 13, inbound 10, server 4, stdio 3 (the 30 pre-feature tests, unchanged) plus tailscale 16. The tailscale suite takes about 35 s because the CLI-timeout test waits out the real 35 s kill. It needs `python3`, which runs the fake `tailscale`/`tailscaled` fixtures. `default_stdio_is_byte_identical_to_baseline` compares the default stdio `initialize` + `tools/list` against a recorded fixture.

**Measurements.**

| Item | Observed result |
| --- | --- |
| Stripped release binary before the feature | 9,366,600 bytes (8.93 MiB), measured at the pre-feature commit. |
| Stripped release binary after (`bf57e95`, `cargo build --release`) | 12,361,296 bytes (11.79 MiB): +2,994,696 bytes, +32%. |
| Release build after the feature, dependencies cached | Cargo reported 29.11 s. |
| Production source added, `git diff --shortstat 8bccb65 HEAD -- src` | 1,028 insertions, 13 deletions. 940 lines in `src/tailscale/` (auth 243, http 178, node 213, runtime 101, transport 199, mod 6), the rest in client/config/server/main/lib. |
| Test source added | `tests/tailscale.rs` 998 lines, plus 51 lines of Python fixtures and a 4-line baseline fixture. |

`axum` is a production dependency with its `ws` feature enabled. Only the tests need `ws`, so dropping it may shrink the binary; this was not measured.

**Honest gaps and limits.**

- No live tailnet validation: no enrollment, certificate issuance, ACL enforcement, real Serve `X-Forwarded-For` overwrite, real `ts-dial` against `tailscaled`, real remote MCP client through Serve, or custom control plane. No real `tailscale`/`tailscaled` binary was run in this port.
- Fixtures are plaintext loopback and fake executables. The fake LocalAPI follows the reference's documented JSON shapes. Only the service-proxy test uses real TLS, with an `rcgen` self-signed certificate.
- Loopback is not a security boundary against other local processes. A local process can forge `X-Forwarded-For` to the backend or reach the LocalAPI socket. This is the reference's trust model, documented in the doc.
- Sessions are never reclaimed except by `DELETE` or restart. An open SSE stream is not re-authenticated. The notification broadcast drops events for a lagging consumer and logs a warning.
- After SIGKILL of the bridge, `owner.lock` remains by design and the child relies on `kill_on_drop` or the supervisor. Linux (WSL2) only; Unix sockets and signals rule out Windows.
- Hostname pinning is per process, not persisted, as the contract states.
