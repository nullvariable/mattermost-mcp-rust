# Optional Tailscale identity authentication (Rust port)

This is the Rust implementation of the optional Tailscale identity feature. The
locked contract is the reference's
[`janus-public/docs/tailscale-auth.md`](../../janus-public/docs/tailscale-auth.md)
(merged from branch `tsnet-auth-2026-12-02`). This file covers how the Rust port
delivers that contract, why it uses this mechanism, how to deploy it, and what
was and was not validated. Build history and walls are in
[PORT-NOTES.md](../PORT-NOTES.md#addendum-tailscale-identity-authentication).

## Status

| Part of the contract | Rust port |
| --- | --- |
| `MATTERMOST_TSNET_*` config contract | Implemented in full (`src/tailscale/auth.rs`). |
| Client auth: `LISTEN` + `ALLOW` (remote MCP over tailnet HTTPS, WhoIs on every request) | Implemented (`src/tailscale/http.rs`, `node.rs`, `runtime.rs`). |
| Service auth: `EXPECT_MM_DEVICE` (pinned Mattermost peer, tailnet-only dialing) | Implemented (`src/tailscale/transport.rs`, `src/client.rs`). |

Nothing is stubbed in production; fakes exist only in `tests/`. With no
`MATTERMOST_TSNET_*` variable set, `main.rs` never enters `tailscale::runtime`:
no child process, LocalAPI call, proxy, listener or signal handler. The stdio
`initialize` + `tools/list` output is byte-identical to the pre-feature build
(`tests/tailscale.rs::default_stdio_is_byte_identical_to_baseline`). Tailscale
code is compiled into the binary either way; there is no Cargo feature gate.

## Contract summary

The locked doc is authoritative. This is a pointer, not a restatement.

- Values come from the process environment and the state-dir `.env` loader
  (`Config::load_environment`); the process environment wins.
- Every value is trimmed. Unset and empty differ: an explicitly empty TSNET
  variable fails startup, including one supplied by `.env`.
- Unknown `MATTERMOST_TSNET_*` names fail startup. A nonempty configuration must
  enable `LISTEN` or `EXPECT_MM_DEVICE`. Errors name variables, never values,
  and never echo the auth key.
- `ALLOW` accepts `user:<login>` (exact, case-sensitive, untagged nodes only),
  `tag:<tag>` (the whole rule is the tag), `device:<hostname>`
  (case-insensitive) and `*`. Empty entries and any other syntax fail.
- WhoIs must return a nonempty `Node.StableID` and `Node.Hostinfo.Hostname`,
  and `Tags`, if present, must be an array of strings (`null` is malformed, as
  in the reference). Errors, timeouts (5 s), unknown addresses, malformed JSON
  and missing identity deny and log one fixed line, even for `*`.
- Limits: 1 MiB request body, 128 concurrent sessions. Abandoned sessions hold
  a slot until restart; there is no SSE replay or session persistence.

The Rust parser matches the reference's `parseTsnetConfig`/`parseAllow`
line for line, including two edge cases: `LISTEN=:0080` is accepted as port 80
(the reference uses `Number()`), and a `device:` rule with a trailing dot is
rejected at parse time (the reference validates the raw rule; only WhoIs
hostnames and `EXPECT_MM_DEVICE` have the terminal dot stripped).

## Mechanism

The Rust port uses the reference mechanism: a child `tailscaled` in userspace
networking mode, the matching `tailscale` CLI for lifecycle and Serve, and the
child's LocalAPI over its Unix socket for status, WhoIs and dialing. No CLI JSON
is parsed.

### Shared: the child node (`src/tailscale/node.rs`)

1. The state directory is created and chmodded to 0700, canonicalized, and an
   exclusive `owner.lock` directory is created (failure means another process
   owns the state, or a stale lock needs inspection).
2. `tailscaled` starts with the reference's exact flags:

   ```text
   tailscaled --tun=userspace-networking \
     --state=<state-dir>/tailscaled.state --statedir=<state-dir> \
     --socket=<state-dir>/tailscaled.sock --port=0 --no-logs-no-support
   ```

   The environment is cleared to `PATH`, `HOME=<state-dir>` and
   `XDG_CACHE_HOME=<state-dir>`. stdin/stdout/stderr go to `/dev/null`, so
   daemon output (login URLs, topology) is never logged.
3. A monitor task owns the `tokio::process::Child`. It cancels a `dead` token if
   the child exits on its own, and on shutdown sends SIGTERM with a 3 s
   `kill` fallback. `kill_on_drop(true)` remains as a last resort if the runtime
   drops the monitor.
4. LocalAPI `/localapi/v0/status` is polled up to 100 × 100 ms.
5. `tailscale --socket=<sock> serve reset` runs before join. A failure is
   tolerated only when `tailscaled.state` did not exist before the child was
   launched (a fresh node has no saved routes and may have no netmap yet);
   otherwise it is fatal. This matches the reference after its fix `d3f9f0b`.
6. Join: `tailscale --socket=<sock> up --auth-key=file:<tmp>/authkey
   --hostname=<name> --accept-dns=false --timeout=30s [--login-server=<url>]`.
   The key is written with `create_new` + mode 0600 inside a `join-*` temp
   directory chmodded 0700; the `TempDir` guard removes it after `up`, on
   failure, and on cancellation. The key is never in argv or logs.
7. Every CLI invocation is killed after 35 s and reports one sanitized error.

### Client auth (`src/tailscale/http.rs`)

After Mattermost startup succeeds (`client.bot_id()`), the runtime binds an
axum server on `127.0.0.1:0` and runs
`tailscale serve --bg --https=<LISTEN port> http://127.0.0.1:<backend>`. Serve
failure is fatal; there is no fallback listener. Each request then goes through
`Backend::handle`:

1. Exactly one `X-Forwarded-For` header holding one literal IP, else deny.
2. WhoIs on that IP through this child's LocalAPI, then `auth::allowed`. Denial
   is `403` with one fixed log line. This runs before routing, on every request.
3. Path must be `/mcp` (`404`); any `Origin` header is refused (`403`).
4. A presented `mcp-session-id` must be owned by the caller's `StableID`, else
   `404`. Without a session, only `POST initialize` with a known protocol
   version is accepted (`400` otherwise).
5. POST bodies are read with `to_bytes(body, 1 MiB)` before dispatch, covering
   chunked bodies (`413` over the cap, `408` after 30 s).
6. Session creation is serialized by a mutex so the 128-session cap (`503`) is
   atomic. The rmcp 3.12.1 `StreamableHttpService` (stateful, SSE) handles the
   MCP traffic. A successful `DELETE` frees the slot.

Stdio and remote sessions share one `Server`: tool handlers, channel, typing
state and permission relay. Inbound Mattermost notifications are broadcast to
stdio and to every initialized remote session (`Server::on_initialized`). With
`LISTEN` set, stdin EOF does not exit; the process keeps serving remote clients
until SIGINT/SIGTERM. Without `LISTEN`, stdin EOF exits as before.

### Service auth (`src/tailscale/transport.rs`)

1. `MATTERMOST_URL` must be HTTPS with no userinfo.
2. The URL host must match exactly one peer in the child's
   `/localapi/v0/status` netmap: a tailnet IP, a full MagicDNS name
   (case-insensitive, terminal dot ignored) or an unambiguous short name
   (`auth::resolve_peer`). No ambient DNS is consulted.
3. That IP is WhoIs-checked against `EXPECT_MM_DEVICE`, and the IP and
   `StableID` are pinned for the process lifetime (`PinnedService::new`).
4. A loopback CONNECT proxy (`Proxy`) accepts only `CONNECT <original
   authority> HTTP/1.1`. For each tunnel it checks WhoIs, opens a LocalAPI
   `POST /localapi/v0/dial` with `Upgrade: ts-dial` to the pinned IP, and checks
   WhoIs again (same hostname and same stable ID). Only then does it answer
   `200`. On any failure it logs and answers `403`. The client has not sent a
   byte of TLS, so the bot token is never sent.
5. REST uses `reqwest` with `Proxy::https(<loopback proxy>)`, `.no_proxy()` for
   ambient variables, and redirects disabled (`client.rs`). The websocket uses
   the same proxy via `connect_proxy` before the TLS handshake. TLS still
   validates the original hostname against the CA roots. No direct-network
   path exists while `EXPECT_MM_DEVICE` is set.

The contract's caveat applies unchanged: a hostname is not an immutable device
credential. Stable-ID replacement is detected within a process lifetime, but
pinning is not persisted across restarts.

### Lifecycle and failure

`runtime::run` installs SIGINT/SIGTERM handlers only in TSNET mode. Normal
shutdown, startup failure and cancellation all stop typing, close the HTTP
listener and proxy, stop worker tasks, terminate the child and remove
`owner.lock`. If the child exits unexpectedly at any point, including during
startup or while Mattermost is still connecting, the `dead` token ends the
process with exit 1 and `[tsnet] child tailscaled exited; terminating bridge`.
There is no unauthenticated fallback. If the process itself is SIGKILLed, the
lock is left in place on purpose: verify no `tailscaled --statedir=<dir>` is
still running before removing `owner.lock` and any `join-*` directory.

## Mechanism investigation

The contract fixes behavior, not mechanism. Two embedded Rust options exist on
crates.io. Both were inspected from the crate sources unpacked in the
repo-local registry cache (`.cargo-home/registry/src/`) and with `cargo info`.

**`tailscale` 0.7.1** (`cargo info`: "A work-in-progress Tailscale
implementation", repository `tailscale/tailscale-rs`, rust-version 1.92.0).
Pure Rust. Its README's "Unsupported" list includes **MagicDNS**, **HTTPS
Certificates**, **Tailscale Serve** and **Tailscale Funnel**. "Peer lookups
(addressing peers by hostname)" is listed under "Coming Soon".

- Client auth cannot be built on it. Clients reach
  `https://<MagicDNS name>:<port>/mcp`, which needs a tailnet certificate. The
  crate has no certificate provisioning and no Serve, only `tcp_listen` on the
  netstack.
- Service auth was not proven. `lib.rs` does export `peer_by_tailnet_ip` and
  `peer_by_name`, returning `ts_control::Node`. That crate's source was not in
  the cache, so this pass did not check whether it carries the WhoIs fields the
  contract uses (`StableID`, `Hostinfo.Hostname`, `Tags`, user login). With
  MagicDNS unsupported and hostname lookups only "coming soon", the HTTPS
  `MATTERMOST_URL` resolution rules could not be shown to hold. A preview crate
  that delivers neither half verifiably was not adopted.

**`tsnet` 0.1.0** (`cargo info`: "Compile Tailscale into your program and get an
entirely userspace IP address on a tailnet.", repository `badboy/libtailscale`).
A Rust wrapper over the libtailscale C API. Its `rust/build.rs` runs
`Command::new("go")` and links a static `libtailscale`; its README requires Go
1.20 or newer. The Go runtime is therefore compiled into this process.
docs.rs fails to build it (reported by the brief; not re-checked here).

- The C API (`tailscale.h`) has `new/start/up/close`, setters for dir, hostname,
  authkey, control URL, ephemeral and log fd, plus `dial`, `listen`, `accept`
  and `loopback`. It has **no WhoIs, certificate or Serve function**.
- `tailscale_loopback` serves the LocalAPI on a loopback HTTP port behind a
  generated credential. WhoIs and `/localapi/v0/cert` would probably be
  reachable through it, so this option is not ruled out in principle. It would
  still need the same LocalAPI client, a hand-built TLS listener and a dial
  path, on top of a Go toolchain at build time and a second runtime in-process.
  It was not built or tested in this pass.

**Child `tailscaled`** (chosen). It is the only one of the three known to
deliver the complete contract today, and it is the reference's own mechanism,
so the locked lifecycle text (flags, key file, reset rule, 35 s CLI timeout)
applies literally. Rust needed no new native dependency for it: `reqwest`'s
`unix_socket` for LocalAPI, a hand-written `ts-dial` upgrade over
`tokio::net::UnixStream`, `axum` for the backend, `nix` for SIGTERM and
`tempfile` for the key directory.

Trade-offs, stated plainly:

- **Runtime prerequisites.** Matching, supported `tailscale` and `tailscaled`
  binaries must be on `PATH`. The binary works without them only when TSNET is
  unset.
- **A second process to supervise.** The port owns its startup, signals and
  death detection. A crash of the bridge itself leaves the child to `kill_on_drop`
  or the supervisor; the lock stays for manual inspection.
- **Forwarded-address trust.** Go's embedded `tsnet` listener sees the peer
  address on the connection itself and has no Serve, loopback backend or
  `X-Forwarded-For` layer. The Rust port, like the TypeScript reference and the
  Roc port, trusts Serve's overwrite of `X-Forwarded-For`. See the next section.
- **Binary size.** Stripped release binary 9,366,600 → 12,361,296 bytes
  (+2,994,696, +32%), from `axum`, rmcp's Streamable HTTP server and the new
  code. The Go port's embedded tsnet went 12 MB → 36 MB, for comparison.
- **Unix only.** LocalAPI is a Unix socket and signal handling uses
  `tokio::signal::unix`; Windows named pipes are not supported.

## Forwarded-address trust boundary

Tailscale Serve overwrites `X-Forwarded-For` with its connection's source IP.
The backend accepts exactly one header holding one literal IPv4/IPv6 address,
not a chain or a hostname, and looks it up through **the same child node's**
WhoIs. It never trusts caller-supplied user or tag headers. A remote caller
cannot override the address that Serve supplies.

The backend binds 127.0.0.1 only, which stops remote clients from bypassing
Serve. **Loopback is not a security boundary against other local users or
processes.** A local process can forge the header, and same-user or root
processes can reach the LocalAPI socket and the state directory. Run the bridge
in a dedicated container or network namespace, or on a trusted host. Never
expose or forward the backend port through another proxy. Re-verify Serve's
header overwrite when upgrading Tailscale.

## Deployment sketch

Prerequisites:

- Matching, supported `tailscale`/`tailscaled` on `PATH`.
- MagicDNS and tailnet HTTPS certificates enabled; ACLs letting the intended
  callers reach the node's HTTPS port and, for service auth, letting this node
  reach Mattermost's HTTPS port.
- An ephemeral-device enrollment key held in deployment secret storage.
- A unique state directory per process, on a private volume.

```sh
export MATTERMOST_URL=https://mm-device.example.ts.net   # HTTPS, a tailnet peer
export MATTERMOST_BOT_TOKEN=<bot-token>
export MATTERMOST_CHANNEL_ID=<channel-id>
export MATTERMOST_TSNET_AUTHKEY=tskey-auth-PLACEHOLDER
export MATTERMOST_TSNET_LISTEN=:8443
export MATTERMOST_TSNET_ALLOW='tag:agents,device:workstation'
export MATTERMOST_TSNET_HOSTNAME=mattermost-mcp
export MATTERMOST_TSNET_EXPECT_MM_DEVICE=mm-device
./target/release/mattermost-mcp
```

The key, host and IDs above are placeholders. For client-only mode, omit
`EXPECT_MM_DEVICE`; for service-only mode, omit `LISTEN` and `ALLOW` (stdin EOF
then exits as in the default build).

Clients select Streamable HTTP and connect to
`https://<actual node DNS name>:8443/mcp` from an allowed device. Take the DNS
name from the tailnet admin view, because Tailscale may rename on collision.
Stop the process with SIGTERM or SIGINT so the child is terminated and the lock
released; a supervisor should kill the whole process group on a forced stop.

## Validation and limits

`CARGO_HOME="$PWD/.cargo-home" cargo test` runs 46 tests (13 client, 10
inbound, 4 server, 3 stdio, 16 tailscale). None needs a live tailnet or a real
key. The tailscale suite covers:

- **Config:** defaults, independent halves, empty/unknown/orphan/bad values,
  no key echo, `.env` values and process precedence.
- **Policy:** ALLOW grammar, WhoIs schema (missing ID/hostname, malformed
  tags), tagged nodes not matching user rules, netmap resolution and pinning.
- **LocalAPI:** a fake Unix-socket LocalAPI for WhoIs errors, timeout and the
  `ts-dial` upgrade (exact `Dial-*` headers; bytes after the `101` are kept).
- **HTTP layer:** per-request reauth, session binding to stable ID, `/mcp`
  only, `Origin` refused, 1 MiB body cap, DELETE, and an atomic 128-session cap
  under concurrent initializers.
- **Service auth:** a non-HTTPS URL, embedded credentials or a hostname
  mismatch fails `PinnedService::new`; a wrong CONNECT authority, a WhoIs error,
  or a replaced stable ID before or after the dial gets `403` instead of an
  established tunnel; HTTPS and WSS run through
  the CONNECT proxy with real TLS validation against an `rcgen` self-signed
  certificate.
- **Lifecycle:** fake `tailscale`/`tailscaled` executables check exact argv,
  the cleared environment, key mode 0600 and removal, the lock, the reset
  matrix (fresh vs existing state), CLI timeout kill, cancellation mid-join,
  and an end-to-end run of the real binary: notifications fan out to stdio and
  SSE, stdin EOF keeps serving, and SIGKILL of the child exits the bridge with
  status 1 without the key in stderr.
- **Default path:** byte-identical stdio output against a recorded baseline.

Not exercised: live enrollment, certificate issuance, ACL enforcement, real
Serve `X-Forwarded-For` overwrite, a real remote MCP client through Serve, real
`ts-dial` against `tailscaled`, and control-plane interoperability. The fake
LocalAPI and Serve traffic are plaintext loopback. A deployment still needs the
reference's smoke test: an allowed caller initializes, lists all five tools and
receives notifications; a disallowed device and a spoofed header cannot attach;
the expected-device check passes, and a changed expectation fails before
Mattermost credentials are sent; restart with saved state works; stopping the
process removes the child and listeners.

Identity is checked on each request, not continuously on an open SSE stream, so
revoking a device takes effect on its next request; closing sessions or
restarting may be needed. Key minting, refresh and enrollment retries are out
of scope.
