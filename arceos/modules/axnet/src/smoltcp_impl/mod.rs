mod addr;
mod bench;
mod dns;
mod listen_table;
mod loopback;
mod tcp;
mod udp;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::net::Ipv4Addr;
use core::ops::DerefMut;
use core::sync::atomic::{AtomicBool, Ordering};

use axdriver::prelude::*;
use axdriver_net::{DevError, NetBufPtr};
use axhal::time::{NANOS_PER_MICROS, wall_time_nanos};
use axsync::Mutex;
use lazyinit::LazyInit;
use smoltcp::iface::{Config, Interface, PollIngressSingleResult, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{self, AnySocket};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

use self::addr::IPV4_LOOPBACK;
use self::listen_table::ListenTable;
use self::loopback::FrameRoute;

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
const ETHERNET_FRAME_MTU: usize = STANDARD_MTU + 14;

const RANDOM_SEED: u64 = 0xA2CE_05A2_CE05_A2CE;

const TCP_RX_BUF_LEN: usize = 64 * 1024;
const TCP_TX_BUF_LEN: usize = 64 * 1024;
const UDP_RX_BUF_LEN: usize = 64 * 1024;
const UDP_TX_BUF_LEN: usize = 64 * 1024;
const LISTEN_QUEUE_SIZE: usize = 16;
const INGRESS_BUDGET: usize = 64;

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

// A closed user descriptor no longer owns its stream, but TCP must continue
// sending the accepted bytes and complete its FIN handshake.
const MAX_CLOSING_TCP_SOCKETS: usize = 128;
const TCP_CLOSE_LIMIT: Duration = Duration::from_secs(30);
struct ClosingTcpStream {
    handle: SocketHandle,
    expires: Instant,
    bound_port: Option<u16>,
}

static CLOSING_TCP: Mutex<VecDeque<ClosingTcpStream>> = Mutex::new(VecDeque::new());

struct DeviceWrapper {
    inner: RefCell<AxNetDevice>, // use `RefCell` is enough since it's wrapped in `Mutex` in `InterfaceWrapper`.
    loopback: RefCell<VecDeque<Vec<u8>>>,
    prefer_loopback: bool,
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
        for port in ETH0.poll(&self.0) {
            tcp::release_bound_port(port);
        }
    }

    fn release_tcp_stream(&self, handle: SocketHandle, bound_port: Option<u16>) {
        use socket::tcp::State;
        let released_port = {
            let mut sockets = self.0.lock();
            let socket = sockets.get_mut::<socket::tcp::Socket>(handle);
            socket.close();
            if matches!(
                socket.state(),
                State::Closed | State::Listen | State::SynSent | State::SynReceived
            ) {
                sockets.remove(handle);
                bound_port
            } else {
                let mut closing = CLOSING_TCP.lock();
                let retired_port = if closing.len() == MAX_CLOSING_TCP_SOCKETS {
                    let oldest = closing.pop_front().unwrap();
                    sockets.remove(oldest.handle);
                    oldest.bound_port
                } else {
                    None
                };
                closing.push_back(ClosingTcpStream {
                    handle,
                    expires: InterfaceWrapper::current_time() + TCP_CLOSE_LIMIT,
                    bound_port,
                });
                retired_port
            }
        };
        if let Some(port) = released_port {
            tcp::release_bound_port(port);
        }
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

    fn prime_loopback_neighbor(&self, sockets: &Mutex<SocketSet>) {
        let mut dev = self.dev.lock();
        let mut iface = self.iface.lock();
        let mut sockets = sockets.lock();

        // The local address needs no discovery. Teach smoltcp the mapping via
        // local ingress so a recent Ethernet ARP miss cannot delay the SYN.
        dev.loopback
            .get_mut()
            .push_front(loopback::arp_reply(self.ether_addr, Ipv4Addr::LOCALHOST));
        dev.prefer_loopback = true;
        iface.poll_ingress_single(Self::current_time(), dev.deref_mut(), &mut sockets);
    }

    pub fn poll(&self, sockets: &Mutex<SocketSet>) -> Vec<u16> {
        let mut dev = self.dev.lock();
        let mut iface = self.iface.lock();
        // Socket operations acquire the UDP registry before the socket set.
        let mut udp_ports = udp::UDP_PORTS.lock();
        let mut sockets = sockets.lock();
        let timestamp = Self::current_time();
        LISTEN_TABLE.maintain(&mut sockets);
        for _ in 0..INGRESS_BUDGET {
            match iface.poll_ingress_single(timestamp, dev.deref_mut(), &mut sockets) {
                PollIngressSingleResult::None => break,
                PollIngressSingleResult::PacketProcessed => {}
                PollIngressSingleResult::SocketStateChanged => {
                    // Route each received datagram before a following frame
                    // can exhaust its native port queue. smoltcp handles
                    // frame parsing and reassembly before this result.
                    for port in udp_ports.values_mut() {
                        port.receive_pending(&mut sockets, iface.ip_addrs());
                    }
                    // A passive socket may have consumed a SYN. Replenish it
                    // before processing further frames for the same endpoint.
                    LISTEN_TABLE.maintain(&mut sockets);
                }
            }
        }
        drop(udp_ports);
        iface.poll_egress(timestamp, dev.deref_mut(), &mut sockets);
        LISTEN_TABLE.maintain(&mut sockets);
        let mut retired_ports = Vec::new();
        CLOSING_TCP.lock().retain(|closing| {
            if timestamp >= closing.expires
                || sockets.get::<socket::tcp::Socket>(closing.handle).state()
                    == socket::tcp::State::Closed
            {
                sockets.remove(closing.handle);
                retired_ports.extend(closing.bound_port);
                false
            } else {
                true
            }
        });
        retired_ports
    }
}

impl DeviceWrapper {
    fn new(inner: AxNetDevice) -> Self {
        Self {
            inner: RefCell::new(inner),
            loopback: RefCell::new(VecDeque::new()),
            prefer_loopback: true,
        }
    }

    fn receive_ethernet(&self) -> Option<RxFrame> {
        let mut dev = self.inner.borrow_mut();
        if let Err(err) = dev.recycle_tx_buffers() {
            warn!("recycle_tx_buffers failed: {:?}", err);
            return None;
        }
        if !dev.can_transmit() {
            return None;
        }
        let buf = match dev.receive() {
            Ok(buf) => buf,
            Err(err) => {
                if !matches!(err, DevError::Again) {
                    warn!("receive failed: {:?}", err);
                }
                return None;
            }
        };
        if matches!(FrameRoute::for_frame(buf.packet()), FrameRoute::Ethernet) {
            return Some(RxFrame::Ethernet(buf));
        }
        if let Err(err) = dev.recycle_rx_buffer(buf) {
            warn!("recycle_rx_buffer failed: {:?}", err);
        }
        None
    }
}

impl Device for DeviceWrapper {
    type RxToken<'a>
        = AxNetRxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = AxNetTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = if self.prefer_loopback {
            self.loopback
                .get_mut()
                .pop_front()
                .map(RxFrame::Loopback)
                .or_else(|| self.receive_ethernet())
        } else {
            self.receive_ethernet()
                .or_else(|| self.loopback.get_mut().pop_front().map(RxFrame::Loopback))
        }?;
        self.prefer_loopback = matches!(frame, RxFrame::Ethernet(_));
        Some((AxNetRxToken(&self.inner, frame), AxNetTxToken(self)))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        let mut dev = self.inner.borrow_mut();
        if let Err(e) = dev.recycle_tx_buffers() {
            warn!("recycle_tx_buffers failed: {:?}", e);
            return None;
        }
        if dev.can_transmit() {
            Some(AxNetTxToken(self))
        } else {
            None
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = ETHERNET_FRAME_MTU;
        caps.max_burst_size = None;
        caps.medium = Medium::Ethernet;
        caps
    }
}

enum RxFrame {
    Ethernet(NetBufPtr),
    Loopback(Vec<u8>),
}

struct AxNetRxToken<'a>(&'a RefCell<AxNetDevice>, RxFrame);
struct AxNetTxToken<'a>(&'a DeviceWrapper);

