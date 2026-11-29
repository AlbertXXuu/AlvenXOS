mod addr;
mod bench;
mod dns;
mod listen_table;
mod tcp;
mod udp;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::ops::DerefMut;
use core::sync::atomic::{AtomicBool, Ordering};

use axdriver::prelude::*;
use axdriver_net::DevError;
use axhal::time::{NANOS_PER_MICROS, wall_time_nanos};
use axsync::Mutex;
use lazyinit::LazyInit;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{self, AnySocket};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

use self::listen_table::ListenTable;

pub use self::dns::dns_query;
pub use self::tcp::TcpSocket;
pub use self::udp::UdpSocket;

macro_rules! env_or_default {
    ($key:literal) => {
        match option_env!($key) {
            Some(val) => val,
            None => "",
        }
    };
}

const IP: &str = env_or_default!("AX_IP");
const GATEWAY: &str = env_or_default!("AX_GW");
const DNS_SEVER: &str = "8.8.8.8";
const IP_PREFIX: u8 = 24;

const STANDARD_MTU: usize = 1500;

const RANDOM_SEED: u64 = 0xA2CE_05A2_CE05_A2CE;

const TCP_RX_BUF_LEN: usize = 64 * 1024;
const TCP_TX_BUF_LEN: usize = 64 * 1024;
const UDP_RX_BUF_LEN: usize = 64 * 1024;
const UDP_TX_BUF_LEN: usize = 64 * 1024;
const LISTEN_QUEUE_SIZE: usize = 512;

/// How many received frames one poll cycle may pull out of the NIC before
/// handing them to smoltcp.
///
/// The frames are copied into [`DeviceWrapper::rx_queue`], so this bounds both
/// the memory a poll cycle can pin and how long a single poll may take.
const RX_PREFETCH_MAX: usize = 64;

static LISTEN_TABLE: LazyInit<ListenTable> = LazyInit::new();
static SOCKET_SET: LazyInit<SocketSetWrapper> = LazyInit::new();
static ETH0: LazyInit<InterfaceWrapper> = LazyInit::new();

/// Set by [`init`] once `ETH0`/`SOCKET_SET`/`LISTEN_TABLE` are usable.
///
/// `LazyInit` panics when dereferenced before `init_once`, so every accessor
/// that may be called *before* the network stack is up (e.g. a kernel shell
/// printing the device list) has to check this flag first.
static NIC_READY: AtomicBool = AtomicBool::new(false);

struct SocketSetWrapper<'a>(Mutex<SocketSet<'a>>);

struct DeviceWrapper {
    inner: RefCell<AxNetDevice>, // use `RefCell` is enough since it's wrapped in `Mutex` in `InterfaceWrapper`.
    /// Frames that were already taken out of the NIC but not yet handed to
    /// smoltcp.
    ///
    /// They are *copies*: the driver's buffer is recycled as soon as the frame
    /// has been copied, so the NIC ring never stays pinned behind a packet that
    /// smoltcp has not looked at yet.
    ///
    /// The extra hop exists because smoltcp has no accept queue. A connection
    /// to a listening port is only picked up if a `tcp::Socket` is already
    /// listening in the socket set by the time the SYN is processed, and
    /// creating that socket needs `&mut SocketSet` -- which `iface.poll()` holds
    /// for its whole run. Draining the NIC *before* `iface.poll()` (see
    /// [`InterfaceWrapper::poll`]) gives us the socket set at a point where we
    /// can still add to it.
    rx_queue: VecDeque<Vec<u8>>,
}

struct InterfaceWrapper {
    name: &'static str,
    ether_addr: EthernetAddress,
    dev: Mutex<DeviceWrapper>,
    iface: Mutex<Interface>,
}

impl<'a> SocketSetWrapper<'a> {
    fn new() -> Self {
        Self(Mutex::new(SocketSet::new(vec![])))
    }

