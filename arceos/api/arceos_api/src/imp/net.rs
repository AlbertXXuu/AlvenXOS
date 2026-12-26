use crate::io::AxPollState;
use axerrno::{AxError, AxResult};
use axnet::{UdpSocket, TcpSocket};
use core::net::{IpAddr, SocketAddr};

/// A handle to a TCP socket.
pub struct AxTcpSocketHandle(TcpSocket);

/// A handle to a UDP socket.
pub struct AxUdpSocketHandle(UdpSocket);

////////////////////////////////////////////////////////////////////////////////
// TCP socket
////////////////////////////////////////////////////////////////////////////////

pub fn ax_tcp_socket() -> AxTcpSocketHandle {
    AxTcpSocketHandle(TcpSocket::new())
}

pub fn ax_tcp_socket_addr(socket: &AxTcpSocketHandle) -> AxResult<SocketAddr> {
    socket.0.local_addr()
}

pub fn ax_tcp_peer_addr(socket: &AxTcpSocketHandle) -> AxResult<SocketAddr> {
    socket.0.peer_addr()
}

pub fn ax_tcp_set_nonblocking(socket: &AxTcpSocketHandle, nonblocking: bool) -> AxResult {
    socket.0.set_nonblocking(nonblocking);
    Ok(())
}

pub fn ax_tcp_is_nonblocking(socket: &AxTcpSocketHandle) -> bool {
    socket.0.is_nonblocking()
}

pub fn ax_tcp_set_nodelay(socket: &AxTcpSocketHandle, nodelay: bool) -> AxResult {
    socket.0.set_nodelay(nodelay)
}

pub fn ax_tcp_nodelay(socket: &AxTcpSocketHandle) -> AxResult<bool> {
    socket.0.nodelay()
}

pub fn ax_tcp_is_listening(socket: &AxTcpSocketHandle) -> bool {
    socket.0.is_listening()
}

pub fn ax_tcp_connect(socket: &AxTcpSocketHandle, addr: SocketAddr) -> AxResult {
    socket.0.connect(addr)
}

pub fn ax_tcp_connect_interruptible(
    socket: &AxTcpSocketHandle,
    addr: SocketAddr,
    interrupted: &mut dyn FnMut() -> bool,
) -> AxResult {
    socket.0.connect_interruptible(addr, interrupted)
}

pub fn ax_tcp_connect_with_wait(
    socket: &AxTcpSocketHandle,
    addr: SocketAddr,
    check_wait: &mut dyn FnMut() -> AxResult,
) -> AxResult {
    socket.0.connect_with_wait(addr, check_wait)
}

pub fn ax_tcp_bind(socket: &AxTcpSocketHandle, addr: SocketAddr) -> AxResult {
    socket.0.bind(addr)
}

pub fn ax_tcp_listen(socket: &AxTcpSocketHandle, _backlog: usize) -> AxResult {
    socket.0.listen()
}

pub fn ax_tcp_accept(socket: &AxTcpSocketHandle) -> AxResult<(AxTcpSocketHandle, SocketAddr)> {
    let new_sock = socket.0.accept()?;
    let addr = new_sock.peer_addr()?;
    Ok((AxTcpSocketHandle(new_sock), addr))
}

pub fn ax_tcp_try_accept(socket: &AxTcpSocketHandle) -> AxResult<(AxTcpSocketHandle, SocketAddr)> {
    let new_sock = socket.0.try_accept()?;
    let addr = new_sock.peer_addr()?;
    Ok((AxTcpSocketHandle(new_sock), addr))
}

pub fn ax_tcp_send(socket: &AxTcpSocketHandle, buf: &[u8]) -> AxResult<usize> {
    socket.0.send(buf)
}

pub fn ax_tcp_try_send(socket: &AxTcpSocketHandle, buf: &[u8]) -> AxResult<usize> {
    socket.0.try_send(buf)
}

pub fn ax_tcp_recv(socket: &AxTcpSocketHandle, buf: &mut [u8]) -> AxResult<usize> {
    socket.0.recv(buf)
}

pub fn ax_tcp_try_recv(socket: &AxTcpSocketHandle, buf: &mut [u8]) -> AxResult<usize> {
    socket.0.try_recv(buf)
}

pub fn ax_tcp_poll(socket: &AxTcpSocketHandle) -> AxResult<AxPollState> {
    socket.0.poll()
}

pub fn ax_tcp_peer_read_closed(socket: &AxTcpSocketHandle) -> bool {
    socket.0.peer_read_closed()
}

