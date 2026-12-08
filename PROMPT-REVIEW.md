You are doing a review-and-cleanup pass on a completed Rust port of janus's mattermost-channel MCP server, in this repo (/home/nullvariable/projects/mattermost-mcp-rust). The port was built by another agent (Codex); your job is to review it and clean it up, NOT to rewrite it.

Context:
- The full brief is docs/PORTING.md — the spec this port implements (14 required behaviors, env contract, out-of-scope list).
- The reference TypeScript implementation is at /home/nullvariable/projects/janus-public/mattermost-channel/ (READ-ONLY: never modify anything outside this repo).
- The previous builder's engineering log is PORT-NOTES.md — read it first; it documents deliberate contract decisions where the brief differs from the TypeScript source (post returns "sent", search always prefixes match count, cross-process dedupe on the notification path, typing cancels on every write-tool invocation). Those are intentional; do not "fix" them back to match the TypeScript source.
- PORT-NOTES also documents a known design choice: a single websocket supervisor task owns the socket, backoff, and delivered-ID cache (replacing the reference's per-socket `lost` flag with task ownership), a bounded 512-event channel feeds a serial inbound pipeline, and an unbounded held-live vector exists during backfill (documented throughput limit, not a bug).

Your review priorities, in order:

1. Correctness against the 14 behaviors in docs/PORTING.md. Read src/*.rs against the brief, behavior by behavior. Flag or fix any place where the port's actual behavior diverges from the brief (not from the TypeScript source — the brief wins).
2. Concurrency/panic safety: the supervisor loop, the disk-claim path (fail-open on unexpected errors), the typing task (5-min deadline, abort on write tools), lock/rename last-seen writes. Look for panics reachable from malformed remote input (Mattermost frames are untrusted), unwraps on fallible paths, and unbounded blocking in async context.
3. Security posture: no token/URL leakage in error messages or logs, bearer handling, no ambient proxy pickup, safe path construction for claim files.
4. Rust idioms: this is a cleanup pass — remove dead code, simplify awkward constructs, improve names where they genuinely mislead, apply clippy suggestions beyond the default set if trivial. Do NOT restructure the architecture, swap dependencies, or rewrite modules wholesale. The port works and is tested; your changes should be surgical.
5. Tests: keep all 28 green. If you find a real behavior bug, add the failing test first, then fix it. Do not delete or weaken existing tests to make fixes easier.

Ground rules:
- Work only in this repo. ~/projects/janus-public and everything else is read-only.
- No real tokens, URLs, or hosts anywhere — placeholder examples only.
- Commit as you go on main, with meaningful review-pass messages.
- Verify yourself: export CARGO_HOME="$PWD/.cargo-home" (the repo-local cargo cache) and run cargo build, cargo clippy --all-targets -- -D warnings, cargo test — all must pass before you finish. Also run cargo fmt --all --check.
- If PORT-NOTES.md claims something the code doesn't do, fix the claim in PORT-NOTES.md, not just the code.
- If your review finds the port solid, say so and commit only what you actually changed. A no-change pass with a written verdict is a valid outcome; do not invent changes to justify the pass.

Finish by printing: your verdict on each of the 14 behaviors (brief-conformant yes/no with file:line evidence), the bugs you fixed (if any), the cleanups you made, and final test/clippy output. Append a short "Review pass" section to PORT-NOTES.md recording what you checked and changed.