    pub fn new_tcp_socket() -> socket::tcp::Socket<'a> {
        let tcp_rx_buffer = socket::tcp::SocketBuffer::new(vec![0; TCP_RX_BUF_LEN]);
        let tcp_tx_buffer = socket::tcp::SocketBuffer::new(vec![0; TCP_TX_BUF_LEN]);
        socket::tcp::Socket::new(tcp_rx_buffer, tcp_tx_buffer)
    }

    pub fn new_udp_socket() -> socket::udp::Socket<'a> {
        let udp_rx_buffer = socket::udp::PacketBuffer::new(
            vec![socket::udp::PacketMetadata::EMPTY; 8],
            vec![0; UDP_RX_BUF_LEN],
        );
        let udp_tx_buffer = socket::udp::PacketBuffer::new(
            vec![socket::udp::PacketMetadata::EMPTY; 8],
            vec![0; UDP_TX_BUF_LEN],
        );
        socket::udp::Socket::new(udp_rx_buffer, udp_tx_buffer)
    }

    pub fn new_dns_socket() -> socket::dns::Socket<'a> {
        let server_addr = DNS_SEVER.parse().expect("invalid DNS server address");
        socket::dns::Socket::new(&[server_addr], vec![])
    }

    pub fn add<T: AnySocket<'a>>(&self, socket: T) -> SocketHandle {
        let handle = self.0.lock().add(socket);
        debug!("socket {}: created", handle);
        handle
    }

    pub fn with_socket<T: AnySocket<'a>, R, F>(&self, handle: SocketHandle, f: F) -> R
    where
        F: FnOnce(&T) -> R,
    {
        let set = self.0.lock();
        let socket = set.get(handle);
        f(socket)
    }

    pub fn with_socket_mut<T: AnySocket<'a>, R, F>(&self, handle: SocketHandle, f: F) -> R
    where
        F: FnOnce(&mut T) -> R,
    {
        let mut set = self.0.lock();
        let socket = set.get_mut(handle);
        f(socket)
    }

    pub fn poll_interfaces(&self) {
        ETH0.poll(&self.0);
    }

    pub fn remove(&self, handle: SocketHandle) {
        self.0.lock().remove(handle);
        debug!("socket {}: destroyed", handle);
    }
}

impl InterfaceWrapper {
    fn new(name: &'static str, dev: AxNetDevice, ether_addr: EthernetAddress) -> Self {
        let mut config = Config::new(HardwareAddress::Ethernet(ether_addr));
        config.random_seed = RANDOM_SEED;

        let mut dev = DeviceWrapper::new(dev);
        let iface = Mutex::new(Interface::new(config, &mut dev, Self::current_time()));
        Self {
            name,
            ether_addr,
            dev: Mutex::new(dev),
            iface,
        }
    }

    fn current_time() -> Instant {
        Instant::from_micros_const((wall_time_nanos() / NANOS_PER_MICROS) as i64)
    }

    pub fn name(&self) -> &str {
        self.name
    }

    pub fn ethernet_address(&self) -> EthernetAddress {
        self.ether_addr
    }

    /// The first IPv4 address configured on this interface, if any.
    ///
    /// `axnet` always configures one (`AX_IP`, defaulting to
    /// `10.0.2.15/24`), but the accessor stays fallible so that a future
    /// DHCP-configured interface does not have to change its signature.
    pub fn ipv4_addr(&self) -> Option<[u8; 4]> {
        let iface = self.iface.lock();
        iface.ip_addrs().iter().find_map(|cidr| match cidr.address() {
            IpAddress::Ipv4(v4) => Some(v4.octets()),
            _ => None,
        })
    }

    pub fn setup_ip_addr(&self, ip: IpAddress, prefix_len: u8) {
        let mut iface = self.iface.lock();
        iface.update_ip_addrs(|ip_addrs| {
            ip_addrs.push(IpCidr::new(ip, prefix_len)).unwrap();
        });
    }

    pub fn setup_gateway(&self, gateway: IpAddress) {
        let mut iface = self.iface.lock();
        match gateway {
            IpAddress::Ipv4(v4) => iface.routes_mut().add_default_ipv4_route(v4).unwrap(),
            IpAddress::Ipv6(v6) => iface.routes_mut().add_default_ipv6_route(v6).unwrap(),
        };
    }

