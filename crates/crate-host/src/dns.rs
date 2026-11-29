// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Sends the guest's DNS questions to a server the app names.
//!
//! libslirp finds the host's name server in `/etc/resolv.conf`. Android has no
//! such file: the servers of the current network are known only to the
//! framework (`LinkProperties`). So the app passes one in, and the frames are
//! translated on their way through: what the guest sends to the virtual DNS
//! address on port 53 goes to that server instead, and the answers come back
//! to the guest from the virtual address (RFC 791, RFC 768, RFC 9293; the
//! checksums are updated as in RFC 1624).
//!
//! Without a server set, every frame passes unchanged.

use std::collections::{HashSet, VecDeque};
use std::net::Ipv4Addr;
use std::sync::Mutex;

const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
const ETHERNET_HEADER: usize = 14;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const DNS_PORT: u16 = 53;
/// The identifications of fragmented answers remembered at once.
const FRAGMENTS: usize = 64;

#[derive(Default)]
struct State {
    upstream: Option<Ipv4Addr>,
    /// (protocol, guest port) of the questions that were redirected, so that
    /// only their answers are translated back: a guest may also ask the same
    /// server directly.
    redirected: HashSet<(u8, u16)>,
    /// IP identifications of translated answers whose later fragments, which
    /// carry no ports, are still to come.
    fragments: VecDeque<u16>,
}

pub(crate) struct DnsRelay {
    virtual_server: Ipv4Addr,
    state: Mutex<State>,
}

/// The parts of an IPv4 frame the translation looks at.
struct Packet {
    protocol: u8,
    /// Offset of the transport header in the frame.
    transport: usize,
    identification: u16,
    first_fragment: bool,
    more_fragments: bool,
}

fn parse(frame: &[u8]) -> Option<Packet> {
    if frame.len() < ETHERNET_HEADER + 20 || frame[12..14] != ETHERTYPE_IPV4 {
        return None;
    }
    let ip = &frame[ETHERNET_HEADER..];
    let header = usize::from(ip[0] & 0x0f) * 4;
    if ip[0] >> 4 != 4 || header < 20 || ip.len() < header {
        return None;
    }
    let fragment = u16::from_be_bytes([ip[6], ip[7]]);
    Some(Packet {
        protocol: ip[9],
        transport: ETHERNET_HEADER + header,
        identification: u16::from_be_bytes([ip[4], ip[5]]),
        first_fragment: fragment & 0x1fff == 0,
        more_fragments: fragment & 0x2000 != 0,
    })
}

fn word(frame: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([frame[at], frame[at + 1]])
}

