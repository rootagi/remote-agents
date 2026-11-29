use ra_proto::RemotePortInfo;
#[cfg(target_os = "linux")]
use std::collections::{BTreeMap, HashSet};

/// Parse `/proc/net/tcp` or `/proc/net/tcp6` contents and extract `(inode, address, port)`
/// for every socket in `TCP_LISTEN` (`0A`) state.
#[must_use]
pub fn parse_proc_net_tcp(content: &str, is_v6: bool) -> Vec<(u64, String, u16)> {
    let mut out = Vec::new();
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        // Field 3 is socket state (`0A` == TCP_LISTEN).
        if !fields[3].eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some((addr_hex, port_hex)) = fields[1].split_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(port_hex, 16) else {
            continue;
        };
        if port == 0 {
            continue;
        }
        let Ok(inode) = fields[9].parse::<u64>() else {
            continue;
        };
        if inode == 0 {
            continue;
        }
        let address = decode_proc_addr(addr_hex, is_v6);
        out.push((inode, address, port));
    }
    out
}

fn decode_proc_addr(hex: &str, is_v6: bool) -> String {
    if !is_v6 && hex.len() == 8 {
        if let Ok(raw) = u32::from_str_radix(hex, 16) {
            let bytes = raw.to_ne_bytes();
            return format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]);
        }
    } else if is_v6 && hex.len() == 32 {
        if hex == "00000000000000000000000000000000" {
            return "::".to_string();
        }
        if hex == "00000000000000000000000001000000" {
            return "::1".to_string();
        }
        return "::".to_string();
    }
    "127.0.0.1".to_string()
}

/// Discover listening TCP ports owned by `root_pgid`'s process tree (or by `owner_uid` if
/// `root_pgid` is `None`) by inspecting `/proc/net/tcp{,6}` and `/proc/<pid>/fd/*`.
#[must_use]
pub fn discover_listening_ports(root_pgid: Option<u32>, owner_uid: u32) -> Vec<RemotePortInfo> {
    #[cfg(target_os = "linux")]
    {
        let mut inode_map: BTreeMap<u64, (String, u16)> = BTreeMap::new();
        if let Ok(v4) = std::fs::read_to_string("/proc/net/tcp") {
            for (inode, addr, port) in parse_proc_net_tcp(&v4, false) {
                inode_map.entry(inode).or_insert((addr, port));
            }
        }
        if let Ok(v6) = std::fs::read_to_string("/proc/net/tcp6") {
            for (inode, addr, port) in parse_proc_net_tcp(&v6, true) {
                inode_map.entry(inode).or_insert((addr, port));
            }
        }
        if inode_map.is_empty() {
            return Vec::new();
        }

        let target_pids = collect_target_pids(root_pgid, owner_uid);
        let mut by_port: BTreeMap<u16, RemotePortInfo> = BTreeMap::new();

        for pid in target_pids {
            let fd_dir = format!("/proc/{pid}/fd");
            let Ok(entries) = std::fs::read_dir(&fd_dir) else {
                continue;
            };
            let mut comm: Option<String> = None;
            for entry in entries.flatten() {
                let Ok(link) = std::fs::read_link(entry.path()) else {
                    continue;
                };
                let link_str = link.to_string_lossy();
                let Some(inner) = link_str
                    .strip_prefix("socket:[")
                    .and_then(|s| s.strip_suffix(']'))
                else {
                    continue;
                };
                let Ok(inode) = inner.parse::<u64>() else {
                    continue;
                };
                if let Some((address, port)) = inode_map.get(&inode) {
                    if comm.is_none() {
                        comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                            .ok()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                    }
                    by_port.entry(*port).or_insert_with(|| RemotePortInfo {
                        port: *port,
                        address: address.clone(),
                        process_name: comm.clone(),
                        pid: Some(pid),
                    });
                }
            }
        }

        by_port.into_values().collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root_pgid, owner_uid);
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
fn collect_target_pids(root_pgid: Option<u32>, owner_uid: u32) -> HashSet<u32> {
    use std::os::unix::fs::MetadataExt;

    let mut all_procs: Vec<(u32, u32, u32)> = Vec::new(); // (pid, ppid, pgrp)
    let Ok(proc_dir) = std::fs::read_dir("/proc") else {
        return HashSet::new();
    };
    for entry in proc_dir.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.uid() != owner_uid {
            continue;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((ppid, pgrp)) = parse_proc_stat_ppid_pgrp(&stat)
        {
            all_procs.push((pid, ppid, pgrp));
        }
    }

    let Some(root) = root_pgid else {
        return all_procs.into_iter().map(|(pid, _, _)| pid).collect();
    };

    let mut selected = HashSet::new();
    for &(pid, _, pgrp) in &all_procs {
        if pid == root || pgrp == root {
            selected.insert(pid);
        }
    }
    // Expand children iteratively until fixed point
    loop {
        let before = selected.len();
        for &(pid, ppid, _) in &all_procs {
            if selected.contains(&ppid) {
                selected.insert(pid);
            }
        }
        if selected.len() == before {
            break;
        }
    }
    selected
}

#[cfg(target_os = "linux")]
fn parse_proc_stat_ppid_pgrp(stat: &str) -> Option<(u32, u32)> {
    // Format: `<pid> (<comm possibly with spaces>) <state> <ppid> <pgrp> ...`
    let close_paren = stat.rfind(')')?;
    let after = stat.get(close_paren + 1..)?.trim();
    let mut parts = after.split_whitespace();
    let _state = parts.next()?;
    let ppid = parts.next()?.parse::<u32>().ok()?;
    let pgrp = parts.next()?.parse::<u32>().ok()?;
    Some((ppid, pgrp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_net_tcp_listening_sockets_only() {
        let sample = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99001 1 00000000 100 0 0 10 0
   1: 0100007F:1F40 0100007F:9000 01 00000000:00000000 00:00000000 00000000  1000        0 99002 1 00000000 100 0 0 10 0
   2: 00000000:1776 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99003 1 00000000 100 0 0 10 0
";
        let parsed = parse_proc_net_tcp(sample, false);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, 99001);
        assert_eq!(parsed[0].2, 3000);
        assert_eq!(parsed[1].0, 99003);
        assert_eq!(parsed[1].2, 6006);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detects_live_loopback_listener_in_current_process() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let uid = rustix::process::getuid().as_raw();
        let ports = discover_listening_ports(None, uid);
        assert!(
            ports.iter().any(|p| p.port == port),
            "expected port {port} in {ports:?}"
        );
        drop(listener);
    }
}
