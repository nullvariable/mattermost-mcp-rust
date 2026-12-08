# Mattermost MCP Rust

A stdio MCP server bridging one Mattermost channel to an agent, ported from
janus's TypeScript `mattermost-channel` to Rust.

**Status: initial build in progress.**

## Build and test

```sh
cargo build
cargo clippy
cargo test
cargo build --release
```

## Configuration

See [docs/PORTING.md](docs/PORTING.md) for the full specification.

MIT licensed.
