# Deployment

The proxy terminates the browser's WebSocket and opens a separate, uncompressed WebSocket to the configured App Server URL. It forwards complete text and binary messages in order without inspecting JSON-RPC. WebSocket Ping and Pong are handled on each connection. A Close initiates closing on the other connection with the original code and reason. The proxy accepts HTTP/1.1 upgrades on its listen socket, so an HTTPS site should use a TLS-terminating reverse proxy and a `wss://` browser URL.

## Connect codex-webui-v2

Start the App Server and the proxy as shown in the [README](../README.md). Open **Connection Settings**, enter the WebSocket endpoint in **WebSocket URL**, and select **Save and Connect**. For a same-origin deployment at `/codex/ws`, the default WebUI URL can also be used. You can clear **Use zstd compression when available** to request text explicitly. The proxy also selects `codex-json` when the WebUI offers it alongside zstd. A client that offers only other subprotocols must connect in text mode. Native browser DEFLATE still works with the zstd checkbox cleared. No source code changes to the WebUI or the App Server are required.

In the browser's Network panel, look for HTTP 101 and `Sec-WebSocket-Extensions: permessage-deflate` in the WebSocket response. A client without a compatible extension offer can connect uncompressed.

The native Codex WebSocket listener rejects a request containing an Origin header. Use either the existing authenticated reverse proxy's exact Origin check and removal, or configure those two operations on this proxy:

```sh
codex-ws-proxy --allow-origin https://ui.example.com --strip-origin
```

With `--allow-origin`, missing, duplicate, or unlisted Origins are rejected. Keep the existing authentication layer in place. An Origin allowlist controls browser access and does not authenticate non-browser clients. [Codex WebSocket transport](https://github.com/openai/codex/blob/main/codex-rs/app-server-transport/src/transport/websocket.rs) · [WebUI deployment](https://github.com/vast-cow/codex-webui-v2/blob/main/docs/deployment.md)

## Nginx

Install this location inside your existing TLS-enabled `server` block. Keep the existing authentication and access rules. This example uses HTTP Basic at Nginx and delegates exact Origin validation to the proxy, started with the flags above. Use a trusted WebUI Origin and replace the sample hostname and password file. If the existing Nginx location already enforces and removes Origin, retain those directives and run the proxy without `--allow-origin` and `--strip-origin`.

```nginx
location = /codex/ws {
    auth_basic "Codex WebUI";
    auth_basic_user_file /etc/nginx/codex-webui.htpasswd;

    proxy_pass http://127.0.0.1:4501;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Origin $http_origin;
    proxy_read_timeout 3600s;

    # HTTP Basic terminates here. Use the existing upstream credential policy.
    proxy_set_header Authorization "";
    proxy_set_header Cookie "";
}
```

If adapting the WebUI's example Nginx configuration, remove its zstd-specific header injection and response subprotocol override on this location. Let Nginx pass the WebSocket extension and subprotocol headers through. For an App Server that authenticates upstream with a bearer token, retain the appropriate protected credential forwarding configured at the gateway.

## Tailscale Serve

Expose the existing authenticated loopback Nginx listener, which can serve both the WebUI and `/codex/ws`. The example assumes that listener is on port 5901. Configure the proxy's allowlist for the actual HTTPS WebUI Origin, such as `https://host.tailnet.ts.net`, when delegating the Origin check to the proxy.

```sh
tailscale serve status
tailscale serve --bg http://127.0.0.1:5901
```

Connect the WebUI to `wss://host.tailnet.ts.net/codex/ws`. Tailnet access controls restrict connections to the host. The gateway's authentication and Origin policy apply to WebSocket upgrades. [Tailscale Serve CLI](https://tailscale.com/docs/reference/tailscale-cli/serve)

## Settings and security

| Option | Default | Purpose |
| --- | --- | --- |
| `--listen` | `127.0.0.1:4501` | HTTP/1.1 listen address |
| `--upstream` | `ws://127.0.0.1:4500` | Fixed `ws://` or `wss://` URL, including path and optional query |
| `--compression-level` | `3` | DEFLATE level 1–9. Use 0 to disable extension negotiation. |
| `--compression-threshold` | `256` | Minimum bytes the proxy compresses when sending to the browser |
| `--context-takeover` | Off | Allow compression state to carry over between downstream messages |
| `--max-message-size` | `67108864` | Limit incoming frame payloads and decoded, reassembled messages on both hops. Range 128 bytes to 256 MiB. |
| `--max-connections` | `256` | Limit active client connections, including handshakes |
| `--allow-origin` | Unset | Require an exact serialized HTTP(S) Origin. Repeat for multiple values. |
| `--strip-origin` | Off | Strip a locally validated Origin for upstream compatibility |
| `--log-level` | `info` | Set diagnostic severity to `off`, `error`, `warn`, `info`, or `debug` |

Lower compression levels typically use less CPU. The threshold saves CPU on small replies and applies only to proxy-to-browser traffic. DEFLATE decoding is limited during inflation, and socket backpressure limits writes to one in-flight message per direction. Tune the connection and message limits together for the host's memory budget. Aggregate memory can grow with the number of simultaneous large messages. A single compressed frame whose wire payload exceeds the configured cap is rejected even if the decoded message would have fit.

Context takeover can improve the compression ratio of repetitive streams. It also creates a cross-message length side channel when an attacker can influence messages and observe compressed sizes. Keeping it off removes dictionary reuse across messages. Compression within a single message can still reveal length information when attacker-controlled data and secrets share that message. Use level 0 when compression is unsuitable for the connection's threat model.

Keep the proxy and App Server on loopback when using a local reverse proxy. The proxy forwards Origin unchanged by default and forwards Authorization and Cookie to the fixed upstream. Upstream authentication still runs before the browser upgrade. The proxy relays upstream 401 and 403 status codes with an empty response. Perform browser authentication challenges at the public gateway when they are required. For a remote upstream, use `wss://` with a publicly trusted certificate and preserve its native authentication. The proxy does not log frame contents, credentials, request headers, or upstream URLs.