    pub fn poll(&self, sockets: &Mutex<SocketSet>) {
        let mut dev = self.dev.lock();
        let mut iface = self.iface.lock();
        let mut sockets = sockets.lock();
        let timestamp = Self::current_time();

        // Take everything the NIC has buffered *before* letting smoltcp run:
        // a SYN for a listening port needs a listening `tcp::Socket` in the set
        // when the frame is processed, and `iface.poll()` keeps the whole set
        // borrowed until it returns. Anything that arrives while we are inside
        // `iface.poll()` is simply handled by the next call.
        dev.pump_rx(|frame| {
            if let Err(e) = snoop_tcp_packet(frame, &mut sockets) {
                trace!("snoop_tcp_packet: {:?}", e);
            }
        });

        iface.poll(timestamp, dev.deref_mut(), &mut sockets);
    }
}

impl DeviceWrapper {
    fn new(inner: AxNetDevice) -> Self {
        Self {
            inner: RefCell::new(inner),
            rx_queue: VecDeque::new(),
        }
    }

    /// Move every frame the NIC has queued into [`Self::rx_queue`], calling
    /// `on_frame` on each one before it is queued.
    ///
    /// `on_frame` runs while the socket set is *not* borrowed by smoltcp, which
    /// is what lets the caller register a listening socket for a new connection
    /// (see [`snoop_tcp_packet`]).
    fn pump_rx<F>(&mut self, mut on_frame: F)
    where
        F: FnMut(&[u8]),
    {
        let mut dev = self.inner.borrow_mut();
        if let Err(e) = dev.recycle_tx_buffers() {
            warn!("recycle_tx_buffers failed: {:?}", e);
            return;
        }
        while self.rx_queue.len() < RX_PREFETCH_MAX {
            match dev.receive() {
                Ok(buf) => {
                    on_frame(buf.packet());
                    self.rx_queue.push_back(buf.packet().to_vec());
                    if let Err(e) = dev.recycle_rx_buffer(buf) {
                        warn!("recycle_rx_buffer failed: {:?}", e);
                    }
                }
                Err(DevError::Again) => break,
                Err(e) => {
                    warn!("receive failed: {:?}", e);
                    break;
                }
            }
        }
    }
}

impl Device for DeviceWrapper {
    type RxToken<'a>
        = AxNetRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = AxNetTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        {
            let dev = self.inner.borrow();
            // Receiving a frame is only useful if the answer (an ACK, a SYN-ACK,
            // ...) can be put on the wire, so refuse the packet otherwise. It
            // stays queued until the next poll.
            if !dev.can_transmit() {
                return None;
            }
        }
        // Frames are queued by `pump_rx()` before `iface.poll()` starts; there is
        // deliberately no fallback to the driver here, so that every frame has
        // been snooped exactly once.
        let buf = self.rx_queue.pop_front()?;
        Some((AxNetRxToken(buf), AxNetTxToken(&self.inner)))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        let mut dev = self.inner.borrow_mut();
        if let Err(e) = dev.recycle_tx_buffers() {
            warn!("recycle_tx_buffers failed: {:?}", e);
            return None;
        }
        if dev.can_transmit() {
            Some(AxNetTxToken(&self.inner))
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = None;
        caps.medium = Medium::Ethernet;
        caps
    }
}

/// A received frame, already copied out of the NIC's buffer.
struct AxNetRxToken(Vec<u8>);
struct AxNetTxToken<'a>(&'a RefCell<AxNetDevice>);

impl RxToken for AxNetRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        trace!("RECV {} bytes: {:02X?}", self.0.len(), self.0);
        f(&self.0)
    }
}

impl TxToken for AxNetTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut dev = self.0.borrow_mut();
        let mut tx_buf = dev.alloc_tx_buffer(len).unwrap();
        let ret = f(tx_buf.packet_mut());
        trace!("SEND {} bytes: {:02X?}", len, tx_buf.packet());
        dev.transmit(tx_buf).unwrap();
        ret
    }
}

