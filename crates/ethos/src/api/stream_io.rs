//! Hyper stops polling the response body when its socket buffers fill. Enforce
//! the SSE write deadline at the socket so a stalled reader can be disconnected.

use axum::{
    extract::connect_info::Connected,
    serve::{IncomingStream, Listener},
};
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::{Sleep, sleep},
};

pub(super) struct ApiListener(pub TcpListener);

impl Listener for ApiListener {
    type Io = Connection<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (socket, addr) = Listener::accept(&mut self.0).await;
        (Connection::new(socket, Duration::from_secs(10)), addr)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

#[derive(Clone, Default)]
pub(super) struct StreamDeadline(Arc<AtomicBool>);

impl Connected<IncomingStream<'_, ApiListener>> for StreamDeadline {
    fn connect_info(stream: IncomingStream<'_, ApiListener>) -> Self {
        stream.io().deadline.clone()
    }
}

impl StreamDeadline {
    pub(super) fn enable(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Connection<T> {
    socket: T,
    deadline: StreamDeadline,
    timeout: Duration,
    blocked: Option<Pin<Box<Sleep>>>,
}

impl<T> Connection<T> {
    fn new(socket: T, timeout: Duration) -> Self {
        Self {
            socket,
            deadline: StreamDeadline::default(),
            timeout,
            blocked: None,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Connection<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Connection<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, bytes);
        if result.is_ready() {
            self.blocked = None;
        } else if self.deadline.0.load(Ordering::Relaxed) {
            let timeout = self.timeout;
            let timer = self.blocked.get_or_insert_with(|| Box::pin(sleep(timeout)));
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[tokio::test]
    async fn blocked_stream_times_out_only_after_writes_stop_progressing() {
        let (socket, mut reader) = duplex(1);
        let mut writer = Connection::new(socket, Duration::from_millis(10));
        writer.write_all(b"a").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), writer.write_all(b"b"))
                .await
                .is_err()
        );
        writer.deadline.enable();
        assert_eq!(reader.read_u8().await.unwrap(), b'a');
        writer.write_all(b"b").await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(1), writer.write_all(b"c"))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
