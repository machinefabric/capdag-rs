#[cfg(unix)]
pub use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
pub use tokio::net::UnixStream;

/// A cross-platform AF_UNIX listener.
///
/// The macOS XPC service listens on a Unix socket the engine connects to; on
/// Linux/Windows the cartridge host daemon plays that role. `accept` yields the
/// same [`UnixStream`] the engine connects with (`UnixStream::connect`), so the
/// listener side and the connector side share one stream type on both platforms.
#[cfg(unix)]
pub struct LocalListener {
    inner: tokio::net::UnixListener,
}

#[cfg(unix)]
impl LocalListener {
    /// Bind a listening AF_UNIX socket at `path`. The path must not already
    /// exist — callers own relay-socket hygiene (removing a stale file) so a
    /// genuine bind conflict surfaces rather than being papered over here.
    pub fn bind(path: impl AsRef<std::path::Path>) -> std::io::Result<Self> {
        Ok(Self {
            inner: tokio::net::UnixListener::bind(path)?,
        })
    }

    /// Await the next inbound connection.
    pub async fn accept(&self) -> std::io::Result<UnixStream> {
        let (stream, _addr) = self.inner.accept().await?;
        Ok(stream)
    }
}

#[cfg(windows)]
mod windows {
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{mpsc, Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::oneshot;

    pub struct UnixStream {
        read: OwnedReadHalf,
        write: OwnedWriteHalf,
    }

    pub struct OwnedReadHalf {
        rx: tokio::sync::mpsc::UnboundedReceiver<io::Result<Vec<u8>>>,
        pending: VecDeque<u8>,
    }

    pub struct OwnedWriteHalf {
        tx: mpsc::Sender<WriteCommand>,
        queue: Arc<Mutex<Queue>>,
        pending_flush: Option<oneshot::Receiver<io::Result<()>>>,
        pending_shutdown: Option<oneshot::Receiver<io::Result<()>>>,
    }

    enum WriteCommand {
        Write(Vec<u8>),
        Flush(oneshot::Sender<io::Result<()>>),
        Shutdown(oneshot::Sender<io::Result<()>>),
    }

    /// How many bytes may wait for the writer thread before `poll_write`
    /// waits. One write of any size is taken while under it, so a frame is
    /// never split by the budget.
    const QUEUED_BYTES: usize = 1024 * 1024;

    /// What the write half and its thread share.
    ///
    /// A write is COMMITTED when `poll_write` returns `Ready`: the bytes are
    /// queued, the thread writes them all, and a failure is kept here for the
    /// next write, flush or shutdown to report. `Pending` means only that the
    /// queue is full and nothing was taken — tokio's contract, which a caller
    /// that drops the future (`select!`, a timeout) relies on. The write used
    /// to go to the thread on the first poll and come back `Pending` until it
    /// was done, so a dropped future had still written its bytes and the next
    /// `poll_write`, for different bytes, was answered with the old count.
    #[derive(Default)]
    struct Queue {
        bytes: usize,
        waiting: Option<Waker>,
        failed: Option<(io::ErrorKind, String)>,
    }

    impl Queue {
        fn failure(&self) -> Option<io::Error> {
            self.failed.as_ref().map(|(kind, message)| io::Error::new(*kind, message.clone()))
        }
    }

    impl UnixStream {
        pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref().to_owned();
            tokio::task::spawn_blocking(move || connect_blocking(&path))
                .await
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?
        }

        pub fn pair() -> io::Result<(Self, Self)> {
            let path = unique_socket_path()?;
            let addr = SockAddr::unix(&path)?;
            let listener = Socket::new(Domain::UNIX, Type::STREAM, None)?;

            if path.exists() {
                std::fs::remove_file(&path)?;
            }
            listener.bind(&addr)?;
            listener.listen(1)?;

            let client = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            client.connect(&addr)?;
            let (server, _) = listener.accept()?;

            std::fs::remove_file(&path)?;

            Ok((Self::from_socket(client), Self::from_socket(server)))
        }

        pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
            (self.read, self.write)
        }