pub fn ax_tcp_poll_with_connect_status(socket: &AxTcpSocketHandle) -> AxResult<(AxPollState, bool, bool)> {
    socket.0.poll_with_connect_status()
}

pub fn ax_tcp_readiness_epochs(socket: &AxTcpSocketHandle) -> [u64; 3] {
    socket.0.readiness_epochs()
}

pub fn ax_tcp_copy_connect_error(
    socket: &AxTcpSocketHandle,
    copyout: &mut dyn FnMut(Option<AxError>) -> bool,
) -> bool {
    socket.0.copy_connect_error(copyout)
}

pub fn ax_tcp_shutdown(socket: &AxTcpSocketHandle) -> AxResult {
    socket.0.shutdown()
}

pub fn ax_tcp_shutdown_write(socket: &AxTcpSocketHandle) -> AxResult {
    socket.0.shutdown_write()
}

////////////////////////////////////////////////////////////////////////////////
// UDP socket
////////////////////////////////////////////////////////////////////////////////

pub fn ax_udp_socket() -> AxUdpSocketHandle {
    AxUdpSocketHandle(UdpSocket::new())
}

pub fn ax_udp_socket_addr(socket: &AxUdpSocketHandle) -> AxResult<SocketAddr> {
    socket.0.local_addr()
}

pub fn ax_udp_peer_addr(socket: &AxUdpSocketHandle) -> AxResult<SocketAddr> {
    socket.0.peer_addr()
}

pub fn ax_udp_set_nonblocking(socket: &AxUdpSocketHandle, nonblocking: bool) -> AxResult {
    socket.0.set_nonblocking(nonblocking);
    Ok(())
}

pub fn ax_udp_is_nonblocking(socket: &AxUdpSocketHandle) -> bool {
    socket.0.is_nonblocking()
}

pub fn ax_udp_reuse_addr(socket: &AxUdpSocketHandle) -> bool {
    socket.0.reuse_addr()
}

pub fn ax_udp_set_reuse_addr(socket: &AxUdpSocketHandle, enabled: bool) -> AxResult {
    socket.0.set_reuse_addr(enabled)
}

pub fn ax_udp_bind(socket: &AxUdpSocketHandle, addr: SocketAddr) -> AxResult {
    socket.0.bind(addr)
}

pub fn ax_udp_recv_from(socket: &AxUdpSocketHandle, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
    socket.0.recv_from(buf)
}

pub fn ax_udp_peek_from(socket: &AxUdpSocketHandle, buf: &mut [u8]) -> AxResult<(usize, SocketAddr)> {
    socket.0.peek_from(buf)
}

pub fn ax_udp_try_recv_from(
    socket: &AxUdpSocketHandle,
    buf: &mut [u8],
    peek: bool,
) -> AxResult<(usize, SocketAddr)> {
    socket.0.try_recv_from(buf, peek)
}

pub fn ax_udp_send_to(socket: &AxUdpSocketHandle, buf: &[u8], addr: SocketAddr) -> AxResult<usize> {
    socket.0.send_to(buf, addr)
}

pub fn ax_udp_try_send_to(
    socket: &AxUdpSocketHandle,
    buf: &[u8],
    addr: SocketAddr,
) -> AxResult<usize> {
    socket.0.try_send_to(buf, addr)
}

pub fn ax_udp_connect(socket: &AxUdpSocketHandle, addr: SocketAddr) -> AxResult {
    socket.0.connect(addr)
}

pub fn ax_udp_send(socket: &AxUdpSocketHandle, buf: &[u8]) -> AxResult<usize> {
    socket.0.send(buf)
}

pub fn ax_udp_try_send(socket: &AxUdpSocketHandle, buf: &[u8]) -> AxResult<usize> {
    socket.0.try_send(buf)
}

pub fn ax_udp_recv(socket: &AxUdpSocketHandle, buf: &mut [u8]) -> AxResult<usize> {
    socket.0.recv(buf)
}

pub fn ax_udp_poll(socket: &AxUdpSocketHandle) -> AxResult<AxPollState> {
    socket.0.poll()
}

pub fn ax_udp_readiness_epochs(socket: &AxUdpSocketHandle) -> [u64; 3] {
    socket.0.readiness_epochs()
}

////////////////////////////////////////////////////////////////////////////////
// Miscellaneous
////////////////////////////////////////////////////////////////////////////////

pub fn ax_dns_query(domain_name: &str) -> AxResult<alloc::vec::Vec<IpAddr>> {
    axnet::dns_query(domain_name)
}

pub fn ax_poll_interfaces() -> AxResult {
    axnet::poll_interfaces();
    Ok(())
}
