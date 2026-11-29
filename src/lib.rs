mod relay;

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use clap::{Parser, ValueEnum, value_parser};
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout};
use url::Url;
use yawc::{CompressionLevel, Options, WebSocket, WebSocketError};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_MESSAGE_SIZE: u32 = 256 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, PartialOrd, ValueEnum)]
enum LogLevel {
    Off,
    Error,
    Warn,
    Info,
    Debug,
}

/// Add WebSocket permessage-deflate to a Codex App Server connection.
#[derive(Clone, Parser)]
#[command(version = env!("CODEX_WS_PROXY_VERSION"))]
pub struct Config {
    /// HTTP/1.1 WebSocket listen address.
    #[arg(long, default_value = "127.0.0.1:4501")]
    pub listen: SocketAddr,

    /// Fixed ws:// or wss:// App Server URL.
    #[arg(long, default_value = "ws://127.0.0.1:4500", value_parser = parse_upstream)]
    upstream: Url,

    /// Downstream DEFLATE level. Zero disables negotiation.
    #[arg(long, default_value_t = 3, value_parser = value_parser!(u32).range(0..=9))]
    compression_level: u32,

    /// Minimum message size in bytes to compress when sending to the browser.
    #[arg(long, default_value_t = 256)]
    compression_threshold: usize,

    /// Allow negotiated compression dictionaries to persist across messages.
    #[arg(long)]
    context_takeover: bool,

    /// Maximum incoming frame and decoded message size, in bytes, on either connection.
    #[arg(
        long,
        default_value_t = 64 * 1024 * 1024,
        value_parser = value_parser!(u32).range(128..=i64::from(MAX_MESSAGE_SIZE))
    )]
    max_message_size: u32,

    /// Maximum number of concurrent client connections, including handshakes.
    #[arg(long, default_value_t = 256, value_parser = value_parser!(u32).range(1..=65_535))]
    max_connections: u32,

    /// Require an exact browser Origin match. Repeat for additional allowed origins.
    #[arg(long, value_parser = parse_origin)]
    allow_origin: Vec<HeaderValue>,

    /// Remove Origin upstream after exact local validation, for native Codex listeners.
    #[arg(long, requires = "allow_origin")]
    strip_origin: bool,

    /// Minimum severity for diagnostics on stderr.
    #[arg(long, value_enum, default_value = "info")]
    log_level: LogLevel,
}

fn parse_upstream(input: &str) -> Result<Url, &'static str> {
    let url = Url::parse(input).map_err(|_| "expected an absolute WebSocket URL")?;
    if !matches!(url.scheme(), "ws" | "wss")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("expected a ws:// or wss:// URL without userinfo or a fragment");
    }
    Ok(url)
}

fn parse_origin(input: &str) -> Result<HeaderValue, &'static str> {
    let url = Url::parse(input).map_err(|_| "expected a browser HTTP(S) Origin")?;
    if !matches!(url.scheme(), "http" | "https") || url.origin().ascii_serialization() != input {
        return Err("use a serialized HTTP(S) Origin without a path or trailing slash");
    }
    HeaderValue::from_str(input).map_err(|_| "invalid Origin")
}

impl Config {
    fn log(&self, level: LogLevel, message: &str) {
        if level <= self.log_level {
            eprintln!("{message}");
        }
    }

    fn options(&self) -> Options {
        // yawc treats both limits as exclusive.
        let limit = self.max_message_size as usize + 1;
        Options::default()
            .without_compression()
            .with_limits(limit, limit)
            .with_no_delay()
            .with_utf8()
    }

    fn downstream_options(&self) -> Options {
        let options = self.options();
        if self.compression_level == 0 {
            return options;
        }
        let options = options
            .with_compression_level(CompressionLevel::new(self.compression_level))
            .with_compression_threshold(self.compression_threshold);
        if self.context_takeover {
            options
        } else {
            options
                .server_no_context_takeover()
                .client_no_context_takeover()
        }
    }
}

/// Serve upgrades on an already-bound TCP listener.
pub async fn serve(listener: TcpListener, config: Config) {
    config.log(LogLevel::Info, &format!("listening on {}", config.listen));
    let connections = Arc::new(Semaphore::new(config.max_connections as usize));
    let config = Arc::new(config);
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            config.log(LogLevel::Error, "could not accept a connection");
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let config = config.clone();
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let service_config = config.clone();
            let permit = Arc::new(permit);
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HANDSHAKE_TIMEOUT)
                .max_buf_size(16 * 1024)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |request| {
                        upgrade(request, service_config.clone(), permit.clone())
                    }),
                )
                .with_upgrades();
            if connection.await.is_err() {
                config.log(LogLevel::Debug, "downstream HTTP connection failed");
            }
        });
    }
}

