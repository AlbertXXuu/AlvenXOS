use alloc::collections::BTreeSet;
use core::net::SocketAddr;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use axerrno::{AxError, AxResult, ax_err, ax_err_type};
use axhal::time::monotonic_time_nanos;
use axio::PollState;
use axsync::Mutex;

use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::{self, ConnectError, RecvError, State};
use smoltcp::wire::{IpEndpoint, IpListenEndpoint};

use super::addr::{
    IPV4_LOOPBACK, UNSPECIFIED_ENDPOINT, endpoint_to_sockaddr, loopback_source,
    sockaddr_to_endpoint,
};
use super::listen_table::ListenKey;
use super::{ETH0, LISTEN_TABLE, SOCKET_SET, SocketSetWrapper};

// A successful active connect ends in CONNECTED. An asynchronous failure stays
// CONNECT_FAILED after SO_ERROR is consumed, until a new attempt starts.
// A blocking failure is held separately until its owning call returns.
const STATE_CLOSED: u8 = 0;
const STATE_BUSY: u8 = 1;
const STATE_CONNECTING: u8 = 2;
const STATE_CONNECTED: u8 = 3;
const STATE_LISTENING: u8 = 4;
const STATE_CONNECTING_NONBLOCK: u8 = 5;
const STATE_CONNECT_FAILED: u8 = 6;
const STATE_BLOCKING_CONNECT_FAILED: u8 = 7;

const ACTIVE_CONNECT_TIMEOUT_NANOS: u64 = 75_000_000_000;

struct ConnectAttempt {
    deadline_nanos: u64,
    error: Option<AxError>,
    asynchronous_failure: bool,
}

impl ConnectAttempt {
    const IDLE: Self = Self {
        deadline_nanos: 0,
        error: None,
        asynchronous_failure: false,
    };
}

// The existing listener table has one slot per port. Reserve that port at
// bind time, including for clients that haven't connected yet.
static BOUND_PORTS: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());

/// A TCP socket that provides POSIX-like APIs.
///
/// - [`connect`] is for TCP clients.
/// - [`bind`], [`listen`], and [`accept`] are for TCP servers.
/// - Other methods are for both TCP clients and servers.
///
/// [`connect`]: TcpSocket::connect
/// [`bind`]: TcpSocket::bind
/// [`listen`]: TcpSocket::listen
/// [`accept`]: TcpSocket::accept
pub struct TcpSocket {
    state: AtomicU8,
    handle: Mutex<Option<SocketHandle>>,
    listener: Mutex<Option<ListenKey>>,
    binding: Mutex<Option<IpEndpoint>>,
    local_addr: Mutex<IpEndpoint>,
    peer_addr: Mutex<IpEndpoint>,
    nonblock: AtomicBool,
    write_shut: AtomicBool,
    read_epoch: AtomicU64,
    write_epoch: AtomicU64,
    connect_epoch: AtomicU64,
    connect_attempt: Mutex<ConnectAttempt>,
}

