use futures_util::{Sink, SinkExt, future::poll_fn};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;
use yawc::close::CloseCode;
use yawc::{Frame, OpCode, WebSocket, WebSocketError};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

struct Peer<S> {
    socket: WebSocket<S>,
    writing: bool,
    replying: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Peer<S> {
    fn new(socket: WebSocket<S>) -> Self {
        Self {
            socket,
            writing: false,
            replying: false,
        }
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<yawc::Result<()>> {
        if self.replying {
            // yawc sends automatic pongs and close replies through poll_ready.
            ready!(Pin::new(&mut self.socket).poll_ready(cx))?;
            self.replying = false;
        }
        if self.writing {
            ready!(Pin::new(&mut self.socket).poll_flush(cx))?;
            self.writing = false;
        }
        Poll::Ready(Ok(()))
    }

    async fn acknowledge(&mut self) -> yawc::Result<()> {
        self.replying = true;
        poll_fn(|cx| self.poll_write(cx)).await
    }

    async fn close(&mut self, frame: Frame) -> yawc::Result<()> {
        self.socket.send(frame).await?;
        loop {
            match self.socket.next_frame().await?.opcode() {
                OpCode::Close => return Ok(()),
                OpCode::Ping => self.acknowledge().await?,
                _ => {}
            }
        }
    }
}

enum Event {
    Progress,
    Close(Frame),
    InvalidText,
    ReadError(WebSocketError),
    WriteError,
}

fn poll_forward<A, B>(
    source: &mut Peer<A>,
    destination: &mut Peer<B>,
    cx: &mut Context<'_>,
) -> Poll<Event>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    // Flush before reading another message for this destination. The opposite direction
    // can still read data while this direction waits for its write to finish.
    match destination.poll_write(cx) {
        Poll::Ready(Ok(())) => {}
        Poll::Ready(Err(_)) => return Poll::Ready(Event::WriteError),
        Poll::Pending => return Poll::Pending,
    }
    if source.replying {
        return Poll::Pending;
    }
    let frame = match ready!(source.socket.poll_next_frame(cx)) {
        Ok(frame) => frame,
        Err(error) => return Poll::Ready(Event::ReadError(error)),
    };
    match frame.opcode() {
        OpCode::Close => return Poll::Ready(Event::Close(frame)),
        OpCode::Ping => source.replying = true,
        OpCode::Pong => {}
        OpCode::Text if !frame.is_utf8() => return Poll::Ready(Event::InvalidText),
        _ => {
            // A fully flushed sink is ready; no application-level send queue is needed.
            if Pin::new(&mut destination.socket).start_send(frame).is_err() {
                return Poll::Ready(Event::WriteError);
            }
            destination.writing = true;
        }
    }
    Poll::Ready(Event::Progress)
}

async fn finish<A, B>(source: &mut Peer<A>, destination: &mut Peer<B>, event: Event)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let frame = match event {
        Event::Close(frame) => frame,
        Event::ReadError(error) => {
            let code = match error {
                WebSocketError::FrameTooLarge => CloseCode::Size,
                WebSocketError::InvalidUTF8 => CloseCode::Invalid,
                WebSocketError::ConnectionClosed => CloseCode::Away,
                _ => CloseCode::Error,
            };
            Frame::close(code, [])
        }
        Event::InvalidText => {
            let _ = timeout(CLOSE_TIMEOUT, async {
                let _ = tokio::join!(
                    source.socket.send(Frame::close(CloseCode::Invalid, [])),
                    destination.close(Frame::close(CloseCode::Away, [])),
                );
            })
            .await;
            return;
        }
        Event::WriteError => {
            let _ = timeout(CLOSE_TIMEOUT, source.close(Frame::close(CloseCode::Away, []))).await;
            return;
        }
        Event::Progress => unreachable!(),
    };

    let _ = timeout(CLOSE_TIMEOUT, async {
        let _ = tokio::join!(source.acknowledge(), destination.close(frame));
    })
    .await;
}

pub(super) async fn run<A, B>(downstream: WebSocket<A>, upstream: WebSocket<B>)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let mut downstream = Peer::new(downstream);
    let mut upstream = Peer::new(upstream);
    let mut downstream_first = true;
    loop {
        let (from_downstream, event) = poll_fn(|cx| {
            if downstream_first {
                let first = poll_forward(&mut downstream, &mut upstream, cx);
                if first.is_ready() {
                    return first.map(|event| (true, event));
                }
                poll_forward(&mut upstream, &mut downstream, cx).map(|event| (false, event))
            } else {
                let first = poll_forward(&mut upstream, &mut downstream, cx);
                if first.is_ready() {
                    return first.map(|event| (false, event));
                }
                poll_forward(&mut downstream, &mut upstream, cx).map(|event| (true, event))
            }
        })
        .await;

        if matches!(event, Event::Progress) {
            downstream_first = !from_downstream;
        } else {
            if from_downstream {
                finish(&mut downstream, &mut upstream, event).await;
            } else {
                finish(&mut upstream, &mut downstream, event).await;
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Peer, poll_forward};
    use futures_util::{SinkExt, future::poll_fn};
    use std::task::Poll;
    use std::time::Duration;
    use tokio::io::duplex;
    use tokio::time::timeout;
    use yawc::{Frame, Options, Role, WebSocket};

    #[tokio::test]
    async fn a_blocked_writer_leaves_the_next_message_unread_and_allows_reverse_traffic() {
        timeout(Duration::from_secs(5), async {
            let (browser_io, downstream_io) = duplex(4096);
            let (upstream_io, app_io) = duplex(64);
            let options = Options::default().without_compression();

            let mut browser =
                WebSocket::from_stream(browser_io, Role::Client, options.clone()).unwrap();
            let mut downstream = Peer::new(
                WebSocket::from_stream(downstream_io, Role::Server, options.clone()).unwrap(),
            );
            let mut upstream = Peer::new(
                WebSocket::from_stream(upstream_io, Role::Client, options.clone()).unwrap(),
            );
            let mut app = WebSocket::from_stream(app_io, Role::Server, options).unwrap();

            browser.send(Frame::binary(vec![0; 512])).await.unwrap();
            browser.send(Frame::text("second")).await.unwrap();
            assert!(matches!(
                poll_fn(|cx| poll_forward(&mut downstream, &mut upstream, cx)).await,
                Event::Progress,
            ));
            poll_fn(|cx| {
                assert!(poll_forward(&mut downstream, &mut upstream, cx).is_pending());
                Poll::Ready(())
            })
            .await;

            // The app hasn't drained the blocked writer, but its own message can pass.
            app.send(Frame::text("reverse")).await.unwrap();
            assert!(matches!(
                poll_fn(|cx| poll_forward(&mut upstream, &mut downstream, cx)).await,
                Event::Progress,
            ));
            poll_fn(|cx| downstream.poll_write(cx)).await.unwrap();
            assert_eq!(browser.next_frame().await.unwrap().as_str(), "reverse");
            assert_eq!(
                downstream.socket.next_frame().await.unwrap().as_str(),
                "second"
            );
        })
        .await
        .unwrap();
    }
}