        /// The two threads share the one socket, which is closed when both have ended.
        /// A second handle of it would be inherited by every process that is started
        /// while it is open: Windows makes a duplicate of a socket inheritable also
        /// where it is asked not to. Such a process would hold the connection open
        /// after this one has ended, and the peer would never read the end.
        fn from_socket(socket: Socket) -> Self {
            let read_socket = Arc::new(socket);
            let write_socket = read_socket.clone();
            let (read_tx, read_rx) = tokio::sync::mpsc::unbounded_channel();
            std::thread::spawn(move || read_loop(read_socket, read_tx));

            let (write_tx, write_rx) = mpsc::channel();
            let queue = Arc::new(Mutex::new(Queue::default()));
            let shared = queue.clone();
            std::thread::spawn(move || write_loop(write_socket, write_rx, shared));

            Self {
                read: OwnedReadHalf {
                    rx: read_rx,
                    pending: VecDeque::new(),
                },
                write: OwnedWriteHalf {
                    tx: write_tx,
                    queue,
                    pending_flush: None,
                    pending_shutdown: None,
                },
            }
        }
    }

    fn connect_blocking(path: &Path) -> io::Result<UnixStream> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        let addr = SockAddr::unix(path)?;
        socket.connect(&addr)?;
        Ok(UnixStream::from_socket(socket))
    }

    /// AF_UNIX listener (Windows 10+ supports AF_UNIX). Mirrors the Unix
    /// `LocalListener`: the engine connects to this socket via `UnixStream`.
    ///
    /// The system's `accept` blocks, and nothing ends it but a connection. It runs on
    /// a thread of the listener's own, which hands over what it accepts: a runtime
    /// waits for its blocking tasks when it ends, and would wait for the next
    /// connection; and a wait that is given up takes no connection with it.
    pub struct LocalListener {
        accepted: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<io::Result<Socket>>>,
        path: PathBuf,
    }

    impl LocalListener {
        pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref().to_owned();
            let addr = SockAddr::unix(&path)?;
            let listener = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            listener.bind(&addr)?;
            listener.listen(128)?;
            let (hand_over, accepted) = tokio::sync::mpsc::unbounded_channel();
            std::thread::Builder::new().name("capdag-local-listener".into()).spawn(move || loop {
                let socket = listener.accept().map(|(socket, _addr)| socket);
                let failed = socket.is_err();
                // Nobody listens any more once the listener is gone.
                if hand_over.send(socket).is_err() || failed {
                    return;
                }
            })?;
            Ok(Self { accepted: tokio::sync::Mutex::new(accepted), path })
        }

        /// Await the next inbound connection.
        pub async fn accept(&self) -> io::Result<UnixStream> {
            let socket = self.accepted.lock().await.recv().await;
            let socket = socket.ok_or_else(|| io::Error::other("the socket is listened at no longer, after an error"))??;
            Ok(UnixStream::from_socket(socket))
        }
    }

    impl Drop for LocalListener {
        /// A connection of its own wakes the thread, which finds nobody to hand it to
        /// and closes the socket.
        fn drop(&mut self) {
            self.accepted.get_mut().close();
            if let (Ok(socket), Ok(addr)) = (Socket::new(Domain::UNIX, Type::STREAM, None), SockAddr::unix(&self.path)) {
                let _ = socket.connect(&addr);
            }
        }
    }

    fn unique_socket_path() -> io::Result<PathBuf> {
        let mut path = std::env::temp_dir();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?
            .as_nanos();
        path.push(format!(
            "machinefabric-{}-{}.sock",
            std::process::id(),
            nonce
        ));
        Ok(path)
    }

    fn read_loop(socket: Arc<Socket>, tx: tokio::sync::mpsc::UnboundedSender<io::Result<Vec<u8>>>) {
        let mut socket = &*socket;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match socket.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(Ok(Vec::new()));
                    break;
                }
                Ok(n) => {
                    if tx.send(Ok(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    }

    /// The write direction's thread, and the one place it ends.
    ///
    /// The peer sees end-of-file when the write direction is SHUT DOWN, as on
    /// Unix, where tokio's `OwnedWriteHalf` does it on drop and on
    /// `poll_shutdown`. Here the read direction runs on a thread of its own
    /// that shares the socket, blocked in `read`, so dropping the write
    /// half closed nothing: the socket stayed open, the peer never read EOF,
    /// and anything waiting for the other side to go away waited for ever. On
    /// Windows a cartridge that exited was never noticed —
    /// `test417_route_req_to_correct_cartridge` hung until the suite was killed
    /// and `test1255_app_exit_suppresses_err_frames` failed.
    ///
    /// So the thread shuts the direction down when asked and when its channel
    /// closes — that is, when the half is dropped — after every write queued
    /// before it has gone out.
    fn write_loop(socket: Arc<Socket>, rx: mpsc::Receiver<WriteCommand>, queue: Arc<Mutex<Queue>>) {
        let mut socket = &*socket;
        let failure = |queue: &Arc<Mutex<Queue>>| queue.lock().expect("the write queue is not poisoned").failure();
        for command in rx {
            match command {
                WriteCommand::Write(bytes) => {
                    // Written whole: `poll_write` already told its caller all
                    // of it was taken. After a failure nothing more is written
                    // — the stream is broken — but the budget still comes back.
                    let result = match failure(&queue) {
                        Some(_) => Ok(()),
                        None => socket.write_all(&bytes),
                    };
                    let mut state = queue.lock().expect("the write queue is not poisoned");
                    state.bytes -= bytes.len();
                    if let Err(e) = result {
                        state.failed.get_or_insert((e.kind(), e.to_string()));
                    }
                    if let Some(waker) = state.waiting.take() {
                        waker.wake();
                    }
                }
                WriteCommand::Flush(ack) => {
                    let result = match failure(&queue) {
                        Some(e) => Err(e),
                        None => socket.flush(),
                    };
                    let _ = ack.send(result);
                }
                WriteCommand::Shutdown(ack) => {
                    let result = match failure(&queue) {
                        Some(e) => Err(e),
                        None => socket.shutdown(std::net::Shutdown::Write),
                    };
                    let _ = ack.send(result);
                    return;
                }
            }
        }
        // Dropped without a shutdown. As tokio's drop does, and for the same
        // reason: nobody is left to hear that a peer which already went away
        // cannot be told.
        let _ = socket.shutdown(std::net::Shutdown::Write);
    }

    impl AsyncRead for OwnedReadHalf {
        /// Hands over what the read thread has received, and is `Ready` with
        /// nothing added only at end-of-file.
        ///
        /// The bytes already in `buf` are the caller's, from earlier reads:
        /// `read_exact` and `read_to_end` call again with the buffer part
        /// filled. Whether this call read anything is what it ADDED. It used
        /// to answer `Ready` whenever `buf` was not empty, even when the
        /// channel had nothing yet, and the caller took that as the end of the
        /// stream: a frame that arrived in two pieces was `UnexpectedEof`
        /// (the relay's "connection closed unexpectedly"), and `read_to_end`
        /// stopped after 128 chunks, where tokio's cooperative budget makes
        /// the channel say `Pending`.
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let this = &mut *self;

            // What is left of a chunk larger than an earlier buffer comes first.
            if !this.pending.is_empty() {
                while buf.remaining() > 0 && !this.pending.is_empty() {
                    let (front, _) = this.pending.as_slices();
                    let take = front.len().min(buf.remaining());
                    buf.put_slice(&front[..take]);
                    this.pending.drain(..take);
                }
                return Poll::Ready(Ok(()));
            }

            match Pin::new(&mut this.rx).poll_recv(cx) {
                // Nothing has come yet, and nothing was added.
                Poll::Pending => Poll::Pending,
                // The thread is gone after its last word: end-of-file, or the
                // error an earlier read returned.
                Poll::Ready(None) => Poll::Ready(Ok(())),
                // The thread's end-of-file.
                Poll::Ready(Some(Ok(bytes))) if bytes.is_empty() => Poll::Ready(Ok(())),
                Poll::Ready(Some(Ok(bytes))) => {
                    let take = bytes.len().min(buf.remaining());
                    buf.put_slice(&bytes[..take]);
                    this.pending.extend(&bytes[take..]);
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Some(Err(e))) => Poll::Ready(Err(e)),
            }
        }
    }

    impl AsyncRead for UnixStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.read).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for OwnedWriteHalf {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            {
                let mut state = self.queue.lock().expect("the write queue is not poisoned");
                if let Some(e) = state.failure() {
                    return Poll::Ready(Err(e));
                }
                if state.bytes >= QUEUED_BYTES {
                    // Full: nothing is taken, so a caller that gives up here
                    // has written nothing.
                    state.waiting = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                state.bytes += buf.len();
            }
            if self.tx.send(WriteCommand::Write(buf.to_vec())).is_err() {
                self.queue.lock().expect("the write queue is not poisoned").bytes -= buf.len();
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "AF_UNIX writer closed",
                )));
            }
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.pending_flush.is_none() {
                let (tx, rx) = oneshot::channel();
                self.tx.send(WriteCommand::Flush(tx)).map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "AF_UNIX writer closed")
                })?;
                self.pending_flush = Some(rx);
            }

            let rx = self.pending_flush.as_mut().expect("pending flush set");
            match Pin::new(rx).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(result) => {
                    self.pending_flush = None;
                    Poll::Ready(result.unwrap_or_else(|_| {
                        Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "AF_UNIX writer thread stopped",
                        ))
                    }))
                }
            }
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.pending_shutdown.is_none() {
                let (tx, rx) = oneshot::channel();
                self.tx.send(WriteCommand::Shutdown(tx)).map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "AF_UNIX writer closed")
                })?;
                self.pending_shutdown = Some(rx);
            }

            let rx = self.pending_shutdown.as_mut().expect("pending shutdown set");
            match Pin::new(rx).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(result) => {
                    self.pending_shutdown = None;
                    Poll::Ready(result.unwrap_or_else(|_| {
                        Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "AF_UNIX writer thread stopped",
                        ))
                    }))
                }
            }
        }
    }

    impl AsyncWrite for UnixStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.write).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.write).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.write).poll_shutdown(cx)
        }
    }
}