impl TcpSocket {
    /// Creates a new TCP socket.
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(STATE_CLOSED),
            handle: Mutex::new(None),
            listener: Mutex::new(None),
            binding: Mutex::new(None),
            local_addr: Mutex::new(UNSPECIFIED_ENDPOINT),
            peer_addr: Mutex::new(UNSPECIFIED_ENDPOINT),
            nonblock: AtomicBool::new(false),
            write_shut: AtomicBool::new(false),
            read_epoch: AtomicU64::new(0),
            write_epoch: AtomicU64::new(0),
            connect_epoch: AtomicU64::new(0),
            connect_attempt: Mutex::new(ConnectAttempt::IDLE),
        }
    }

    /// Creates a new TCP socket that is already connected.
    const fn new_connected(
        handle: SocketHandle,
        local_addr: IpEndpoint,
        peer_addr: IpEndpoint,
    ) -> Self {
        Self {
            state: AtomicU8::new(STATE_CONNECTED),
            handle: Mutex::new(Some(handle)),
            listener: Mutex::new(None),
            binding: Mutex::new(None),
            local_addr: Mutex::new(local_addr),
            peer_addr: Mutex::new(peer_addr),
            nonblock: AtomicBool::new(false),
            write_shut: AtomicBool::new(false),
            read_epoch: AtomicU64::new(0),
            write_epoch: AtomicU64::new(0),
            connect_epoch: AtomicU64::new(0),
            connect_attempt: Mutex::new(ConnectAttempt::IDLE),
        }
    }

    /// Returns the local address once bound, listening or connected.
    pub fn local_addr(&self) -> AxResult<SocketAddr> {
        match self.get_state() {
            STATE_CONNECTED | STATE_CONNECTING | STATE_CONNECTING_NONBLOCK | STATE_LISTENING => {
                Ok(endpoint_to_sockaddr(*self.local_addr.lock()))
            }
            _ => self.binding.lock().as_ref().copied().map(endpoint_to_sockaddr)
                .ok_or(AxError::NotConnected),
        }
    }

    /// Returns the remote address of a connected socket.
    pub fn peer_addr(&self) -> AxResult<SocketAddr> {
        if self.is_connected() {
            Ok(endpoint_to_sockaddr(*self.peer_addr.lock()))
        } else {
            Err(AxError::NotConnected)
        }
    }

    /// Returns whether this socket is in nonblocking mode.
    #[inline]
    pub fn is_nonblocking(&self) -> bool {
        self.nonblock.load(Ordering::Acquire)
    }

    /// Moves this TCP stream into or out of nonblocking mode.
    ///
    /// This will result in `read`, `write`, `recv` and `send` operations
    /// becoming nonblocking, i.e., immediately returning from their calls.
    /// If the IO operation is successful, `Ok` is returned and no further
    /// action is required. If the IO operation could not be completed and needs
    /// to be retried, an error with kind  [`Err(WouldBlock)`](AxError::WouldBlock) is
    /// returned.
    #[inline]
    pub fn set_nonblocking(&self, nonblocking: bool) {
        self.nonblock.store(nonblocking, Ordering::Release);
    }

    /// Connects to the given address and port, binding an ephemeral port first if needed.
    pub fn connect(&self, remote_addr: SocketAddr) -> AxResult {
        self.connect_interruptible(remote_addr, &mut || false)
    }

    /// Connects, checking for interruption before each blocking retry.
    pub fn connect_interruptible(
        &self,
        remote_addr: SocketAddr,
        interrupted: &mut dyn FnMut() -> bool,
    ) -> AxResult {
        self.connect_with_wait(remote_addr, &mut || {
            if interrupted() {
                Err(AxError::Interrupted)
            } else {
                Ok(())
            }
        })
    }

    /// Checks whether the caller can keep waiting before each blocking retry.
    pub fn connect_with_wait(
        &self,
        remote_addr: SocketAddr,
        check_wait: &mut dyn FnMut() -> AxResult,
    ) -> AxResult {
        let nonblocking = self.is_nonblocking();
        let target = if nonblocking { STATE_CONNECTING_NONBLOCK } else { STATE_CONNECTING };

        loop {
            let expected = if self.get_state() == STATE_CONNECT_FAILED {
                STATE_CONNECT_FAILED
            } else {
                STATE_CLOSED
            };
            match self.start_connect(expected, target, remote_addr) {
                Ok(result) => {
                    result?;
                    break;
                }
                Err(STATE_CLOSED | STATE_CONNECT_FAILED) => continue,
                Err(STATE_CONNECTED) => return Err(AxError::AlreadyConnected),
                Err(STATE_CONNECTING | STATE_CONNECTING_NONBLOCK) => {
                    SOCKET_SET.poll_interfaces();
                    match self.refresh_connect_state()? {
                        STATE_CONNECTED => return Ok(()),
                        STATE_CONNECT_FAILED => {
                            if let Some(error) = self.latched_connect_error() {
                                return Err(error);
                            }
                        }
                        STATE_CLOSED => {}
                        _ => return Err(AxError::ResourceBusy),
                    }
                }
                Err(STATE_BUSY | STATE_BLOCKING_CONNECT_FAILED) => return Err(AxError::ResourceBusy),
                Err(_) => return Err(AxError::InvalidInput),
            }
        }

        if nonblocking {
            // Start NIC progress for the queued SYN before returning to userspace.
            SOCKET_SET.poll_interfaces();
            return Err(AxError::InProgress);
        }

        loop {
            SOCKET_SET.poll_interfaces();
            match self.refresh_connect_state()? {
                STATE_CONNECTED => return Ok(()),
                STATE_BLOCKING_CONNECT_FAILED => {
                    return Err(self.take_latched_error(STATE_BLOCKING_CONNECT_FAILED)
                        .unwrap_or(AxError::BadState));
                }
                STATE_CONNECTING | STATE_BUSY => {
                    // Keep the handshake active when the caller stops waiting.
                    // Its eventual error now belongs to SO_ERROR.
                    if let Err(error) = check_wait() {
                        if self.state
                            .compare_exchange(
                                STATE_CONNECTING,
                                STATE_CONNECTING_NONBLOCK,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            return Err(error);
                        }
                    }
                    axtask::yield_now();
                }
                _ => return Err(AxError::ConnectionRefused),
            }
        }
    }

    /// Copy SO_ERROR while serializing its consumption across descriptor aliases.
    ///
    /// Advance the transport before entering this transaction. The callback
    /// only performs the output operation and does not call back into this socket.
    pub fn copy_connect_error(&self, copyout: &mut dyn FnMut(Option<AxError>) -> bool) -> bool {
        let mut attempt = self.connect_attempt.lock();
        let error = if attempt.asynchronous_failure { attempt.error } else { None };
        if !copyout(error) {
            return false;
        }
        if error.is_some() {
            attempt.error = None;
        }
        true
    }

    /// Binds an unbound TCP socket to a local address and port.
    pub fn bind(&self, local_addr: SocketAddr) -> AxResult {
        self.update_state(STATE_CLOSED, STATE_CLOSED, || {
            let endpoint = sockaddr_to_endpoint(local_addr);
            if !endpoint.addr.is_unspecified() && !ETH0.iface.lock().has_ip_addr(endpoint.addr) {
                return Err(AxError::NoSuchDevice);
            }
            self.reserve_binding(endpoint)?;
            Ok(())
        })
        .unwrap_or(Err(AxError::InvalidInput))
    }

    /// Starts accepting connections on the local address and port.
    pub fn listen(&self) -> AxResult {
        match self.update_state(STATE_CLOSED, STATE_LISTENING, || {
            let endpoint = self.bound_endpoint()?;
            let binding = (*self.binding.lock()).ok_or(AxError::BadState)?;
            let key = LISTEN_TABLE.listen(endpoint)?;
            *self.listener.lock() = Some(key);
            *self.local_addr.lock() = binding;
            debug!("TCP socket listening on {}", endpoint);
            Ok(())
        }) {
            Ok(result) => result,
            Err(STATE_LISTENING) => Ok(()),
            Err(_) => Err(AxError::InvalidInput),
        }
    }

    /// Accepts a new connection.
    ///
    /// This function will block the calling thread until a new TCP connection
    /// is established. When established, a new [`TcpSocket`] is returned.
    ///
    /// It's must be called after [`bind`](Self::bind) and [`listen`](Self::listen).
    pub fn accept(&self) -> AxResult<TcpSocket> {
        self.accept_impl(false)
    }

    /// Attempt one accept without changing the socket's blocking mode.
    pub fn try_accept(&self) -> AxResult<TcpSocket> {
        self.accept_impl(true)
    }

    fn accept_impl(&self, try_once: bool) -> AxResult<TcpSocket> {
        if !self.is_listening() {
            return ax_err!(InvalidInput, "socket accept() failed: not listen");
        }

        let key = self.listener.lock().clone().ok_or(AxError::InvalidInput)?;
        self.block_on(try_once, || {
            let (handle, (local_addr, peer_addr)) = LISTEN_TABLE.accept(&key)?;
            debug!("TCP socket accepted a new connection {}", peer_addr);
            Ok(TcpSocket::new_connected(handle, local_addr, peer_addr))
        })
    }

    /// Close the connection.
    pub fn shutdown(&self) -> AxResult {
        // stream
        self.update_state(STATE_CONNECTED, STATE_CLOSED, || {
            let handle = self.socket_handle()?;
            SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(handle, |socket| {
                debug!("TCP socket {}: shutting down", handle);
                socket.close();
            });
            *self.peer_addr.lock() = UNSPECIFIED_ENDPOINT;
            SOCKET_SET.poll_interfaces();
            Ok(())
        })
        .unwrap_or(Ok(()))?;

        // listener
        self.update_state(STATE_LISTENING, STATE_CLOSED, || {
            let key = self.listener.lock().take();
            if let Some(key) = key {
                LISTEN_TABLE.unlisten(key);
            }
            SOCKET_SET.poll_interfaces();
            Ok(())
        })
        .unwrap_or(Ok(()))?;

        // ignore for other states
        Ok(())
    }

    /// Send FIN after queued data and keep the receive half available.
    pub fn shutdown_write(&self) -> AxResult {
        if self.is_connecting() {
            SOCKET_SET.poll_interfaces();
            self.refresh_connect_state()?;
        }
        let handle = self.socket_handle()?;
        SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(handle, |socket| {
            if !self.is_connected() {
                return Err(AxError::NotConnected);
            }
            self.write_shut.store(true, Ordering::Release);
            socket.close();
            Ok(())
        })?;
        SOCKET_SET.poll_interfaces();
        Ok(())
    }

    /// Receives data from the socket, stores it in the given buffer.
    pub fn recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        self.recv_impl(buf, false)
    }

    /// Attempt one receive without changing the socket's blocking mode.
    pub fn try_recv(&self, buf: &mut [u8]) -> AxResult<usize> {
        self.recv_impl(buf, true)
    }

    fn recv_impl(&self, buf: &mut [u8], try_once: bool) -> AxResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.is_connecting() {
            SOCKET_SET.poll_interfaces();
            if matches!(
                self.refresh_connect_state()?,
                STATE_CONNECTING | STATE_CONNECTING_NONBLOCK | STATE_BUSY
            ) {
                return Err(AxError::WouldBlock);
            }
        }
        if !self.is_connected() {
            return ax_err!(NotConnected, "socket recv() failed");
        }

        let handle = self.socket_handle()?;
        self.block_on(try_once, || {
            SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(handle, |socket| {
                let len = match socket.recv_slice(buf) {
                    Ok(0) => return Err(AxError::WouldBlock),
                    Ok(len) => len,
                    Err(RecvError::Finished) => return Ok(0),
                    Err(RecvError::InvalidState) => {
                        return ax_err!(ConnectionRefused, "socket recv() failed");
                    }
                };
                if socket.may_recv() && !socket.can_recv() {
                    // EOF is still readable. Only rearm on losing data readiness.
                    self.read_epoch.fetch_add(1, Ordering::Release);
                }
                Ok(len)
            })
        })
    }

    /// Transmits data in the given buffer.
    pub fn send(&self, buf: &[u8]) -> AxResult<usize> {
        self.send_impl(buf, false)
    }

    /// Attempts one send without changing the socket's blocking mode.
    pub fn try_send(&self, buf: &[u8]) -> AxResult<usize> {
        self.send_impl(buf, true)
    }

    fn send_impl(&self, buf: &[u8], try_once: bool) -> AxResult<usize> {
        if self.is_connecting() {
            SOCKET_SET.poll_interfaces();
            if matches!(
                self.refresh_connect_state()?,
                STATE_CONNECTING | STATE_CONNECTING_NONBLOCK | STATE_BUSY
            ) {
                return Err(AxError::WouldBlock);
            }
        }
        if !self.is_connected() {
            return ax_err!(NotConnected, "socket send() failed");
        }

        let handle = self.socket_handle()?;
        self.block_on(try_once, || {
            SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(handle, |socket| {
                if self.write_shut.load(Ordering::Acquire) {
                    Err(AxError::BrokenPipe)
                } else if !socket.is_active() || !socket.may_send() {
                    // closed by remote
                    ax_err!(ConnectionReset, "socket send() failed")
                } else if buf.is_empty() {
                    Ok(0)
                } else if socket.can_send() {
                    // connected, and the tx buffer is not full
                    // TODO: use socket.send(|buf| {...})
                    let len = socket
                        .send_slice(buf)
                        .map_err(|_| ax_err_type!(BadState, "socket send() failed"))?;
                    if socket.may_send() && !socket.can_send() {
                        self.write_epoch.fetch_add(1, Ordering::Release);
                    }
                    Ok(len)
                } else {
                    self.write_epoch.fetch_add(1, Ordering::Release);
                    Err(AxError::WouldBlock)
                }
            })
        })
    }

    /// Versions of read drain, write backpressure, and active connection start.
    pub fn readiness_epochs(&self) -> [u64; 3] {
        let read_epoch = match self.listener.lock().as_ref() {
            Some(key) => key.read_epoch(),
            None => self.read_epoch.load(Ordering::Acquire),
        };
        [
            read_epoch,
            self.write_epoch.load(Ordering::Acquire),
            self.connect_epoch.load(Ordering::Acquire),
        ]
    }

    /// Whether the socket is readable or writable.
    pub fn poll(&self) -> AxResult<PollState> {
        match self.refresh_connect_state()? {
            STATE_CONNECTED => self.poll_stream(false),
            STATE_LISTENING => self.poll_listener(),
            STATE_CONNECT_FAILED | STATE_BLOCKING_CONNECT_FAILED => Ok(PollState {
                readable: false,
                writable: true,
            }),
            _ => Ok(PollState {
                readable: false,
                writable: false,
            }),
        }
    }

    /// Sample data readiness, a pending SO_ERROR, and asynchronous failure.
    pub fn poll_with_connect_status(&self) -> AxResult<(PollState, bool, bool)> {
        self.refresh_connect_state()?;
        let state = {
            let attempt = self.connect_attempt.lock();
            let state = self.get_state();
            if attempt.asynchronous_failure {
                // An unsuccessful retry may temporarily own STATE_BUSY. Until
                // a new attempt is published, the old terminal result still applies.
                return Ok((
                    PollState { readable: false, writable: true },
                    attempt.error.is_some(),
                    true,
                ));
            }
            state
        };

        let idle = PollState { readable: false, writable: false };
        let readiness = match state {
            STATE_CONNECTED => self.poll_stream(true)?,
            STATE_LISTENING => match self.poll_listener() {
                // A listener may close between sampling its state and checking its key.
                Err(AxError::InvalidInput) => idle,
                other => other?,
            },
            STATE_BLOCKING_CONNECT_FAILED => PollState { readable: false, writable: true },
            _ => idle,
        };
        Ok((readiness, false, false))
    }

    /// Reports whether TCP_NODELAY disables Nagle's algorithm.
    pub fn nodelay(&self) -> AxResult<bool> {
        if let Some(h) = *self.handle.lock() {
            Ok(SOCKET_SET.with_socket::<tcp::Socket, _, _>(h, |socket| !socket.nagle_enabled()))
        } else {
            ax_err!(NotConnected, "socket is not connected")
        }
    }

    /// TCP_NODELAY disables Nagle's algorithm when set.
    pub fn set_nodelay(&self, nodelay: bool) -> AxResult<()> {
        if let Some(h) = *self.handle.lock() {
            SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(h, |socket| {
                socket.set_nagle_enabled(!nodelay);
            });
            Ok(())
        } else {
            ax_err!(NotConnected, "socket is not connected")
        }
    }

    /// Returns the maximum capacity of the receive buffer in bytes.
    pub fn recv_capacity(&self) -> AxResult<usize> {
        if let Some(h) = *self.handle.lock() {
            Ok(SOCKET_SET.with_socket::<tcp::Socket, _, _>(h, |socket| socket.recv_capacity()))
        } else {
            ax_err!(NotConnected, "socket is not connected")
        }
    }

    /// Returns the maximum capacity of the send buffer in bytes.
    pub fn send_capacity(&self) -> AxResult<usize> {
        if let Some(h) = *self.handle.lock() {
            Ok(SOCKET_SET.with_socket::<tcp::Socket, _, _>(h, |socket| socket.send_capacity()))
        } else {
            ax_err!(NotConnected, "socket is not connected")
        }
    }
}

