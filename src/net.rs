//! Network interface stats via rtnetlink (NETLINK_ROUTE), same as `ip -s link show`.

use crate::netlink::*;
use crate::rdma::{NLM_F_DUMP, NLM_F_REQUEST};
use std::io;

const NETLINK_ROUTE: i32 = 0;
const RTM_GETLINK: u16 = 18;
const IFLA_STATS64: u16 = 23;
const IFLA_IFNAME: u16 = 3;
const IFINFOMSG_LEN: usize = 16; // sizeof(struct ifinfomsg)

/// Byte and packet counters from the prefix of Linux rtnl_link_stats64.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LinkCounters {
    rx_packets: u64,
    tx_packets: u64,
    rx_bytes: u64,
    tx_bytes: u64,
}

/// Snapshot of per-interface byte and packet counters.
#[derive(Clone, Debug)]
pub struct IfStats {
    pub name: String,
    counters: LinkCounters,
}

/// Aggregated network throughput rates.
#[derive(Clone, Debug, Default)]
pub struct NetRate {
    pub rx_bytes_per_sec: f64,
    pub tx_bytes_per_sec: f64,
    pub rx_packets_per_sec: f64,
    pub tx_packets_per_sec: f64,
}

/// Parse the packet and byte fields of IFLA_STATS64 (rtnl_link_stats64).
fn parse_link_stats64(data: &[u8]) -> Option<LinkCounters> {
    if data.len() < 32 {
        return None;
    }
    // The Linux UAPI places packet counters before byte counters.
    Some(LinkCounters {
        rx_packets: u64::from_ne_bytes(data[0..8].try_into().unwrap()),
        tx_packets: u64::from_ne_bytes(data[8..16].try_into().unwrap()),
        rx_bytes: u64::from_ne_bytes(data[16..24].try_into().unwrap()),
        tx_bytes: u64::from_ne_bytes(data[24..32].try_into().unwrap()),
    })
}

/// Parse a single RTM_GETLINK response into IfStats.
fn parse_ifstats(nlmsg: &NlMsg) -> Option<IfStats> {
    if nlmsg.payload.len() < IFINFOMSG_LEN {
        return None;
    }
    let mut name = String::new();
    let mut counters = None;
    for nla in NlaIter(&nlmsg.payload[IFINFOMSG_LEN..]) {
        match nla.attr_type {
            IFLA_IFNAME => name = nla.str().to_string(),
            IFLA_STATS64 => counters = parse_link_stats64(nla.data),
            _ => {}
        }
    }
    if name.is_empty() || name == "lo" {
        return None;
    }
    Some(IfStats {
        name,
        counters: counters?,
    })
}

/// Read stats for all network interfaces via RTM_GETLINK.
pub fn read_all_ifstats() -> io::Result<Vec<IfStats>> {
    let sock = NlSocket::open(NETLINK_ROUTE)?;
    let msg = NlMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 1)
        .put_raw(&[0u8; IFINFOMSG_LEN])
        .build();
    collect_responses(&sock, msg, parse_ifstats)
}

