//! Detects local dev servers (listening TCP ports) so the browser start page
//! can offer them as one-click cards, scoped to the active Space's folder.
//!
//! The pipeline mirrors how editor browsers (e.g. Orca) surface running
//! servers: list listening sockets with their owning pid, resolve each pid's
//! working directory, then (in `window.rs`) keep the ones whose directory sits
//! inside the active Space's folder. Local machine only — a remote Space's
//! servers are not reachable as `localhost` here.

use std::path::PathBuf;

/// One listening TCP server found on this machine.
#[derive(Clone, Debug, PartialEq)]
pub struct DetectedServer {
    /// Host to connect to (loopback/wildcard binds are normalized to localhost).
    pub host: String,
    pub port: u16,
    pub pid: u64,
    /// The owning process's command name, e.g. `node`, `vite`.
    pub process: String,
    /// The owning process's working directory, used to attribute it to a Space.
    pub cwd: Option<PathBuf>,
}

impl DetectedServer {
    pub fn url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }
    /// What the card shows as its address, e.g. `localhost:3000`.
    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// lsof lives in a fixed system path; a GUI app's PATH may not include it.
#[cfg(target_os = "macos")]
const LSOF: &str = "/usr/sbin/lsof";
#[cfg(target_os = "linux")]
const LSOF: &str = "lsof";

/// Scan listening TCP servers on the local machine, with each one's owning
/// process command and working directory resolved. Blocking (runs `lsof`); call
/// it off the UI thread.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn scan() -> Vec<DetectedServer> {
    // -n/-P: no DNS/port-name lookups (fast). -Fpcn: machine-readable fields
    // pid, command, name. -sTCP:LISTEN: listening sockets only.
    let output = crate::spawn::command(LSOF)
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"])
        .output();
    let Ok(output) = output else { return Vec::new() };
    let mut servers = parse_lsof(&String::from_utf8_lossy(&output.stdout));
    for server in &mut servers {
        server.cwd = crate::process_cwd::read(server.pid);
    }
    servers
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn scan() -> Vec<DetectedServer> {
    Vec::new()
}

/// Parse `lsof -Fpcn` output: one `p<pid>` then `c<command>` per process,
/// followed by an `n<host:port>` line per listening socket.
fn parse_lsof(text: &str) -> Vec<DetectedServer> {
    let mut out: Vec<DetectedServer> = Vec::new();
    // A process often binds the same port on both IPv4 and IPv6: show it once.
    let mut seen: std::collections::HashSet<(u64, u16)> = std::collections::HashSet::new();
    let mut pid: u64 = 0;
    let mut command = String::new();
    for line in text.lines() {
        let Some(tag) = line.chars().next() else { continue };
        let rest = &line[tag.len_utf8()..];
        match tag {
            'p' => {
                pid = rest.parse().unwrap_or(0);
                command.clear();
            }
            'c' => command = rest.to_string(),
            'n' => {
                if let Some((host, port)) = parse_endpoint(rest)
                    && seen.insert((pid, port))
                {
                    out.push(DetectedServer {
                        host,
                        port,
                        pid,
                        process: command.clone(),
                        cwd: None,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// `127.0.0.1:3000` | `*:3000` | `[::1]:3000` -> (connect host, port).
/// Wildcard and IPv6-loopback binds are reachable as `localhost`.
fn parse_endpoint(name: &str) -> Option<(String, u16)> {
    let colon = name.rfind(':')?;
    let host = name[..colon].trim_start_matches('[').trim_end_matches(']');
    let port: u16 = name[colon + 1..].parse().ok()?;
    if port == 0 {
        return None;
    }
    let host = match host {
        "*" | "0.0.0.0" | "::" | "" => "localhost",
        "::1" => "localhost",
        other => other,
    };
    Some((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fields_and_dedupes_ipv4_ipv6() {
        let out = parse_lsof("p123\ncnode\nn127.0.0.1:3000\nn[::1]:3000\np456\ncvite\nn*:5173\n");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].process, "node");
        assert_eq!((out[0].host.as_str(), out[0].port), ("127.0.0.1", 3000));
        assert_eq!((out[1].host.as_str(), out[1].port), ("localhost", 5173));
    }

    #[test]
    fn endpoint_normalizes_wildcard_and_ipv6() {
        assert_eq!(parse_endpoint("*:8080"), Some(("localhost".into(), 8080)));
        assert_eq!(parse_endpoint("[::1]:9229"), Some(("localhost".into(), 9229)));
        assert_eq!(parse_endpoint("127.0.0.1:0"), None);
    }
}