/// Private methods
impl TcpSocket {
    #[inline]
    fn get_state(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }

    #[inline]
    fn set_state(&self, state: u8) {
        self.state.store(state, Ordering::Release);
    }

    /// Update the state of the socket atomically.
    ///
    /// If the current state is `expect`, it first changes the state to `STATE_BUSY`,
    /// then calls the given function. If the function returns `Ok`, it changes the
    /// state to `new`, otherwise it changes the state back to `expect`.
    ///
    /// It returns `Ok` if the current state is `expect`, otherwise it returns
    /// the current state in `Err`.
    fn update_state<F, T>(&self, expect: u8, new: u8, f: F) -> Result<AxResult<T>, u8>
    where
        F: FnOnce() -> AxResult<T>,
    {
        match self
            .state
            .compare_exchange(expect, STATE_BUSY, Ordering::Acquire, Ordering::Acquire)
        {
            Ok(_) => {
                let res = f();
                if res.is_ok() {
                    self.set_state(new);
                } else {
                    self.set_state(expect);
                }
                Ok(res)
            }
            Err(old) => Err(old),
        }
    }

    #[inline]
    fn is_connecting(&self) -> bool {
        matches!(self.get_state(), STATE_CONNECTING | STATE_CONNECTING_NONBLOCK)
    }

