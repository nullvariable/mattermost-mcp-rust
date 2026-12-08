# Brief: optional Tailscale identity authentication (Rust port)

Add the optional Tailscale identity feature to the Rust port of janus's
`mattermost-channel` MCP server. The **locked contract** is
`/home/nullvariable/projects/janus-public/docs/tailscale-auth.md` (READ-ONLY) —
the env-var surface, defaults, semantics, fail-fast rules and allow rules are
defined there. Read it completely; quote it in your docs, never fork it.

Also read (READ-ONLY) the reference implementation and its tests on the
`tsnet-auth-2026-12-02` branch of `janus-public/mattermost-channel/`:
`tailscale-auth.ts`, `tailscale-runtime.ts`, `tailscale-auth.test.ts`,
`tailscale-runtime.test.ts`, `tailscale-default.test.ts`. And for prior port
art: `/home/nullvariable/projects/mattermost-mcp-go/docs/tailscale-auth.md`
(embedded-tsnet mechanism; same contract) and
`/home/nullvariable/projects/mattermost-mcp-roc/docs/tailscale-auth.md`
(child-tailscaled mechanism; documented its honest limit).

## What the feature is

Two independent switches, both requiring `MATTERMOST_TSNET_AUTHKEY`:

1. **Client auth** — `MATTERMOST_TSNET_LISTEN=:<port>` + `MATTERMOST_TSNET_ALLOW`:
   expose the same five MCP tools and instructions at
   `https://<node DNS name>:<port>/mcp` over Streamable HTTP (+ SSE
   notifications). Tailnet identity authorizes remote clients; every request is
   re-authenticated by WhoIs against the allow rules. Stdio stays available.
2. **Service auth** — `MATTERMOST_TSNET_EXPECT_MM_DEVICE=<hostname>`: verify the
   Mattermost peer's tailnet identity before sending the bot token, pin its
   stable ID + IP for the process lifetime, and dial Mattermost through the
   tailnet (never the public internet).

With **no `MATTERMOST_TSNET_*` variable set**, nothing in this feature runs: no
child process, no LocalAPI call, no listener. The stdio `initialize` +
`tools/list` output and all behavior stay byte-identical to the current build.

## Mechanism — investigate, then decide (evidence required)

The contract fixes behavior, not mechanism. Record in PORT-NOTES what you
investigated and why you chose what you chose. Known starting points:

- **`tailscale` crate 0.7.1** (official `tailscale/tailscale-rs`, preview).
  Pure Rust, MSRV 1.92 (toolchain here is 1.95). Its README's status list
  marks **MagicDNS, HTTPS certificates, Tailscale Serve, and peer identity
  lookups unsupported** — verify against the docs/source whether WhoIs exists;
  if it cannot deliver either half of the contract, document that with
  evidence. Do not adopt it "to be close" — the contract is the bar.
- **`tsnet` crate 0.1.0** (wraps `libtailscale`, C FFI over the Go runtime).
  Requires a Go toolchain at build time and embeds a Go runtime in the
  process; docs.rs currently fails to build it. Investigate: does it build
  here, and does it expose WhoIs/Listen/Dial? If you adopt it, measure the
  binary-size cost honestly (the Go port's binary went 12 MB → 36 MB when
  tsnet was compiled in).
- **Child `tailscaled` + `tailscale` CLI + LocalAPI over a Unix socket** —
  the reference mechanism (`tailscale --tun=userspace-networking ...`,
  `serve reset`/`up`/`serve --bg`, WhoIs and `ts-dial` via the unix-socket
  LocalAPI). This is the guaranteed path to the full contract: Rust has
  everything the reference uses (tokio UnixSocket, hyper over a Unix connector,
  a CONNECT proxy for the ts-dial upgrade).

**Default recommendation: the child-tailscaled mechanism.** It is the only one
of the three known to deliver the complete contract including service auth
today. If investigation shows an embedded option also delivers the complete
contract, you may choose it — but say so explicitly with the evidence and the
costs (build requirements, binary size, runtime entanglement), and only if it
does not regress anything.

## Contract requirements to implement (same semantics as the locked doc)

Environment (all values trimmed; unset ≠ empty; unknown `MATTERMOST_TSNET_*`
names and a nonempty config enabling neither half fail startup; diagnostics
never echo the auth key):

