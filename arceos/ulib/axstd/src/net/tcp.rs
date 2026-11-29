use super::{SocketAddr, ToSocketAddrs};
use crate::io::{self, prelude::*};

use arceos_api::net::{self as api, AxTcpSocketHandle};

/// A TCP stream between a local and a remote socket.
pub struct TcpStream(AxTcpSocketHandle);

/// A TCP socket server, listening for connections.
pub struct TcpListener(AxTcpSocketHandle);

impl TcpStream {
    /// Opens a TCP connection to a remote host.
    ///
    /// `addr` is an address of the remote host. Anything which implements
    /// [`ToSocketAddrs`] trait can be supplied for the address; see this trait
    /// documentation for concrete examples.
    ///
    /// If `addr` yields multiple addresses, `connect` will be attempted with
    /// each of the addresses until a connection is successful. If none of
    /// the addresses result in a successful connection, the error returned from
    /// the last connection attempt (the last address) is returned.
    pub fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        super::each_addr(addr, |addr: io::Result<&SocketAddr>| {
            let addr = addr?;
            let socket = api::ax_tcp_socket();
            api::ax_tcp_connect(&socket, *addr)?;
            Ok(TcpStream(socket))
        })
    }

    /// Returns the socket address of the local half of this TCP connection.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        api::ax_tcp_socket_addr(&self.0)
    }

    /// Returns the socket address of the remote peer of this TCP connection.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        api::ax_tcp_peer_addr(&self.0)
    }

    /// Moves this TCP stream into or out of non-blocking mode.
    ///
    /// In non-blocking mode `read()`/`write()` return
    /// a `WouldBlock` error instead of waiting for data or for buffer space.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        api::ax_tcp_set_nonblocking(&self.0, nonblocking)
    }

    /// Returns `(readable, writable)` without touching the network.
    ///
    /// `readable` is true when a `read()` can return data right away (or has hit
    /// EOF), `writable` when a `write()` can accept at least one byte. This is
    /// the information a `poll(2)`-style wait needs, and it must not block.
    pub fn poll_state(&self) -> io::Result<(bool, bool)> {
        api::ax_tcp_poll(&self.0).map(|s| (s.readable, s.writable))
    }

    /// Sets the `TCP_NODELAY` option: `true` disables Nagle's algorithm, so
    /// every `write()` is put on the wire immediately instead of being held back
    /// to fill a segment.
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        api::ax_tcp_set_nodelay(&self.0, nodelay)
    }

    /// Returns whether `TCP_NODELAY` is set, i.e. whether Nagle's algorithm is
    /// disabled.
    pub fn nodelay(&self) -> io::Result<bool> {
        api::ax_tcp_nodelay(&self.0)
    }

    /// Shuts down the connection.
    pub fn shutdown(&self) -> io::Result<()> {
        api::ax_tcp_shutdown(&self.0)
    }
}

impl Read for TcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        api::ax_tcp_recv(&self.0, buf)
    }
}

impl Write for TcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        api::ax_tcp_send(&self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TcpListener {
    /// Creates a new `TcpListener` which will be bound to the specified
    /// address.
    ///
    /// The returned listener is ready for accepting connections.
    ///
    /// Binding with a port number of 0 will request that the OS assigns a port
    /// to this listener. The port allocated can be queried via the
    /// [`TcpListener::local_addr`] method.
    ///
    /// The address type can be any implementor of [`ToSocketAddrs`] trait. See
    /// its documentation for concrete examples.
    ///
    /// If `addr` yields multiple addresses, `bind` will be attempted with
    /// each of the addresses until one succeeds and returns the listener. If
    /// none of the addresses succeed in creating a listener, the error returned
    /// from the last attempt (the last address) is returned.
    pub fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<TcpListener> {
        super::each_addr(addr, |addr: io::Result<&SocketAddr>| {
            let addr = addr?;
            let backlog = 128;
            let socket = api::ax_tcp_socket();
            api::ax_tcp_bind(&socket, *addr)?;
            api::ax_tcp_listen(&socket, backlog)?;
            Ok(TcpListener(socket))
        })
    }

    /// Returns the local socket address of this listener.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        api::ax_tcp_socket_addr(&self.0)
    }

    /// Moves this listener into or out of non-blocking mode.
    ///
    /// In non-blocking mode `accept()` returns
    /// a `WouldBlock` error when nobody is waiting to be accepted instead of
    /// sleeping until a connection arrives.
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        api::ax_tcp_set_nonblocking(&self.0, nonblocking)
    }

    /// Returns `(readable, writable)` without blocking.
    ///
    /// For a listener `readable` means "an `accept()` would succeed now", which
    /// is what `poll(2)` on a listening socket has to report.
    pub fn poll_state(&self) -> io::Result<(bool, bool)> {
        api::ax_tcp_poll(&self.0).map(|s| (s.readable, s.writable))
    }

    /// Accept a new incoming connection from this listener.
    ///
    /// This function will block the calling thread until a new TCP connection
    /// is established. When established, the corresponding [`TcpStream`] and the
    /// remote peer's address will be returned.
    pub fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        api::ax_tcp_accept(&self.0).map(|(a, b)| (TcpStream(a), b))
    }
}