    #[inline]
    fn is_connected(&self) -> bool {
        self.get_state() == STATE_CONNECTED
    }

    /// Whether the socket is accepting connections.
    #[inline]
    pub fn is_listening(&self) -> bool {
        self.get_state() == STATE_LISTENING
    }

    fn socket_handle(&self) -> AxResult<SocketHandle> {
        (*self.handle.lock()).ok_or(AxError::NotConnected)
    }

    fn reserve_binding(&self, mut addr: IpEndpoint) -> AxResult<IpEndpoint> {
        let mut binding = self.binding.lock();
        if binding.is_some() {
            return Err(AxError::InvalidInput);
        }
        let mut ports = BOUND_PORTS.lock();
        if addr.port == 0 {
            addr.port = get_ephemeral_port(&ports)?;
        }
        if !ports.insert(addr.port) {
            return Err(AxError::AddrInUse);
        }
        *binding = Some(addr);
        Ok(addr)
    }

    fn bound_endpoint(&self) -> AxResult<IpListenEndpoint> {
        let binding = *self.binding.lock();
        let local_addr = match binding {
            Some(addr) => addr,
            None => self.reserve_binding(UNSPECIFIED_ENDPOINT)?,
        };
        let addr = (!local_addr.addr.is_unspecified()).then_some(local_addr.addr);
        Ok(IpListenEndpoint { addr, port: local_addr.port })
    }

