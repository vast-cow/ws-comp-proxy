# Codex WebSocket Compression Proxy

A standalone Rust executable that adds RFC 7692 `permessage-deflate` between a browser running [codex-webui-v2](https://github.com/vast-cow/codex-webui-v2) and the Codex App Server. Each browser connection gets its own uncompressed upstream WebSocket. No source code changes to either application are required.

## Install

Download an archive for your platform from [GitHub Releases](https://github.com/vast-cow/ws-comp-proxy/releases). Verify it against the release's `SHA256SUMS`, then extract the executable and place it on your PATH.

| Platform | Architectures | Archive |
| --- | --- | --- |
| Linux (static musl) | x86-64, ARM64 | `.tar.gz` |
| macOS | x86-64, ARM64 | `.tar.gz` |
| Windows | x86-64, ARM64 | `.zip` |

To build from source using stable Rust, run `cargo build --release`. The executable is under `target/release/`. It requires no external runtime.

## Run

```sh
codex app-server --listen ws://127.0.0.1:4500
codex-ws-proxy --listen 127.0.0.1:4501 --upstream ws://127.0.0.1:4500
```

For browser connections, follow the [deployment guide](docs/deployment.md) to configure Origin validation and connect the WebUI via Nginx or Tailscale Serve. Run `codex-ws-proxy --help` for all options. See [settings and security](docs/deployment.md#settings-and-security) for defaults and trade-offs and [releasing](docs/releasing.md) for the versioning and publication process.
