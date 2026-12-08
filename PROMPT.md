You are implementing the Rust port of janus's mattermost-channel MCP server, in this repo (/home/nullvariable/projects/mattermost-mcp-rust). Your full brief is docs/PORTING.md — read it completely before writing any code, then read the reference TypeScript implementation under /home/nullvariable/projects/janus-public/mattermost-channel/ (READ-ONLY: never modify anything outside this repo).

The MCP contract, the 14 required behaviors, the env-var surface, the test requirements, and the required deliverables (README.md, PORT-NOTES.md, passing tests) are all specified in the brief. Follow it.

Ground rules:
- Work only in this repo. ~/projects/janus-public and everything else is read-only.
- No real tokens, URLs, or hosts anywhere — placeholder examples only.
- Commit as you go, with meaningful messages, directly on main.
- Run `cargo build`, `cargo clippy`, and `cargo test` yourself and report real output, not intentions.
- Use the official MCP Rust SDK (`rmcp` crate from modelcontextprotocol/rust-sdk) — verify the current crate name/version on crates.io yourself. SDK friction is a finding for PORT-NOTES.md, not a blocker to hide.
- Use `tokio` for async, `reqwest` for HTTP, `tokio-tungstenite` for websocket, `serde`/`serde_json` for JSON, `tracing` for logging.
- Rust 1.95 is installed (`rustc`, `cargo`).

Plan first, then build, then test, then write the docs, then commit. Finish with a printed summary: test results, what passed, what's stubbed, what's missing, honest gaps.