    fn start_connect(&self, expected: u8, target: u8, remote_addr: SocketAddr) -> Result<AxResult, u8> {
        self.state.compare_exchange(expected, STATE_BUSY, Ordering::Acquire, Ordering::Acquire)?;

        if expected == STATE_CONNECT_FAILED {
            let attempt = self.connect_attempt.lock();
            // Check the latch under ownership of this attempt transition. An
            // earlier read of FAILED may refer to a different attempt.
            if let Some(error) = attempt.error {
                self.set_state(expected);
                return Ok(Err(error));
            }
        }

        let result = (|| {
            let mut endpoint = self.bound_endpoint()?;
            let remote_ip = sockaddr_to_endpoint(remote_addr).addr;
            endpoint.addr = loopback_source(endpoint.addr, remote_ip)?;
            if remote_ip == IPV4_LOOPBACK {
                ETH0.prime_loopback_neighbor(&SOCKET_SET.0);
            }
            let handle = *self.handle.lock().get_or_insert_with(|| {
                SOCKET_SET.add(SocketSetWrapper::new_tcp_socket())
            });
            let mut iface = ETH0.iface.lock();
            let (local_addr, peer_addr) = SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(
                handle,
                |socket| {
                    socket.connect(iface.context(), remote_addr, endpoint)
                        .map_err(|error| match error {
                            ConnectError::InvalidState => AxError::BadState,
                            ConnectError::Unaddressable => AxError::ConnectionRefused,
                        })?;
                    self.write_shut.store(false, Ordering::Release);
                    Ok((socket.local_endpoint().unwrap(), socket.remote_endpoint().unwrap()))
                },
            )?;
            drop(iface);
            *self.local_addr.lock() = local_addr;
            *self.peer_addr.lock() = peer_addr;
            Ok(())
        })();

        if result.is_ok() {
            let mut attempt = self.connect_attempt.lock();
            *attempt = ConnectAttempt {
                deadline_nanos: monotonic_time_nanos().saturating_add(ACTIVE_CONNECT_TIMEOUT_NANOS),
                ..ConnectAttempt::IDLE
            };
            // Publish the epoch and state while holding the attempt lock so a
            // readiness observer cannot pair the old terminal result with this epoch.
            self.connect_epoch.fetch_add(1, Ordering::Release);
            self.set_state(target);
        } else {
            self.set_state(expected);
        }
        Ok(result)
    }

