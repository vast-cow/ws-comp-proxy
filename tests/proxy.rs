use clap::Parser;
use codex_ws_proxy::{Config, serve};
use futures_util::SinkExt;
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, COOKIE, ORIGIN, SEC_WEBSOCKET_EXTENSIONS};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use yawc::close::CloseCode;
use yawc::{Frame, OpCode, Options, Role, WebSocket};

const WAIT: Duration = Duration::from_secs(5);
const DEFLATE: &str = "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n";
const ORIGIN_HEADER: &str = "Origin: https://ui.example\r\n";

async fn mock_upstream(check: fn(&HeaderMap) -> StatusCode) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |mut request: Request<Incoming>| async move {
                            assert!(!request.headers().contains_key(SEC_WEBSOCKET_EXTENSIONS));
                            assert!(!request.headers().contains_key("sec-websocket-protocol"));
                            assert!(
                                !request.headers().contains_key("x-codex-app-server-compression")
                            );
                            let status = check(request.headers());
                            if status != StatusCode::SWITCHING_PROTOCOLS {
                                let mut response = Response::default();
                                *response.status_mut() = status;
                                return Ok::<_, Infallible>(response);
                            }
                            let (response, upgrade) = WebSocket::upgrade_with_options(
                                &mut request,
                                Options::default()
                                    .without_compression()
                                    .with_limits(8 * 1024 * 1024, 8 * 1024 * 1024),
                            )
                            .unwrap();
                            tokio::spawn(async move {
                                let mut socket = upgrade.await.unwrap();
                                if socket.send(Frame::text("upstream ready")).await.is_err() {
                                    return;
                                }
                                while let Ok(frame) = socket.next_frame().await {
                                    match frame.opcode() {
                                        OpCode::Text | OpCode::Binary => {
                                            if socket.send(frame).await.is_err() {
                                                break;
                                            }
                                        }
                                        OpCode::Close => {
                                            let _ = socket.next_frame().await;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            });
                            Ok(response)
                        }),
                    )
                    .with_upgrades()
                    .await;
            });
        }
    });
    address
}