/// Look at a received frame and, if it opens a TCP connection to a port we are
/// listening on, create the `tcp::Socket` that will complete the handshake.
///
/// This is what makes `accept()` work at all: smoltcp keeps no accept queue of
/// its own, so the only way a SYN can be answered is for a listening socket to
/// already exist in `sockets` when the frame is processed. The frame is only
/// inspected here -- it is handed to smoltcp unchanged afterwards.
///
/// Only IPv4-over-Ethernet is snooped. IPv6 connections are not accepted by
/// this stack (the TCP listen path is IPv4 only), and non-TCP frames need no
/// bookkeeping.
fn snoop_tcp_packet(buf: &[u8], sockets: &mut SocketSet<'_>) -> Result<(), smoltcp::wire::Error> {
    use smoltcp::wire::{EthernetFrame, IpEndpoint, IpProtocol, Ipv4Packet, TcpPacket};

    let ether_frame = EthernetFrame::new_checked(buf)?;
    let ipv4_packet = Ipv4Packet::new_checked(ether_frame.payload())?;

    if ipv4_packet.next_header() == IpProtocol::Tcp {
        let tcp_packet = TcpPacket::new_checked(ipv4_packet.payload())?;
        let src_addr = IpEndpoint::new(ipv4_packet.src_addr().into(), tcp_packet.src_port());
        let dst_addr = IpEndpoint::new(ipv4_packet.dst_addr().into(), tcp_packet.dst_port());
        let is_first = tcp_packet.syn() && !tcp_packet.ack();
        if is_first {
            // create a socket for the first incoming TCP packet, as the later accept() returns.
            LISTEN_TABLE.incoming_tcp_packet(src_addr, dst_addr, sockets);
        }
    }
    Ok(())
}

/// Poll the network stack.
///
/// It may receive packets from the NIC and process them, and transmit queued
/// packets to the NIC.
pub fn poll_interfaces() {
    SOCKET_SET.poll_interfaces();
}

/// Describes the NIC currently driving the stack.
///
/// Returns `(name, mac, ipv4)` where `ipv4` is the configured address, or
/// `None` when the network stack has not been initialized (no NIC was probed,
/// or `init_network` has not run yet). This is what a device registry such as
/// `/proc/devices` or `/sys/class/net/eth0/{address,address_mac}` is built
/// from, and it is read-only on purpose: the stack itself owns the addresses.
pub fn device_info() -> Option<(String, [u8; 6], Option<[u8; 4]>)> {
    if !NIC_READY.load(Ordering::Acquire) {
        return None;
    }
    Some((
        String::from(ETH0.name()),
        ETH0.ethernet_address().0,
        ETH0.ipv4_addr(),
    ))
}

/// Benchmark raw socket transmit bandwidth.
pub fn bench_transmit() {
    ETH0.dev.lock().bench_transmit_bandwidth();
}

/// Benchmark raw socket receive bandwidth.
pub fn bench_receive() {
    ETH0.dev.lock().bench_receive_bandwidth();
}

pub(crate) fn init(net_dev: AxNetDevice) {
    let ether_addr = EthernetAddress(net_dev.mac_address().0);
    let eth0 = InterfaceWrapper::new("eth0", net_dev, ether_addr);

    let ip = IP.parse().expect("invalid IP address");
    let gateway = GATEWAY.parse().expect("invalid gateway IP address");
    eth0.setup_ip_addr(ip, IP_PREFIX);
    eth0.setup_gateway(gateway);

    ETH0.init_once(eth0);
    SOCKET_SET.init_once(SocketSetWrapper::new());
    LISTEN_TABLE.init_once(ListenTable::new());
    // Publish the interface *after* every static it refers to is initialized,
    // so `device_info()` can never observe a half-initialized stack.
    NIC_READY.store(true, Ordering::Release);

    info!("created net interface {:?}:", ETH0.name());
    info!("  ether:    {}", ETH0.ethernet_address());
    info!("  ip:       {}/{}", ip, IP_PREFIX);
    info!("  gateway:  {}", gateway);
}