    fn latched_connect_error(&self) -> Option<AxError> {
        let attempt = self.connect_attempt.lock();
        if attempt.asynchronous_failure { attempt.error } else { None }
    }

    fn take_latched_error(&self, expected: u8) -> Option<AxError> {
        let mut attempt = self.connect_attempt.lock();
        if self.get_state() != expected {
            return None;
        }
        let error = attempt.error.take();
        self.set_state(STATE_CLOSED);
        error
    }

    fn refresh_connect_state(&self) -> AxResult<u8> {
        let pending = self.get_state();
        if !matches!(pending, STATE_CONNECTING | STATE_CONNECTING_NONBLOCK) {
            return Ok(pending);
        }

        let handle = self.socket_handle()?;
        if let Err(state) = self.state.compare_exchange(
            pending, STATE_BUSY, Ordering::Acquire, Ordering::Acquire,
        ) {
            return Ok(state);
        }

        let deadline = self.connect_attempt.lock().deadline_nanos;
        let progress = SOCKET_SET.with_socket_mut::<tcp::Socket, _, _>(handle, |socket| {
            match socket.state() {
                State::SynSent | State::SynReceived => {
                    if monotonic_time_nanos() >= deadline {
                        socket.abort();
                        Err(AxError::TimedOut)
                    } else {
                        Ok(false)
                    }
                }
                State::Established | State::CloseWait => Ok(true),
                _ => Err(AxError::ConnectionRefused),
            }
        });
        match progress {
            Ok(false) => {
                self.set_state(pending);
                Ok(pending)
            }
            Ok(true) => {
                let mut attempt = self.connect_attempt.lock();
                *attempt = ConnectAttempt::IDLE;
                self.set_state(STATE_CONNECTED);
                Ok(STATE_CONNECTED)
            }
            Err(error) => {
                let local = (*self.binding.lock()).unwrap_or(UNSPECIFIED_ENDPOINT);
                *self.local_addr.lock() = local;
                *self.peer_addr.lock() = UNSPECIFIED_ENDPOINT;
                let asynchronous_failure = pending == STATE_CONNECTING_NONBLOCK;
                let next = if asynchronous_failure {
                    STATE_CONNECT_FAILED
                } else {
                    STATE_BLOCKING_CONNECT_FAILED
                };
                let mut attempt = self.connect_attempt.lock();
                *attempt = ConnectAttempt { deadline_nanos: 0, error: Some(error), asynchronous_failure };
                self.set_state(next);
                Ok(next)
            }
        }
    }