async fn start_proxy(upstream: SocketAddr, args: &[&str]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("ws://{upstream}");
    let config = Config::try_parse_from(
        ["codex-ws-proxy", "--upstream", &url, "--log-level", "off"]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .unwrap();
    tokio::spawn(serve(listener, config));
    address
}

async fn handshake(address: SocketAddr, headers: &str) -> (String, BufReader<TcpStream>) {
    timeout(WAIT, async {
        let mut stream = BufReader::new(TcpStream::connect(address).await.unwrap());
        stream
            .write_all(
                format!(
                    "GET /codex/ws HTTP/1.1\r\nHost: {address}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{headers}\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        loop {
            let mut line = String::new();
            assert!(stream.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            response.push_str(&line);
        }
        (response, stream)
    })
    .await
    .unwrap()
}

fn response_header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

type Browser = WebSocket<BufReader<TcpStream>>;

async fn browser(address: SocketAddr, extensions: bool, takeover: bool) -> Browser {
    let (response, stream) = handshake(address, if extensions { DEFLATE } else { "" }).await;
    assert!(response.starts_with("HTTP/1.1 101 "));
    assert_eq!(
        response_header(&response, "sec-websocket-accept"),
        Some("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
    );
    let negotiated = response_header(&response, "sec-websocket-extensions");
    assert_eq!(negotiated.is_some(), extensions);
    if let Some(negotiated) = negotiated {
        assert!(negotiated.starts_with("permessage-deflate"));
        assert_eq!(negotiated.contains("server_no_context_takeover"), !takeover);
        assert_eq!(negotiated.contains("client_no_context_takeover"), !takeover);
    }
    WebSocket::from_stream_with_extensions(
        stream,
        Role::Client,
        negotiated,
        Options::default()
            .with_balanced_compression()
            .with_limits(8 * 1024 * 1024, 8 * 1024 * 1024),
    )
    .unwrap()
}

async fn next(socket: &mut Browser) -> Frame {
    timeout(WAIT, socket.next_frame()).await.unwrap().unwrap()
}

async fn send(socket: &mut Browser, frame: Frame) {
    timeout(WAIT, socket.send(frame)).await.unwrap().unwrap();
}

fn accept(_: &HeaderMap) -> StatusCode {
    StatusCode::SWITCHING_PROTOCOLS
}

#[tokio::test]
async fn compressed_and_plain_connections_forward_ordered_messages_concurrently() {
    let upstream = mock_upstream(accept).await;
    let proxy = start_proxy(upstream, &["--context-takeover"]).await;
    let (mut compressed, mut plain) =
        tokio::join!(browser(proxy, true, true), browser(proxy, false, false));
    for socket in [&mut compressed, &mut plain] {
        assert_eq!(next(socket).await.as_str(), "upstream ready");
    }

    let large = "multibyte output 対話\n".repeat(65_536);
    send(&mut compressed, Frame::text(large.clone())).await;
    send(&mut plain, Frame::text("from plain")).await;
    send(&mut compressed, Frame::text("x")).await;
    send(&mut compressed, Frame::text(large.clone())).await;
    send(&mut plain, Frame::binary(vec![0, 255, 13])).await;

    for text in [large.as_str(), "x", large.as_str()] {
        let frame = next(&mut compressed).await;
        assert_eq!(frame.opcode(), OpCode::Text);
        assert_eq!(frame.as_str(), text);
    }
    assert_eq!(next(&mut plain).await.as_str(), "from plain");
    let frame = next(&mut plain).await;
    assert_eq!(frame.opcode(), OpCode::Binary);
    assert_eq!(frame.payload().as_ref(), &[0, 255, 13]);

    send(&mut plain, Frame::ping("alive")).await;
    let pong = next(&mut plain).await;
    assert_eq!(pong.opcode(), OpCode::Pong);
    assert_eq!(pong.payload().as_ref(), b"alive");
    send(&mut plain, Frame::close(CloseCode::Normal, "done")).await;
    let close = next(&mut plain).await;
    assert_eq!(close.close_code(), Some(CloseCode::Normal));
    assert_eq!(close.close_reason().unwrap(), Some("done"));
}

#[tokio::test]
async fn compression_threshold_and_text_fallback_are_visible_on_the_wire() {
    let proxy = start_proxy(mock_upstream(accept).await, &["--compression-threshold", "8"]).await;
    let headers = format!(
        "{DEFLATE}Sec-WebSocket-Protocol: codex-zstd-stream-v1, codex-json\r\nX-Codex-App-Server-Compression: zstd\r\n"
    );
    let (response, mut stream) = handshake(proxy, &headers).await;
    assert_eq!(
        response_header(&response, "sec-websocket-protocol"),
        Some("codex-json")
    );
    let negotiated = response_header(&response, "sec-websocket-extensions").unwrap();
    assert!(negotiated.contains("server_no_context_takeover"));
    assert!(negotiated.contains("client_no_context_takeover"));

    timeout(WAIT, async {
        assert_eq!(stream.read_u8().await.unwrap(), 0xc1);
        let len = stream.read_u8().await.unwrap();
        assert!(len < 126);
        let mut payload = vec![0; len.into()];
        stream.read_exact(&mut payload).await.unwrap();
        stream
            .write_all(&[0x81, 0x81, 0, 0, 0, 0, b'x'])
            .await
            .unwrap();
        let mut frame = [0; 3];
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, [0x81, 1, b'x']);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn message_limit_applies_after_inflation_and_across_fragments() {
    let proxy = start_proxy(mock_upstream(accept).await, &["--max-message-size", "1024"]).await;
    let mut socket = browser(proxy, true, false).await;
    assert_eq!(next(&mut socket).await.as_str(), "upstream ready");
    let data = vec![b'a'; 1024];
    send(&mut socket, Frame::binary(data.clone())).await;
    assert_eq!(next(&mut socket).await.payload().as_ref(), data.as_slice());
    send(&mut socket, Frame::binary(vec![b'a'; 1025])).await;
    assert_eq!(next(&mut socket).await.close_code(), Some(CloseCode::Size));

    let mut plain = browser(proxy, false, false).await;
    assert_eq!(next(&mut plain).await.as_str(), "upstream ready");
    send(&mut plain, Frame::text("a".repeat(512)).with_fin(false)).await;
    send(&mut plain, Frame::continuation("b".repeat(513))).await;
    assert_eq!(next(&mut plain).await.close_code(), Some(CloseCode::Size));
}

#[tokio::test]
async fn preserves_upstream_authentication_and_requires_exact_origins_before_stripping() {
    let upstream = mock_upstream(|headers| {
        if headers.contains_key(ORIGIN) {
            return StatusCode::FORBIDDEN;
        }
        if headers
            .get(AUTHORIZATION)
            .is_some_and(|value| value == "Bearer test")
            && headers.get(COOKIE).is_some_and(|value| value == "session=test")
        {
            StatusCode::SWITCHING_PROTOCOLS
        } else {
            StatusCode::UNAUTHORIZED
        }
    })
    .await;
    let proxy = start_proxy(upstream, &[]).await;
    let credentials = "Authorization: Bearer test\r\nCookie: session=test\r\n";
    let trusted = format!("{ORIGIN_HEADER}{credentials}");
    assert!(handshake(proxy, &trusted).await.0.starts_with("HTTP/1.1 403 "));

    let proxy = start_proxy(
        upstream,
        &["--allow-origin", "https://ui.example", "--strip-origin"],
    )
    .await;
    assert!(handshake(proxy, &trusted).await.0.starts_with("HTTP/1.1 101 "));
    assert!(handshake(proxy, credentials).await.0.starts_with("HTTP/1.1 403 "));
    assert!(handshake(proxy, ORIGIN_HEADER).await.0.starts_with("HTTP/1.1 401 "));
    let duplicate = format!("{trusted}Origin: https://attacker.example\r\n");
    assert!(handshake(proxy, &duplicate).await.0.starts_with("HTTP/1.1 403 "));
}

#[tokio::test]
async fn unreachable_upstream_does_not_complete_downstream_upgrade() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    drop(upstream);
    let proxy = start_proxy(address, &[]).await;
    assert!(handshake(proxy, "").await.0.starts_with("HTTP/1.1 502 "));
}

#[tokio::test]
async fn falls_back_without_deflate_and_can_disable_it_explicitly() {
    let upstream = mock_upstream(accept).await;
    let proxy = start_proxy(upstream, &[]).await;
    let offer = "Sec-WebSocket-Extensions: permessage-deflate; server_max_window_bits=8\r\n";
    let (response, _) = handshake(proxy, offer).await;
    assert!(response.starts_with("HTTP/1.1 101 "));
    assert_eq!(response_header(&response, "sec-websocket-extensions"), None);

    let proxy = start_proxy(upstream, &["--compression-level", "0"]).await;
    let (response, _) = handshake(proxy, DEFLATE).await;
    assert!(response.starts_with("HTTP/1.1 101 "));
    assert_eq!(response_header(&response, "sec-websocket-extensions"), None);
}

#[tokio::test]
async fn invalid_text_gets_a_websocket_close() {
    let proxy = start_proxy(mock_upstream(accept).await, &[]).await;
    let mut socket = browser(proxy, true, false).await;
    assert_eq!(next(&mut socket).await.as_str(), "upstream ready");

    send(&mut socket, Frame::text(vec![0xff])).await;
    let close = next(&mut socket).await;
    assert_eq!(close.opcode(), OpCode::Close);
    assert_eq!(close.close_code(), Some(CloseCode::Invalid));
}
