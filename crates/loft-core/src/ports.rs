//! Live TCP port / dev-server discovery for a thread's terminals.
//!
//! Collects descendant PIDs of the thread's open terminal shells and inspects
//! TCP sockets in `LISTEN` state so the UI can show clickable localhost pills
//! (e.g. `:3000`, `:5173`) that open straight into the embedded browser panel.

use loft_protocol::ListeningPort;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::{Command, Stdio};

/// Discover TCP ports currently listened on by any descendant process of
/// `root_pids` (the shell PIDs of a thread's terminals). Blocking; run via
/// `spawn_blocking`.
pub(crate) fn discover_for_pids(root_pids: &[u32]) -> Vec<ListeningPort> {
    if root_pids.is_empty() {
        return Vec::new();
    }
    #[cfg(unix)]
    {
        discover_unix(root_pids)
    }
    #[cfg(windows)]
    {
        discover_windows(root_pids)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Vec::new()
    }
}

#[cfg(unix)]
fn discover_unix(root_pids: &[u32]) -> Vec<ListeningPort> {
    let tree = descendant_pids_unix(root_pids);
    if tree.is_empty() {
        return Vec::new();
    }
    let out = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() && out.stdout.is_empty() {
        return Vec::new();
    }
    parse_lsof(&String::from_utf8_lossy(&out.stdout), &tree)
}

#[cfg(unix)]
fn descendant_pids_unix(root_pids: &[u32]) -> HashSet<u32> {
    let out = Command::new("ps")
        .args(["-eo", "pid=,ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return root_pids.iter().copied().collect();
    };
    let children = parse_ps_children(&String::from_utf8_lossy(&out.stdout));
    collect_descendants(root_pids, &children)
}

#[cfg(windows)]
fn discover_windows(root_pids: &[u32]) -> Vec<ListeningPort> {
    let tree = descendant_pids_windows(root_pids);
    let out = Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    parse_netstat(&String::from_utf8_lossy(&out.stdout), &tree)
}

#[cfg(windows)]
fn descendant_pids_windows(root_pids: &[u32]) -> HashSet<u32> {
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId)\" }",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        return root_pids.iter().copied().collect();
    };
    let children = parse_ps_children(&String::from_utf8_lossy(&out.stdout));
    collect_descendants(root_pids, &children)
}

fn parse_ps_children(stdout: &str) -> HashMap<u32, Vec<u32>> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid_s), Some(ppid_s)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(pid), Ok(ppid)) = (pid_s.parse::<u32>(), ppid_s.parse::<u32>()) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    children
}

fn collect_descendants(roots: &[u32], children: &HashMap<u32, Vec<u32>>) -> HashSet<u32> {
    let mut visited = HashSet::new();
    let mut stack: Vec<u32> = roots.to_vec();
    while let Some(pid) = stack.pop() {
        if visited.insert(pid)
            && let Some(kids) = children.get(&pid)
        {
            stack.extend(kids.iter().copied());
        }
    }
    visited
}

/// Parse `lsof -nP -iTCP -sTCP:LISTEN -F pcn` output, keeping only entries
/// whose PID is in `allowed_pids`. Deduplicates by port (lowest port first).
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_lsof(stdout: &str, allowed_pids: &HashSet<u32>) -> Vec<ListeningPort> {
    let mut by_port: BTreeMap<u16, ListeningPort> = BTreeMap::new();
    let mut cur_pid: Option<u32> = None;
    let mut cur_cmd = String::new();

    for line in stdout.lines() {
        let mut chars = line.chars();
        let Some(tag) = chars.next() else {
            continue;
        };
        let rest = chars.as_str();
        match tag {
            'p' => {
                cur_pid = rest.parse::<u32>().ok();
                cur_cmd.clear();
            }
            'c' => {
                cur_cmd = rest.to_owned();
            }
            'n' => {
                let Some(pid) = cur_pid else { continue };
                if !allowed_pids.contains(&pid) {
                    continue;
                }
                if let Some(port) = extract_port(rest) {
                    by_port.entry(port).or_insert_with(|| ListeningPort {
                        port,
                        pid,
                        process: cur_cmd.clone(),
                        url: format!("http://localhost:{port}"),
                    });
                }
            }
            _ => {}
        }
    }
    by_port.into_values().collect()
}

/// Parse Windows `netstat -ano -p TCP` output for `LISTENING` sockets.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_netstat(stdout: &str, allowed_pids: &HashSet<u32>) -> Vec<ListeningPort> {
    let mut by_port: BTreeMap<u16, ListeningPort> = BTreeMap::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 || !parts[3].eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        let Ok(pid) = parts[4].parse::<u32>() else {
            continue;
        };
        if !allowed_pids.contains(&pid) {
            continue;
        }
        if let Some(port) = extract_port(parts[1]) {
            by_port.entry(port).or_insert_with(|| ListeningPort {
                port,
                pid,
                process: String::new(),
                url: format!("http://localhost:{port}"),
            });
        }
    }
    by_port.into_values().collect()
}

/// Extract the TCP port from an endpoint string such as `*:3000`,
/// `127.0.0.1:5173`, `[::1]:8080`, or `[::]:4000 (LISTEN)`.
fn extract_port(addr: &str) -> Option<u16> {
    let addr = addr.split_whitespace().next().unwrap_or(addr);
    let (_, port_str) = addr.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    (port > 0).then_some(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_descendants_from_ps_output() {
        let ps = "  100     1\n  200   100\n  300   200\n  400   999\n";
        let children = parse_ps_children(ps);
        let desc = collect_descendants(&[100], &children);
        assert!(desc.contains(&100));
        assert!(desc.contains(&200));
        assert!(desc.contains(&300));
        assert!(!desc.contains(&400));
    }

    #[test]
    fn parses_lsof_field_output_and_deduplicates_ports() {
        let lsof = concat!(
            "p200\n",
            "cnode\n",
            "n127.0.0.1:3000\n",
            "n[::1]:3000\n",
            "n*:5173\n",
            "p999\n",
            "cpostgres\n",
            "n127.0.0.1:5432\n",
        );
        let allowed: HashSet<u32> = [200].into_iter().collect();
        let ports = parse_lsof(lsof, &allowed);
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port, 3000);
        assert_eq!(ports[0].process, "node");
        assert_eq!(ports[0].url, "http://localhost:3000");
        assert_eq!(ports[1].port, 5173);
    }

    #[test]
    fn parses_windows_netstat_output() {
        let out = concat!(
            "  TCP    127.0.0.1:8080         0.0.0.0:0              LISTENING       4321\n",
            "  TCP    0.0.0.0:3000           0.0.0.0:0              ESTABLISHED     4321\n",
            "  TCP    [::1]:5173             [::]:0                 LISTENING       9999\n",
        );
        let allowed: HashSet<u32> = [4321].into_iter().collect();
        let ports = parse_netstat(out, &allowed);
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, 8080);
    }
}