    /// The remote endpoint sent FIN even if buffered bytes remain readable.
    pub fn peer_read_closed(&self) -> bool {
        if !self.is_connected() { return false; }
        let Ok(handle) = self.socket_handle() else { return false };
        SOCKET_SET.with_socket::<tcp::Socket, _, _>(handle, |sock| {
            matches!(sock.state(), tcp::State::CloseWait | tcp::State::LastAck
                | tcp::State::Closing | tcp::State::TimeWait | tcp::State::Closed)
        })
    }

    fn poll_stream(&self, require_connected: bool) -> AxResult<PollState> {
        let handle = self.socket_handle()?;
        SOCKET_SET.with_socket::<tcp::Socket, _, _>(handle, |socket| {
            if require_connected && !self.is_connected() {
                return Ok(PollState { readable: false, writable: false });
            }
            Ok(PollState {
                readable: !socket.may_recv() || socket.can_recv(),
                writable: !socket.may_send() || socket.can_send(),
            })
        })
    }

    fn poll_listener(&self) -> AxResult<PollState> {
        let key = self.listener.lock().clone().ok_or(AxError::InvalidInput)?;
        Ok(PollState {
            readable: LISTEN_TABLE.can_accept(&key)?,
            writable: false,
        })
    }

    /// Block the current thread until the given function completes or fails.
    ///
    /// If the socket is non-blocking, it calls the function once and returns
    /// immediately. Otherwise, it may call the function multiple times if it
    /// returns [`Err(WouldBlock)`](AxError::WouldBlock).
    fn block_on<F, T>(&self, try_once: bool, mut f: F) -> AxResult<T>
    where
        F: FnMut() -> AxResult<T>,
    {
        if try_once || self.is_nonblocking() {
            SOCKET_SET.poll_interfaces();
            f()
        } else {
            loop {
                SOCKET_SET.poll_interfaces();
                match f() {
                    Ok(t) => return Ok(t),
                    Err(AxError::WouldBlock) => axtask::yield_now(),
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

impl Drop for TcpSocket {
    fn drop(&mut self) {
        self.shutdown().ok();
        let bound_port = self.binding.get_mut().take().map(|endpoint| endpoint.port);
        if let Some(handle) = self.handle.get_mut().take() {
            SOCKET_SET.release_tcp_stream(handle, bound_port);
        } else if let Some(port) = bound_port {
            release_bound_port(port);
        }
    }
}

pub(super) fn release_bound_port(port: u16) {
    BOUND_PORTS.lock().remove(&port);
}

fn get_ephemeral_port(ports: &BTreeSet<u16>) -> AxResult<u16> {
    const PORT_START: u16 = 0xc000;
    const PORT_END: u16 = 0xffff;
    static CURR: Mutex<u16> = Mutex::new(PORT_START);

    let mut curr = CURR.lock();
    let mut tries = 0;
    while tries <= PORT_END - PORT_START {
        let port = *curr;
        if *curr == PORT_END {
            *curr = PORT_START;
        } else {
            *curr += 1;
        }
        if !ports.contains(&port) {
            return Ok(port);
        }
        tries += 1;
    }
    ax_err!(AddrInUse, "no avaliable ports!")
}