fn put_word(frame: &mut [u8], at: usize, value: u16) {
    frame[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

/// RFC 1624, equation 3: the checksum after the words `old` became `new`.
fn adjust(checksum: u16, old: [u8; 4], new: [u8; 4]) -> u16 {
    let mut sum = u32::from(!checksum);
    for pair in [0, 2] {
        sum += u32::from(!u16::from_be_bytes([old[pair], old[pair + 1]]));
        sum += u32::from(u16::from_be_bytes([new[pair], new[pair + 1]]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Replaces the address at `at` (12 for the source, 16 for the destination,
/// within the IP header) and fixes the IP and transport checksums.
fn rewrite_address(frame: &mut [u8], packet: &Packet, at: usize, to: Ipv4Addr) {
    let at = ETHERNET_HEADER + at;
    let mut old = [0; 4];
    old.copy_from_slice(&frame[at..at + 4]);
    let new = to.octets();
    frame[at..at + 4].copy_from_slice(&new);
    let ip_checksum = ETHERNET_HEADER + 10;
    let fixed = adjust(word(frame, ip_checksum), old, new);
    put_word(frame, ip_checksum, fixed);
    if !packet.first_fragment {
        return;
    }
    // The pseudo-header of TCP and UDP holds both addresses.
    let offset = match packet.protocol {
        PROTO_TCP => 16,
        PROTO_UDP => 6,
        _ => return,
    };
    let at = packet.transport + offset;
    if frame.len() < at + 2 {
        return;
    }
    let checksum = word(frame, at);
    // A zero UDP checksum means there is none.
    if packet.protocol == PROTO_UDP && checksum == 0 {
        return;
    }
    let mut fixed = adjust(checksum, old, new);
    if packet.protocol == PROTO_UDP && fixed == 0 {
        fixed = 0xffff;
    }
    put_word(frame, at, fixed);
}

fn address(frame: &[u8], at: usize) -> Ipv4Addr {
    let at = ETHERNET_HEADER + at;
    Ipv4Addr::new(frame[at], frame[at + 1], frame[at + 2], frame[at + 3])
}

impl DnsRelay {
    pub(crate) fn new(virtual_server: Ipv4Addr) -> Self {
        DnsRelay {
            virtual_server,
            state: Mutex::new(State::default()),
        }
    }

    /// The server to send the guest's questions to, or `None` to leave them to
    /// libslirp. It may change while the machine runs (another network).
    pub(crate) fn set_upstream(&self, server: Option<Ipv4Addr>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.upstream != server {
            state.upstream = server;
            state.redirected.clear();
            state.fragments.clear();
        }
    }

    /// Translates a frame the guest sends.
    pub(crate) fn outbound(&self, frame: &mut [u8]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(upstream) = state.upstream else {
            return;
        };
        let Some(packet) = parse(frame) else {
            return;
        };
        if address(frame, 16) != self.virtual_server
            || !matches!(packet.protocol, PROTO_TCP | PROTO_UDP)
        {
            return;
        }
        if packet.first_fragment {
            if frame.len() < packet.transport + 4 || word(frame, packet.transport + 2) != DNS_PORT {
                return;
            }
            state
                .redirected
                .insert((packet.protocol, word(frame, packet.transport)));
        }
        rewrite_address(frame, &packet, 16, upstream);
    }

    /// Translates a frame on its way to the guest.
    pub(crate) fn inbound(&self, frame: &mut [u8]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(upstream) = state.upstream else {
            return;
        };
        let Some(packet) = parse(frame) else {
            return;
        };
        if address(frame, 12) != upstream {
            return;
        }
        if packet.first_fragment {
            if !matches!(packet.protocol, PROTO_TCP | PROTO_UDP)
                || frame.len() < packet.transport + 4
                || word(frame, packet.transport) != DNS_PORT
                || !state
                    .redirected
                    .contains(&(packet.protocol, word(frame, packet.transport + 2)))
            {
                return;
            }
            if packet.more_fragments {
                if state.fragments.len() == FRAGMENTS {
                    state.fragments.pop_front();
                }
                state.fragments.push_back(packet.identification);
            }
        } else if !state.fragments.contains(&packet.identification) {
            return;
        }
        rewrite_address(frame, &packet, 12, self.virtual_server);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIRTUAL: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
    const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
    const REAL: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    fn sum(bytes: &[u8]) -> u32 {
        bytes
            .chunks(2)
            .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
            .sum()
    }

    fn fold(mut sum: u32) -> u16 {
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        sum as u16
    }

    /// A UDP datagram with correct checksums.
    fn udp(source: Ipv4Addr, to: Ipv4Addr, source_port: u16, port: u16) -> Vec<u8> {
        let payload = b"question";
        let length = (8 + payload.len()) as u16;
        let mut frame = vec![0u8; 12];
        frame.extend_from_slice(&ETHERTYPE_IPV4);
        frame.extend_from_slice(&[0x45, 0, 0, 20 + length as u8, 0, 1, 0, 0, 64, 17, 0, 0]);
        frame.extend_from_slice(&source.octets());
        frame.extend_from_slice(&to.octets());
        let checksum = !fold(sum(&frame[14..34]));
        put_word(&mut frame, 24, checksum);
        for value in [source_port, port, length, 0] {
            frame.extend_from_slice(&value.to_be_bytes());
        }
        frame.extend_from_slice(payload);
        let pseudo = sum(&frame[26..34]) + 17 + u32::from(length);
        let checksum = !fold(pseudo + sum(&frame[34..]));
        put_word(&mut frame, 40, checksum);
        frame
    }

    fn checksums_hold(frame: &[u8]) -> bool {
        let ip = fold(sum(&frame[14..34])) == 0xffff;
        let length = (frame.len() - 34) as u32;
        let transport = fold(sum(&frame[26..34]) + 17 + length + sum(&frame[34..])) == 0xffff;
        ip && transport
    }

    #[test]
    fn questions_go_to_the_server_and_answers_come_from_the_virtual_address() {
        let relay = DnsRelay::new(VIRTUAL);
        relay.set_upstream(Some(REAL));
        let mut question = udp(GUEST, VIRTUAL, 40000, 53);
        relay.outbound(&mut question);
        assert_eq!(address(&question, 16), REAL);
        assert!(checksums_hold(&question));
        let mut answer = udp(REAL, GUEST, 53, 40000);
        relay.inbound(&mut answer);
        assert_eq!(address(&answer, 12), VIRTUAL);
        assert!(checksums_hold(&answer));
    }

    #[test]
    fn other_traffic_is_left_alone() {
        let relay = DnsRelay::new(VIRTUAL);
        let original = udp(GUEST, VIRTUAL, 40000, 53);
        let mut frame = original.clone();
        relay.outbound(&mut frame);
        assert_eq!(frame, original, "no server set");

        relay.set_upstream(Some(REAL));
        for original in [udp(GUEST, VIRTUAL, 40000, 123), udp(GUEST, REAL, 40001, 53)] {
            let mut frame = original.clone();
            relay.outbound(&mut frame);
            assert_eq!(frame, original);
        }
        // The answer to the question asked of the server directly.
        let original = udp(REAL, GUEST, 53, 40001);
        let mut frame = original.clone();
        relay.inbound(&mut frame);
        assert_eq!(frame, original);
        let mut short = vec![0u8; 20];
        relay.outbound(&mut short);
        relay.inbound(&mut short);
    }
}
