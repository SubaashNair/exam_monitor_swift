use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

/// Datagram sent by clients looking for a server on the local network.
pub const DISCOVER_MESSAGE: &[u8] = b"discover";
/// Datagram sent by the server, either as a periodic beacon or as a direct
/// reply to a client `DISCOVER_MESSAGE` probe.
pub const SERVER_MESSAGE: &[u8] = b"server";

/// `message:CODE`, e.g. `discover:7GK4` or `server:7GK4`.
///
/// Ports are derived from class codes, so two rooms on one network can share
/// a port. Tagging discovery with the code stops a student from locking onto
/// the wrong room and then being told their (correct) code is wrong. The bare
/// messages are still understood so older clients and servers keep working.
pub fn with_code(message: &[u8], code: &str) -> Vec<u8> {
    let mut datagram = message.to_vec();
    datagram.push(b':');
    datagram.extend_from_slice(code.trim().to_uppercase().as_bytes());
    datagram
}

/// The code carried by a `message:CODE` datagram, if it is one.
pub fn code_in<'a>(datagram: &'a [u8], message: &[u8]) -> Option<&'a [u8]> {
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

    #[test]
    fn coded_messages_round_trip_and_bare_ones_carry_no_code() {
        let probe = with_code(DISCOVER_MESSAGE, " 7gk4 ");
        assert_eq!(probe, b"discover:7GK4");
        assert_eq!(code_in(&probe, DISCOVER_MESSAGE), Some(&b"7GK4"[..]));
        assert_eq!(code_in(DISCOVER_MESSAGE, DISCOVER_MESSAGE), None);
        assert_eq!(code_in(b"discovery", DISCOVER_MESSAGE), None);
        assert_eq!(code_in(&probe, SERVER_MESSAGE), None);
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