#[cfg(windows)]
pub use windows::{LocalListener, OwnedReadHalf, OwnedWriteHalf, UnixStream};

#[cfg(test)]
mod tests {
    use super::{LocalListener, UnixStream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // TEST25307: a runtime ends though a listener of it waits for a connection; and a
    // wait for one that is given up does not take the next connection with it.
    #[test]
    fn test25307_a_wait_for_a_connection_holds_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("listens.sock");
        let (ended, ends) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            runtime.block_on(async {
                let listener = LocalListener::bind(&path).unwrap();
                let given_up = tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
                assert!(given_up.is_err(), "nobody has connected");
                let (_read, mut write) = UnixStream::connect(&path).await.unwrap().into_split();
                write.write_all(b"here").await.unwrap();
                write.flush().await.unwrap();
                let accepted = tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()).await;
                let (mut read, _write) = accepted.expect("it is handed over").unwrap().into_split();
                let mut said = [0u8; 4];
                read.read_exact(&mut said).await.unwrap();
                assert_eq!(&said, b"here");
                tokio::spawn(async move { listener.accept().await.map(|_| ()) });
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            });
            drop(runtime);
            ended.send(()).unwrap();
        });
        ends.recv_timeout(std::time::Duration::from_secs(15)).expect("the runtime ends");
    }

    // TEST6747: Local socket pair round trips in both directions
    #[tokio::test]
    async fn test6747_local_socket_pair_round_trips_in_both_directions() {
        let (left, right) = UnixStream::pair().expect("create AF_UNIX stream pair");
        let (mut left_read, mut left_write) = left.into_split();
        let (mut right_read, mut right_write) = right.into_split();

        left_write
            .write_all(b"left-to-right")
            .await
            .expect("write left-to-right bytes");
        left_write.flush().await.expect("flush left-to-right bytes");

        let mut right_buf = [0u8; 13];
        right_read
            .read_exact(&mut right_buf)
            .await
            .expect("read left-to-right bytes");
        assert_eq!(&right_buf, b"left-to-right");

        right_write
            .write_all(b"right-to-left")
            .await
            .expect("write right-to-left bytes");
        right_write
            .flush()
            .await
            .expect("flush right-to-left bytes");

        let mut left_buf = [0u8; 13];
        left_read
            .read_exact(&mut left_buf)
            .await
            .expect("read right-to-left bytes");
        assert_eq!(&left_buf, b"right-to-left");
    }

    /// TEST12147: the peer reads end-of-file when a write half is dropped or
    /// shut down, with its read half still alive.
    ///
    /// Unix gets this from tokio. The Windows stream split the socket across
    /// two threads holding two handles, so dropping the write half closed
    /// nothing and the peer's read never ended: a cartridge that exited was
    /// never noticed, `test417_route_req_to_correct_cartridge` hung until the
    /// suite was killed, and `test1255_app_exit_suppresses_err_frames` failed.
    /// Bounded, so a regression fails here rather than hanging the suite.
    #[tokio::test]
    async fn test12147_the_peer_reads_eof_when_a_write_half_goes() {
        let bound = std::time::Duration::from_secs(10);

        // Dropped, with the read half of the same stream still held.
        let (left, right) = UnixStream::pair().expect("create AF_UNIX stream pair");
        let (_left_read, mut left_write) = left.into_split();
        let (mut right_read, _right_write) = right.into_split();
        left_write.write_all(b"last").await.expect("write");
        drop(left_write);
        let mut got = Vec::new();
        tokio::time::timeout(bound, right_read.read_to_end(&mut got))
            .await
            .expect("the peer never read end-of-file after the write half was dropped")
            .expect("read to end");
        assert_eq!(got, b"last", "what was written before the drop must arrive first");

        // Shut down, with the write half still held.
        let (left, right) = UnixStream::pair().expect("create AF_UNIX stream pair");
        let (_left_read, mut left_write) = left.into_split();
        let (mut right_read, _right_write) = right.into_split();
        left_write.shutdown().await.expect("shutdown");
        let mut got = Vec::new();
        tokio::time::timeout(bound, right_read.read_to_end(&mut got))
            .await
            .expect("the peer never read end-of-file after the write half was shut down")
            .expect("read to end");
        assert!(got.is_empty());
    }

    /// TEST12590: a write answered `Pending` wrote nothing, so the peer
    /// receives exactly the bytes answered `Ready` — and a caller that drops a
    /// pending write (`select!`, a timeout) has not written it.
    ///
    /// The Windows stream sent a write to its thread on the first poll and
    /// answered `Pending` until it finished: a dropped write had still been
    /// written, and the next `poll_write`, for other bytes, got the old count.
    #[tokio::test]
    async fn test12590_a_pending_write_wrote_nothing() {
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};
        use tokio::io::AsyncWrite;

        let (left, right) = UnixStream::pair().expect("create AF_UNIX stream pair");
        let (_left_read, mut left_write) = left.into_split();
        let (mut right_read, _right_write) = right.into_split();

        // Nothing reads yet, so the stream fills and a write is answered
        // `Pending`. Each poll once, as a caller that may give up would.
        let mut accepted = Vec::new();
        let mut cx = Context::from_waker(Waker::noop());
        let mut chunk_number = 0u32;
        loop {
            chunk_number += 1;
            assert!(chunk_number < 100_000, "the stream never filled");
            let chunk = vec![(chunk_number % 251) as u8; 64 * 1024];
            match Pin::new(&mut left_write).poll_write(&mut cx, &chunk) {
                Poll::Ready(Ok(taken)) => accepted.extend_from_slice(&chunk[..taken]),
                Poll::Ready(Err(e)) => panic!("write failed: {e}"),
                // Given up on: these bytes were never taken.
                Poll::Pending => break,
            }
        }

        drop(left_write);
        let mut got = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(60), right_read.read_to_end(&mut got))
            .await
            .expect("the peer never read end-of-file")
            .expect("read to end");
        assert_eq!(got.len(), accepted.len(), "the peer received a different number of bytes than the writes answered for");
        assert!(got == accepted, "the peer received other bytes than the ones answered for");
    }

    /// TEST13140: a read that has part of what it asked for and waits for the
    /// rest is not end-of-file.
    ///
    /// `read_exact` and `read_to_end` call `poll_read` again with the bytes
    /// they already have in the buffer. The Windows read half, finding nothing
    /// more to hand over yet, answered `Ready` without adding a byte whenever
    /// that buffer was not empty — which they take as the end of the stream.
    /// A frame that arrived in two pieces was read as `UnexpectedEof`, the
    /// relay's "connection closed unexpectedly" (`MASTER_DIED`), and
    /// `read_to_end` stopped after 128 chunks, when tokio's cooperative budget
    /// made the channel say `Pending`.
    #[tokio::test]
    async fn test13140_a_read_waiting_for_more_is_not_end_of_file() {
        let bound = std::time::Duration::from_secs(10);
        let (left, right) = UnixStream::pair().expect("create AF_UNIX stream pair");
        let (_left_read, mut left_write) = left.into_split();
        let (mut right_read, _right_write) = right.into_split();

        left_write.write_all(b"first half").await.expect("write the first half");
        left_write.flush().await.expect("flush the first half");
        let reader = tokio::spawn(async move {
            let mut frame = [0u8; 22];
            right_read.read_exact(&mut frame).await.map(|_| frame)
        });

        // The reader takes the first half and waits; only then does the rest come.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        left_write.write_all(b"-second half").await.expect("write the second half");
        left_write.flush().await.expect("flush the second half");

        let frame = tokio::time::timeout(bound, reader)
            .await
            .expect("the reader never finished")
            .expect("the reader task panicked")
            .expect("a read waiting for the second half was answered as end-of-file");
        assert_eq!(&frame, b"first half-second half");
    }
}