/// Compute aggregate net throughput from two snapshots.
pub fn compute_net_rate(prev: &[IfStats], curr: &[IfStats], elapsed: f64) -> NetRate {
    let mut rx = 0u64;
    let mut tx = 0u64;
    let mut rx_packets = 0u64;
    let mut tx_packets = 0u64;
    for c in curr {
        if let Some(p) = prev.iter().find(|p| p.name == c.name) {
            rx += c.counters.rx_bytes.saturating_sub(p.counters.rx_bytes);
            tx += c.counters.tx_bytes.saturating_sub(p.counters.tx_bytes);
            rx_packets += c.counters.rx_packets.saturating_sub(p.counters.rx_packets);
            tx_packets += c.counters.tx_packets.saturating_sub(p.counters.tx_packets);
        }
    }
    NetRate {
        rx_bytes_per_sec: rx as f64 / elapsed,
        tx_bytes_per_sec: tx as f64 / elapsed,
        rx_packets_per_sec: rx_packets as f64 / elapsed,
        tx_packets_per_sec: tx_packets as f64 / elapsed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_stats64_reads_bytes_instead_of_packets() {
        // Linux rtnl_link_stats64 starts with RX/TX packets, then RX/TX bytes.
        let mut payload = Vec::new();
        for value in [100_u64, 200, 150_000, 300_000] {
            payload.extend_from_slice(&value.to_ne_bytes());
        }

        assert_eq!(
            parse_link_stats64(&payload),
            Some(LinkCounters {
                rx_packets: 100,
                tx_packets: 200,
                rx_bytes: 150_000,
                tx_bytes: 300_000,
            })
        );

        payload.extend_from_slice(&999_u64.to_ne_bytes());
        assert_eq!(parse_link_stats64(&payload).unwrap().tx_bytes, 300_000);
    }

    #[test]
    fn link_stats64_rejects_truncated_counters() {
        for length in 0..32 {
            assert_eq!(parse_link_stats64(&vec![0; length]), None);
        }
        assert_eq!(parse_link_stats64(&[0; 32]), Some(LinkCounters::default()));
    }

    fn interface(
        name: &str,
        rx_bytes: u64,
        tx_bytes: u64,
        rx_packets: u64,
        tx_packets: u64,
    ) -> IfStats {
        IfStats {
            name: name.to_string(),
            counters: LinkCounters {
                rx_bytes,
                tx_bytes,
                rx_packets,
                tx_packets,
            },
        }
    }

    #[test]
    fn net_rates_aggregate_bytes_and_packets_over_elapsed_time() {
        let prev = [
            interface("eth0", 1_000, 2_000, 10, 20),
            interface("eth1", 5_000, 6_000, 50, 60),
        ];
        let curr = [
            interface("eth0", 4_000, 8_000, 40, 80),
            interface("eth1", 6_000, 8_000, 60, 80),
        ];

        let rate = compute_net_rate(&prev, &curr, 2.0);
        assert_eq!(rate.rx_bytes_per_sec, 2_000.0);
        assert_eq!(rate.tx_bytes_per_sec, 4_000.0);
        assert_eq!(rate.rx_packets_per_sec, 20.0);
        assert_eq!(rate.tx_packets_per_sec, 40.0);
    }

    #[test]
    fn net_rates_ignore_new_interfaces_and_clamp_reset_counters() {
        let prev = [interface("eth0", 1_000, 2_000, 10, 20)];
        let curr = [
            interface("eth0", 100, 200, 1, 2),
            interface("eth1", 9_000_000, 8_000_000, 90_000, 80_000),
        ];

        let rate = compute_net_rate(&prev, &curr, 1.0);
        assert_eq!(rate.rx_bytes_per_sec, 0.0);
        assert_eq!(rate.tx_bytes_per_sec, 0.0);
        assert_eq!(rate.rx_packets_per_sec, 0.0);
        assert_eq!(rate.tx_packets_per_sec, 0.0);
    }

    fn sysfs_counters(name: &str) -> Option<LinkCounters> {
        let read = |counter| {
            std::fs::read_to_string(format!("/sys/class/net/{name}/statistics/{counter}"))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        Some(LinkCounters {
            rx_packets: read("rx_packets")?,
            tx_packets: read("tx_packets")?,
            rx_bytes: read("rx_bytes")?,
            tx_bytes: read("tx_bytes")?,
        })
    }

    #[test]
    #[ignore = "requires Linux network interfaces with netlink and sysfs counters"]
    fn link_stats64_matches_sysfs_counters() {
        let devices = read_all_ifstats().expect("read network interface statistics");
        let mut checked = 0;
        for device in devices {
            let Some(before) = sysfs_counters(&device.name) else {
                continue;
            };
            let Some(sample) = read_all_ifstats()
                .expect("read network interface statistics")
                .into_iter()
                .find(|sample| sample.name == device.name)
            else {
                continue;
            };
            let Some(after) = sysfs_counters(&device.name) else {
                continue;
            };

            // Bracket netlink with sysfs reads to allow traffic during the test.
            for (name, low, value, high) in [
                (
                    "rx_bytes",
                    before.rx_bytes,
                    sample.counters.rx_bytes,
                    after.rx_bytes,
                ),
                (
                    "tx_bytes",
                    before.tx_bytes,
                    sample.counters.tx_bytes,
                    after.tx_bytes,
                ),
                (
                    "rx_packets",
                    before.rx_packets,
                    sample.counters.rx_packets,
                    after.rx_packets,
                ),
                (
                    "tx_packets",
                    before.tx_packets,
                    sample.counters.tx_packets,
                    after.tx_packets,
                ),
            ] {
                assert!(
                    (low..=high).contains(&value),
                    "{} {name}: netlink {value} outside sysfs [{low}, {high}]",
                    device.name,
                );
            }
            checked += 1;
        }
        assert!(checked > 0, "no non-loopback interface could be checked");
    }
}

#[cfg(test)]
mod regression_tests {
    #[test]
    fn reads_byte_counters() {
        // Offsets 16 and 24 of rtnl_link_stats64 are rx_bytes/tx_bytes; 0/8 are packets.
        let mut payload = Vec::new();
        for value in [100_u64, 200, 150_000, 300_000] {
            payload.extend_from_slice(&value.to_ne_bytes());
        }
        let counters = super::parse_link_stats64(&payload).unwrap();
        assert_eq!((counters.rx_bytes, counters.tx_bytes), (150_000, 300_000));
    }

    #[test]
    fn short_payload_is_rejected() {
        assert!(super::parse_link_stats64(&[0u8; 16]).is_none());
    }
}