impl RxToken for AxNetRxToken<'_> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        let rx_buf = match self.1 {
            RxFrame::Loopback(bytes) => return f(&bytes),
            RxFrame::Ethernet(buf) => buf,
        };
        trace!(
            "RECV {} bytes: {:02X?}",
            rx_buf.packet_len(),
            rx_buf.packet()
        );
        let result = f(rx_buf.packet());
        if let Err(error) = self.0.borrow_mut().recycle_rx_buffer(rx_buf) {
            warn!("recycle_rx_buffer failed: {:?}", error);
        }
        result
    }
}

impl TxToken for AxNetTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut packet = [0; ETHERNET_FRAME_MTU];
        let bytes = &mut packet[..len];
        let ret = f(bytes);
        let route = FrameRoute::for_frame(bytes);
        if matches!(route, FrameRoute::Ethernet) {
            let mut dev = self.0.inner.borrow_mut();
            if dev.can_transmit() {
                let mut tx_buf = dev.alloc_tx_buffer(len).unwrap();
                tx_buf.packet_mut().copy_from_slice(bytes);
                trace!("SEND {} bytes: {:02X?}", len, tx_buf.packet());
                dev.transmit(tx_buf).unwrap();
            }
            return ret;
        }

        let mut pending = self.0.loopback.borrow_mut();
        if pending.len() < INGRESS_BUDGET {
            match route {
                FrameRoute::Loopback => pending.push_back(bytes.to_vec()),
                FrameRoute::Resolve {
                    hardware_addr,
                    protocol_addr,
                } => {
                    pending.push_back(loopback::arp_reply(hardware_addr, protocol_addr));
                }
                _ => {}
            }
        }
        ret
    }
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
    eth0.setup_ip_addr(IPV4_LOOPBACK, 32);
    eth0.setup_gateway(gateway);

    ETH0.init_once(eth0);
    SOCKET_SET.init_once(SocketSetWrapper::new());
    LISTEN_TABLE.init_once(ListenTable::new());
    // Device registry callers may observe the interface only after initialization.
    NIC_READY.store(true, Ordering::Release);

    info!("created net interface {:?}:", ETH0.name());
    info!("  ether:    {}", ETH0.ethernet_address());
    info!("  ip:       {}/{}", ip, IP_PREFIX);
    info!("  gateway:  {}", gateway);
}
