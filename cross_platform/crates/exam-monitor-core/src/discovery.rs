use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

/// Datagram sent by clients looking for a server on the local network.
pub const DISCOVER_MESSAGE: &[u8] = b"discover";
/// Datagram sent by the server, either as a periodic beacon or as a direct
/// reply to a client `DISCOVER_MESSAGE` probe.
pub const SERVER_MESSAGE: &[u8] = b"server";

/// Short room identifier derived from a class code, for discovery datagrams.
///
/// Ports are derived from class codes, so two rooms on one network can share
/// a port; the tag lets a student tell them apart. Discovery is broadcast to
/// every device on the network, so it carries this tag rather than the code
/// itself, keeping the code out of anything a bystander can passively read.
///
/// This is obfuscation, not secrecy: a 4-character code has ~1M values and the
/// port already narrows it to a few dozen, so a determined attacker on the
/// LAN can brute-force any tag. The code is the room's admission check, and
/// the server's wrong-code counter is what surfaces guessing.
pub fn room_tag(code: &str) -> String {
    // FNV-1a over a domain-separated input, so the tag's bits are unrelated
    // to the (also FNV-derived) port.
    let mut hash: u32 = 2_166_136_261;
    for byte in b"exam-guard-room-tag:"
        .iter()
        .copied()
        .chain(code.trim().to_uppercase().bytes())
    {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{:04x}", (hash >> 16) as u16)
}

/// `message:TAG`, e.g. `discover:3fa2` or `server:3fa2`. The bare messages
/// are still understood so older clients and servers keep working.
pub fn with_room_tag(message: &[u8], code: &str) -> Vec<u8> {
    let mut datagram = message.to_vec();
    datagram.push(b':');
    datagram.extend_from_slice(room_tag(code).as_bytes());
    datagram
}

/// The tag carried by a `message:TAG` datagram, if it is one.
pub fn tag_in<'a>(datagram: &'a [u8], message: &[u8]) -> Option<&'a [u8]> {
    datagram
        .strip_prefix(message)
        .and_then(|rest| rest.strip_prefix(b":"))
}

/// Broadcast targets for server beacons and client probes.
///
/// Computes the directed broadcast address of every non-loopback IPv4
/// interface (e.g. 192.168.0.255 on a 192.168.0.x/24 network) and always
/// includes the limited broadcast address 255.255.255.255 as a fallback.
pub fn discovery_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, port))];

    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            for interface in interfaces {
                if interface.is_loopback() {
                    continue;
                }

                if let if_addrs::IfAddr::V4(v4) = interface.addr {
                    if let Some(broadcast) = v4.broadcast {
                        let target = SocketAddr::V4(SocketAddrV4::new(broadcast, port));
                        if !targets.contains(&target) {
                            targets.push(target);
                        }
                    }
                }
            }
        }
        Err(error) => {
            eprintln!("DISCOVERY: failed to enumerate network interfaces: {error}");
        }
    }

    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Discovery is broadcast to every device on the network, so it must
    /// carry a tag derived from the class code, never the code itself.
    #[test]
    fn tagged_messages_never_contain_the_class_code() {
        let probe = with_room_tag(DISCOVER_MESSAGE, " 7gk4 ");
        let text = String::from_utf8_lossy(&probe).to_uppercase();
        assert!(!text.contains("7GK4"), "class code leaked: {text}");
        assert_eq!(
            tag_in(&probe, DISCOVER_MESSAGE),
            Some(room_tag("7GK4").as_bytes())
        );
    }

    #[test]
    fn room_tag_ignores_case_and_padding_and_separates_codes() {
        assert_eq!(room_tag(" 7gk4 "), room_tag("7GK4"));
        let tags: std::collections::HashSet<_> = ["7GK4", "N7KU", "MATH", "AAAA", "ZZ99"]
            .iter()
            .map(|code| room_tag(code))
            .collect();
        assert_eq!(tags.len(), 5, "distinct codes should get distinct tags");
    }

    #[test]
    fn bare_and_unrelated_datagrams_carry_no_tag() {
        let probe = with_room_tag(DISCOVER_MESSAGE, "7GK4");
        assert_eq!(tag_in(DISCOVER_MESSAGE, DISCOVER_MESSAGE), None);
        assert_eq!(tag_in(b"discovery", DISCOVER_MESSAGE), None);
        assert_eq!(tag_in(&probe, SERVER_MESSAGE), None);
    }

    #[test]
    fn targets_always_include_limited_broadcast() {
        let targets = discovery_targets(4_321);
        assert!(targets
            .contains(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, 4_321))));
    }

    #[test]
    fn targets_use_requested_port_and_have_no_duplicates() {
        let targets = discovery_targets(1_234);
        assert!(targets.iter().all(|target| target.port() == 1_234));

        let unique: std::collections::HashSet<_> = targets.iter().collect();
        assert_eq!(targets.len(), unique.len());
    }

    #[test]
    fn targets_exclude_loopback_networks() {
        let targets = discovery_targets(1_234);
        assert!(targets
            .iter()
            .all(|target| !target.ip().is_loopback()));
    }
}