| variable | default | meaning |
|---|---|---|
| `MATTERMOST_TSNET_AUTHKEY` | unset | required for either half; must start with `tskey-` |
| `MATTERMOST_TSNET_LISTEN` | unset | `:<port>` 1–65535 decimal only; enables inbound HTTPS MCP |
| `MATTERMOST_TSNET_ALLOW` | unset | required with LISTEN, invalid without; comma-separated OR rules |
| `MATTERMOST_TSNET_HOSTNAME` | `mattermost-mcp-<first 8 chars of MATTERMOST_CHANNEL_ID>` | node hostname |
| `MATTERMOST_TSNET_STATE_DIR` | `<effective MATTERMOST_STATE_DIR>/tsnet` | private persistent node state |
| `MATTERMOST_TSNET_EXPECT_MM_DEVICE` | unset | device hostname check for the Mattermost peer |
| `MATTERMOST_TSNET_CONTROL_URL` | unset | optional control-plane URL for `up --login-server` |

ALLOW grammar: `user:<login>` (exact, case-sensitive, untagged nodes only),
`tag:<tag>` (whole rule is the tag; `tag:tag:x` invalid), `device:<hostname>`
(case-insensitive, one terminal dot ignored), `*` (any identified device).
Empty entries including trailing commas, and any other syntax, fail startup.

Identity rules that must hold:
- WhoIs must return nonempty `Node.StableID` + hostname; malformed/missing
  identity, error, timeout or unknown address **deny and log — even for `*`**.
- Sessions bound to the stable node ID; a session ID alone grants nothing.
- Every HTTP request re-authenticated before reaching MCP.
- Browser `Origin` headers refused; only `/mcp` exposed.
- Forwarded user/tag headers never trusted; identity comes from WhoIs of the
  connection's source address as supplied by Serve's forwarded-address
  overwrite. Document the trust boundary honestly (loopback is not a security
  boundary against other local processes — same text as the reference).
- Service auth: HTTPS `MATTERMOST_URL` without embedded credentials; resolve
  exactly one tailnet peer (IP, full MagicDNS name, or unambiguous short
  name); pin stable ID + IP at startup; WhoIs before and after each new dial;
  REST redirects rejected; no direct-network fallback.
- Limits as in the reference: 1 MiB request body cap, 128 concurrent sessions.

Lifecycle (child mechanism): state dir created/chmod 0700, exclusive
`owner.lock`, exact child flags from the reference doc, auth key written 0600
in a private temp subdir and deleted after `up` (including failure), CLI
operations killed after 35 s, `serve reset` before join (tolerated only when
`tailscaled.state` was absent pre-launch; fatal otherwise), normal shutdown
closes sessions/listener/child and releases the lock, unexpected child exit
terminates the bridge (no unauthenticated fallback), sanitized diagnostics
(child output suppressed).

## Tests (no live tailnet)

Mirror the intent of the reference suites. Prior art for fakes: the TS
`tailscale-runtime.test.ts` uses fake `tailscale`/`tailscaled` executables and
a fake LocalAPI; Roc's `tests/` has a fake Unix LocalAPI. Your suite should
cover at minimum:

1. Config validation: unset/empty/unknown-name/trailing-comma failures, ALLOW
   grammar, defaults, LISTEN syntax, CONTROL_URL validation, no key echo.
2. Fake LocalAPI WhoIs: allow by user/tag/device/`*`; deny on error, timeout,
   malformed JSON, missing StableID or hostname, malformed tags; tagged nodes
   cannot match user rules.
3. HTTP layer: Origin refused, non-`/mcp` refused, per-request reauth,
   session binding to stable ID, 1 MiB cap, 128-session cap behavior.
4. Service auth: expected-device match pins IP+ID; mismatch fails before any
   Mattermost credential is sent; WhoIs failure at dial time refuses.
5. Child lifecycle with fake executables: exact argv, key-file mode 0600 and
   removal, reset-tolerance matrix (fresh vs pre-existing state), timeouts,
   shutdown kills child.
6. Default path: with no TSNET env, no child spawns, no listener, and all 30
   existing tests pass unchanged.

## Deliverables

- Working implementation, committed to `main` with meaningful messages (do NOT push).
- `docs/tailscale-auth.md` in this repo: the Rust mechanism, a contract
  summary that points at the locked doc, deployment sketch (placeholder key
  only), and validation limits — model the Go and Roc docs' shape.
- `PORT-NOTES.md` addendum: what the mechanism investigation found (crates,
  versions, build results, WhoIs availability, binary-size deltas), every wall
  and workaround, honest gaps. If service auth ends up rejected rather than
  implemented, that is the Roc precedent — but only after real evidence that
  the mechanism cannot do it.
- `cargo build`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt
  --all --check` clean; `cargo test` green (existing 30 + new); verify with
  `CARGO_HOME="$PWD/.cargo-home"`.
- No real keys/hosts — `tskey-auth-PLACEHOLDER` fixtures only.

## Definition of done

When done, print: test results (real output), which mechanism you chose and
why in two sentences, what is stubbed or rejected and why, and the honest gaps.