async fn upgrade(
    mut request: Request<Incoming>,
    config: Arc<Config>,
    permit: Arc<OwnedSemaphorePermit>,
) -> Result<Response<Empty<Bytes>>, Infallible> {
    let headers = request.headers();
    if request.method() != Method::GET
        || request.version() != Version::HTTP_11
        || !has_token(headers, header::CONNECTION, "upgrade")
        || !has_token(headers, header::UPGRADE, "websocket")
        || single_header(headers, header::SEC_WEBSOCKET_KEY).is_none_or(|key| {
            let mut decoded = [0; 18];
            !matches!(STANDARD.decode_slice(key.as_bytes(), &mut decoded), Ok(16))
        })
        || single_header(headers, header::SEC_WEBSOCKET_VERSION)
            .is_none_or(|version| version != "13")
        || headers.contains_key(header::TRANSFER_ENCODING)
        || headers
            .get(header::CONTENT_LENGTH)
            .is_some_and(|len| len != "0")
    {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    }

    if !config.allow_origin.is_empty()
        && single_header(headers, header::ORIGIN)
            .is_none_or(|origin| !config.allow_origin.contains(origin))
    {
        config.log(LogLevel::Debug, "downstream Origin rejected");
        return Ok(empty_response(StatusCode::FORBIDDEN));
    }

    // The WebUI can offer zstd and codex-json together. Select its text fallback.
    let text_protocol = header_tokens(headers, header::SEC_WEBSOCKET_PROTOCOL)
        .any(|protocol| protocol == "codex-json");
    if headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL) && !text_protocol {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    }

    let mut upstream_request = Request::builder();
    for name in [header::AUTHORIZATION, header::COOKIE, header::ORIGIN] {
        if name == header::ORIGIN && config.strip_origin {
            continue;
        }
        for value in headers.get_all(&name) {
            upstream_request = upstream_request.header(&name, value);
        }
    }

    // yawc expects a single compatible offer rather than a list of alternatives.
    let extension = header_tokens(headers, header::SEC_WEBSOCKET_EXTENSIONS)
        .find(|offer| supported_deflate_offer(offer))
        .and_then(|offer| HeaderValue::from_str(offer).ok());
    request.headers_mut().remove(header::SEC_WEBSOCKET_EXTENSIONS);
    if let Some(extension) = extension {
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_EXTENSIONS, extension);
    }

    let Ok((mut response, downstream)) =
        WebSocket::upgrade_with_options(&mut request, config.downstream_options())
    else {
        return Ok(empty_response(StatusCode::BAD_REQUEST));
    };
    let upstream = WebSocket::connect(config.upstream.clone())
        .with_request(upstream_request)
        .with_options(config.options());

    let upstream = match timeout(HANDSHAKE_TIMEOUT, upstream).await {
        Ok(Ok(socket)) => socket,
        Ok(Err(WebSocketError::InvalidStatusCode(401))) => {
            return Ok(empty_response(StatusCode::UNAUTHORIZED));
        }
        Ok(Err(WebSocketError::InvalidStatusCode(403))) => {
            return Ok(empty_response(StatusCode::FORBIDDEN));
        }
        Ok(Err(_)) => {
            config.log(LogLevel::Warn, "upstream WebSocket handshake failed");
            return Ok(empty_response(StatusCode::BAD_GATEWAY));
        }
        Err(_) => {
            config.log(LogLevel::Warn, "upstream WebSocket handshake timed out");
            return Ok(empty_response(StatusCode::GATEWAY_TIMEOUT));
        }
    };

    if text_protocol {
        response.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("codex-json"),
        );
    }
    tokio::spawn(async move {
        let _permit = permit;
        if let Ok(Ok(downstream)) = timeout(HANDSHAKE_TIMEOUT, downstream).await {
            config.log(LogLevel::Debug, "WebSocket relay opened");
            relay::run(downstream, upstream).await;
            config.log(LogLevel::Debug, "WebSocket relay ended");
        }
    });
    Ok(response)
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn has_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    header_tokens(headers, name).any(|entry| entry.eq_ignore_ascii_case(token))
}

fn header_tokens(headers: &HeaderMap, name: HeaderName) -> impl Iterator<Item = &str> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
}

fn supported_deflate_offer(offer: &str) -> bool {
    const WINDOWS: [&str; 7] = ["9", "10", "11", "12", "13", "14", "15"];
    let mut parts = offer.split(';').map(str::trim);
    if parts.next() != Some("permessage-deflate") {
        return false;
    }
    let mut seen = 0;
    for part in parts {
        let (name, value) = match part.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.trim())),
            None => (part, None),
        };
        let flag = match name {
            "server_no_context_takeover" if value.is_none() => 1,
            "client_no_context_takeover" if value.is_none() => 2,
            "server_max_window_bits" if value.is_some_and(|bits| WINDOWS.contains(&bits)) => 4,
            "client_max_window_bits" if value.is_none_or(|bits| WINDOWS.contains(&bits)) => 8,
            _ => return false,
        };
        if seen & flag != 0 {
            return false;
        }
        seen |= flag;
    }
    true
}

fn empty_response(status: StatusCode) -> Response<Empty<Bytes>> {
    let mut response = Response::new(Empty::new());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}
