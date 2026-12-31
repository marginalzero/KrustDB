//! Blocking views for the existing reader and writer threads. The TLS
//! handshake stays on its reactor. A pending read must not own the writer
//! across an await, including when a peer waits for the next synchronous reply.
use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    runtime::Handle,
    time::timeout,
};

type SecureStream = tokio_rustls::TlsStream<tokio::net::TcpStream>;

struct Secure {
    reactor: Handle,
    reader: Mutex<ReadHalf<SecureStream>>,
    writer: Mutex<WriteHalf<SecureStream>>,
    read_timeout: Mutex<Option<Duration>>,
    write_timeout: Mutex<Option<Duration>>,
}

impl Secure {
    /*
     * A cooperative TLS peer expects close_notify before the TCP FIN.
     * Poll once without waiting on the evaluator. A stalled or currently
     * blocked writer must still be interruptible by an immediate shutdown.
     */
    fn notify_close(&self) {
        use std::{
            pin::Pin,
            task::{Context, Waker},
        };
        use tokio::io::AsyncWrite;
        if let Ok(mut writer) = self.writer.try_lock() {
            let _context = self.reactor.enter();
            let mut cx = Context::from_waker(Waker::noop());
            let _ = Pin::new(&mut *writer).poll_shutdown(&mut cx);
        }
    }

    /*
     * Called only on krustdb's ordinary I/O threads, never from a reactor
     * task or the evaluator. Construct timers inside the reactor context.
     */
    fn wait<T>(
        &self,
        deadline: &Mutex<Option<Duration>>,
        op: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        let duration = *deadline.lock().expect("TLS timeout");
        self.reactor.block_on(async move {
            if let Some(duration) = duration {
                timeout(duration, op).await?
            } else {
                op.await
            }
        })
    }

    fn read(&self, dst: &mut [u8]) -> io::Result<usize> {
        let mut reader = self.reader.lock().expect("TLS reader");
        self.wait(&self.read_timeout, reader.read(dst))
    }

    fn write(&self, src: &[u8]) -> io::Result<usize> {
        let mut writer = self.writer.lock().expect("TLS writer");
        self.wait(&self.write_timeout, async {
            let n = writer.write(src).await?;
            /*
             * A successful write may have consumed plaintext while retaining
             * ciphertext. Complete that write before acknowledging a flush.
             */
            writer.flush().await?;
            Ok(n)
        })
    }
}

impl Drop for Secure {
    fn drop(&mut self) {
        // Includes a rejected handshake before any Link is opened.
        self.notify_close();
    }
}

/// For TLS, control is a clone of the same network endpoint. Only the
/// negotiated stream performs payload I/O. Shutdown on the control descriptor
/// can interrupt a blocked reader or writer without waiting for either lock.
#[derive(Clone)]
pub(crate) struct Stream {
    control: Arc<TcpStream>,
    secure: Option<Arc<Secure>>,
    tls_listener: bool,
}

impl Stream {
    pub(crate) fn plain(socket: TcpStream, tls_listener: bool) -> Self {
        Self {
            control: Arc::new(socket),
            secure: None,
            tls_listener,
        }
    }

    pub(crate) fn encrypted(control: TcpStream, socket: SecureStream) -> Self {
        let (reader, writer) = tokio::io::split(socket);
        Self {
            control: Arc::new(control),
            secure: Some(Arc::new(Secure {
                reactor: Handle::current(),
                reader: Mutex::new(reader),
                writer: Mutex::new(writer),
                read_timeout: Mutex::new(None),
                write_timeout: Mutex::new(None),
            })),
            tls_listener: true,
        }
    }

    pub(super) fn remote(&self, peer: SocketAddr) -> bool {
        /*
         * Preserve the classification previously made against a loopback
         * relay for TLS and for plain connections to mixed listeners.
         */
        !peer.ip().is_loopback()
            && (self.tls_listener
                || self
                    .control
                    .local_addr()
                    .is_ok_and(|local| local.ip() != peer.ip()))
    }

    pub(super) fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.control.peer_addr()
    }

    pub(super) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if let Some(tls) = &self.secure {
            tls.notify_close();
        }
        self.control.shutdown(how)
    }

    pub(super) fn set_nodelay(&self, on: bool) -> io::Result<()> {
        self.control.set_nodelay(on)
    }

    pub(super) fn set_read_timeout(&self, duration: Option<Duration>) -> io::Result<()> {
        if let Some(tls) = &self.secure {
            *tls.read_timeout.lock().expect("TLS read timeout") = duration;
            Ok(())
        } else {
            self.control.set_read_timeout(duration)
        }
    }

    pub(super) fn set_write_timeout(&self, duration: Option<Duration>) -> io::Result<()> {
        if let Some(tls) = &self.secure {
            *tls.write_timeout.lock().expect("TLS write timeout") = duration;
            Ok(())
        } else {
            self.control.set_write_timeout(duration)
        }
    }

    /// Attempt a single non-blocking send directly on a plain TCP socket,
    /// bypassing the background writer thread for small synchronous replies.
    #[cfg(unix)]
    pub(super) fn try_send_nowait(&self, src: &[u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        if self.secure.is_some() {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        if src.is_empty() {
            return Ok(0);
        }
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        const FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        )))]
        const FLAGS: libc::c_int = libc::MSG_DONTWAIT;
        loop {
            // SAFETY: `self.control` owns an open socket descriptor and `src` is a valid slice.
            let n = unsafe {
                libc::send(
                    self.control.as_raw_fd(),
                    src.as_ptr().cast::<libc::c_void>(),
                    src.len(),
                    FLAGS,
                )
            };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    #[cfg(not(unix))]
    pub(super) fn try_send_nowait(&self, _src: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

impl Read for Stream {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match &self.secure {
            Some(tls) => tls.read(dst),
            None => (&*self.control).read(dst),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        match &self.secure {
            Some(tls) => tls.write(src),
            None => (&*self.control).write(src),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        // TCP is unbuffered. TLS writes above include a ciphertext flush.
        Ok(())
    }
}
