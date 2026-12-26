use alloc::{vec, vec::Vec};
use core::net::Ipv4Addr;

use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol, Ipv4Packet,
};

pub(super) enum FrameRoute {
    Ethernet,
    Loopback,
    Resolve {
        hardware_addr: EthernetAddress,
        protocol_addr: Ipv4Addr,
    },
    Drop,
}

impl FrameRoute {
    pub(super) fn for_frame(bytes: &[u8]) -> Self {
        let Ok(frame) = EthernetFrame::new_checked(bytes) else {
            return Self::Ethernet;
        };
        match frame.ethertype() {
            EthernetProtocol::Ipv4 => {
                let Ok(ip) = Ipv4Packet::new_checked(frame.payload()) else {
                    return Self::Ethernet;
                };
                match (ip.src_addr(), ip.dst_addr()) {
                    (Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST) => Self::Loopback,
                    (src, dst) if src.is_loopback() || dst.is_loopback() => Self::Drop,
                    _ => Self::Ethernet,
                }
            }
            EthernetProtocol::Arp => {
                let Ok(packet) = ArpPacket::new_checked(frame.payload()) else {
                    return Self::Ethernet;
                };
                let Ok(ArpRepr::EthernetIpv4 {
                    operation,
                    source_hardware_addr,
                    source_protocol_addr,
                    target_protocol_addr,
                    ..
                }) = ArpRepr::parse(&packet)
                else {
                    return Self::Ethernet;
                };
                if target_protocol_addr == Ipv4Addr::LOCALHOST && operation == ArpOperation::Request
                {
                    Self::Resolve {
                        hardware_addr: source_hardware_addr,
                        protocol_addr: source_protocol_addr,
                    }
                } else if source_protocol_addr.is_loopback() || target_protocol_addr.is_loopback() {
                    Self::Drop
                } else {
                    Self::Ethernet
                }
            }
            _ => Self::Ethernet,
        }
    }
}

/// Resolve smoltcp's Ethernet neighbor without emitting an ARP frame on the NIC.
pub(super) fn arp_reply(mac: EthernetAddress, receiver: Ipv4Addr) -> Vec<u8> {
    let reply = ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: mac,
        source_protocol_addr: Ipv4Addr::LOCALHOST,
        target_hardware_addr: mac,
        target_protocol_addr: receiver,
    };
    let mut bytes = vec![0; EthernetFrame::<&[u8]>::buffer_len(reply.buffer_len())];
    let mut frame = EthernetFrame::new_unchecked(bytes.as_mut_slice());
    frame.set_src_addr(mac);
    frame.set_dst_addr(mac);
    frame.set_ethertype(EthernetProtocol::Arp);
    reply.emit(&mut ArpPacket::new_unchecked(frame.payload_mut()));
    bytes
}
