//! Parsers for macOS process data (spec Phase 7): pure, so they are tested on every OS. The
//! macOS backend (`platform/macos`) hands them raw bytes and text.
//!
//! - `sysctl(KERN_PROCARGS2)`: `argc` (native-endian i32), the exec path, NUL padding, then
//!   `argc` NUL-terminated arguments, then `NAME=value` environment strings.
//! - `lsof -F` field output (ports and file locks; `libc` has no binding for the socket and
//!   vnode `proc_pidfdinfo` structures, ADR 0009): one field per line, the first character
//!   naming it (`p` PID, `P` protocol, `n` name, `T` TCP info such as `TST=LISTEN`).

use std::net::SocketAddr;

use crate::ports::{Proto, Socket, TcpState, UNKNOWN_OWNER};

/// What `KERN_PROCARGS2` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcArgs {
    pub exe: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Parses a `KERN_PROCARGS2` buffer.
#[must_use]
pub fn parse_procargs2(buf: &[u8]) -> Option<ProcArgs> {
    let count = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
    let rest = buf.get(4..)?;
    let exe_end = rest.iter().position(|b| *b == 0)?;
    let exe = String::from_utf8_lossy(&rest[..exe_end]).into_owned();
    // Only the NUL padding right after the exec path is skipped. From the first argument on,
    // every NUL ends one string, so an empty argument (`-m ""`) is kept as an empty string
    // and never lets an environment entry slide into argv.
    let args_start = rest[exe_end..]
        .iter()
        .position(|b| *b != 0)
        .map_or(rest.len(), |n| exe_end + n);
    let mut strings = rest[args_start..]
        .split(|b| *b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned());
    let argv: Vec<String> = strings.by_ref().take(count).collect();
    if argv.len() != count || (count > 0 && args_start == rest.len()) {
        return None;
    }
    let env = strings
        .filter(|s| !s.is_empty())
        .filter_map(|s| {
            let (k, v) = s.split_once('=')?;
            (!k.is_empty()).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect();
    Some(ProcArgs { exe, argv, env })
}

/// `127.0.0.1:3000`, `[::1]:3000` or `*:5353` (the wildcard is shown as IPv4).
fn addr(s: &str) -> Option<SocketAddr> {
    if let Some(port) = s.strip_prefix("*:") {
        return Some(SocketAddr::from(([0, 0, 0, 0], port.parse().ok()?)));
    }
    s.parse().ok()
}

/// One `f…` record being collected.
#[derive(Default)]
struct Rec {
    proto: Option<Proto>,
    name: Option<String>,
    state: Option<TcpState>,
}

fn flush(pid: Option<u32>, r: &mut Rec, out: &mut Vec<Socket>) {
    let r = std::mem::take(r);
    let (Some(owner), Some(proto), Some(name)) = (pid, r.proto, r.name) else {
        return;
    };
    let (local, remote) = match name.split_once("->") {
        Some((l, rem)) => (addr(l), addr(rem)),
        None => (addr(&name), None),
    };
    let Some(local) = local else {
        return;
    };
    out.push(Socket {
        proto,
        local,
        remote,
        state: match proto {
            Proto::Tcp => r.state,
            Proto::Udp => None,
        },
        owner,
    });
}

/// Sockets from `lsof -nP -iTCP -iUDP -F pPnT` output.
#[must_use]
pub fn parse_lsof_sockets(text: &str) -> Vec<Socket> {
    let mut out = Vec::new();
    let mut pid = None;
    let mut rec = Rec::default();
    for line in text.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => {
                flush(pid, &mut rec, &mut out);
                pid = value.parse().ok();
            }
            'f' => flush(pid, &mut rec, &mut out),
            'P' => {
                rec.proto = match value {
                    "TCP" => Some(Proto::Tcp),
                    "UDP" => Some(Proto::Udp),
                    _ => None,
                };
            }
            'n' => rec.name = Some(value.to_owned()),
            'T' => {
                if let Some(st) = value.strip_prefix("ST=") {
                    rec.state = Some(match st {
                        "LISTEN" => TcpState::Listen,
                        "ESTABLISHED" => TcpState::Established,
                        _ => TcpState::Other(0),
                    });
                }
            }
            _ => {}
        }
    }
    flush(pid, &mut rec, &mut out);
    out
}

/// `127.0.0.1.3000`, `::1.3000`, `fe80::1%lo0.631` or `*.5353` (netstat puts a dot before
/// the port; the wildcard is shown as IPv4, as in [`addr`]).
fn netstat_addr(s: &str) -> Option<SocketAddr> {
    let (host, port) = s.rsplit_once('.')?;
    let port: u16 = port.parse().ok()?;
    if host == "*" {
        return Some(SocketAddr::from(([0, 0, 0, 0], port)));
    }
    let host = host.split('%').next().unwrap_or(host);
    Some(SocketAddr::new(host.parse().ok()?, port))
}

/// `(protocol, local address, TCP state)` of every socket in `netstat -an -p tcp|udp` output.
/// Unlike `lsof`, netstat lists the sockets of **every** user without root, but not their
/// owners; [`unattributed`] uses it to tell "in use by someone we cannot see" from "free".
#[must_use]
pub fn parse_netstat(text: &str) -> Vec<(Proto, SocketAddr, Option<TcpState>)> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let proto = match f.first()? {
                p if p.starts_with("tcp") => Proto::Tcp,
                p if p.starts_with("udp") => Proto::Udp,
                _ => return None,
            };
            let local = netstat_addr(f.get(3)?)?;
            let state = match proto {
                Proto::Udp => None,
                Proto::Tcp => Some(match *f.get(5)? {
                    "LISTEN" => TcpState::Listen,
                    "ESTABLISHED" => TcpState::Established,
                    _ => TcpState::Other(0),
                }),
            };
            Some((proto, local, state))
        })
        .collect()
}

/// Sockets in `all` (netstat) that no socket in `known` (lsof) accounts for, with the owner
/// [`UNKNOWN_OWNER`]. Matched on protocol and port: lsof and netstat print wildcard and
/// dual-stack addresses differently, and a port is what the lookups ask about.
#[must_use]
pub fn unattributed(
    all: &[(Proto, SocketAddr, Option<TcpState>)],
    known: &[Socket],
) -> Vec<Socket> {
    let mut out: Vec<Socket> = Vec::new();
    for &(proto, local, state) in all {
        let covered = |s: &Socket| s.proto == proto && s.local.port() == local.port();
        if known.iter().any(covered) || out.iter().any(covered) {
            continue;
        }
        out.push(Socket {
            proto,
            local,
            remote: None,
            state,
            owner: UNKNOWN_OWNER,
        });
    }
    out
}

/// PIDs from `lsof -F p` output (file locks), sorted, without duplicates.
#[must_use]
pub fn parse_lsof_pids(text: &str) -> Vec<u32> {
    let mut pids: Vec<u32> = text
        .lines()
        .filter_map(|l| l.strip_prefix('p')?.parse().ok())
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn procargs(argc: i32, parts: &[&str]) -> Vec<u8> {
        let mut b = argc.to_ne_bytes().to_vec();
        for (i, p) in parts.iter().enumerate() {
            b.extend_from_slice(p.as_bytes());
            b.push(0);
            if i == 0 {
                b.extend_from_slice(&[0, 0, 0]); // padding after the exec path
            }
        }
        b
    }

    #[test]
    fn procargs2_splits_exe_arguments_and_environment() {
        let buf = procargs(
            3,
            &[
                "/usr/local/bin/node",
                "node",
                "server.js",
                "--name=my app",
                "PATH=/usr/bin",
                "A=x=y",
            ],
        );
        assert_eq!(
            parse_procargs2(&buf),
            Some(ProcArgs {
                exe: "/usr/local/bin/node".into(),
                argv: vec!["node".into(), "server.js".into(), "--name=my app".into()],
                env: vec![
                    ("PATH".into(), "/usr/bin".into()),
                    ("A".into(), "x=y".into())
                ],
            })
        );
        assert_eq!(parse_procargs2(&[1, 0]), None);
        assert_eq!(parse_procargs2(&procargs(5, &["/bin/x", "x"])), None);
    }

    #[test]
    fn empty_arguments_are_kept_and_never_swallow_the_environment() {
        // `git commit -m ""`: the empty argument must not let GITHUB_TOKEN into argv.
        let buf = procargs(
            4,
            &[
                "/usr/bin/git",
                "git",
                "commit",
                "-m",
                "",
                "GITHUB_TOKEN=ghp_secret",
                "HOME=/Users/jö",
            ],
        );
        let a = parse_procargs2(&buf).unwrap();
        assert_eq!(a.argv, vec!["git", "commit", "-m", ""]);
        assert_eq!(
            a.env,
            vec![
                ("GITHUB_TOKEN".into(), "ghp_secret".into()),
                ("HOME".into(), "/Users/jö".into())
            ]
        );
        // Trailing NULs after the environment are ignored.
        let mut padded = procargs(1, &["/bin/x", "x", "A=1"]);
        padded.extend_from_slice(&[0, 0, 0, 0]);
        let a = parse_procargs2(&padded).unwrap();
        assert_eq!((a.argv.len(), a.env.len()), (1, 1));
    }

    #[test]
    fn netstat_lists_every_local_socket() {
        let tcp = "Active Internet connections (including servers)
Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)
tcp4       0      0  127.0.0.1.5432         *.*                    LISTEN
tcp6       0      0  ::1.3000               *.*                    LISTEN
tcp46      0      0  *.8080                 *.*                    LISTEN
tcp4       0      0  192.168.1.5.50000      17.57.144.84.443       ESTABLISHED
tcp6       0      0  fe80::1%lo0.631        *.*                    LISTEN
garbage
";
        let rows = parse_netstat(tcp);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].0, Proto::Tcp);
        assert_eq!(rows[0].1, "127.0.0.1:5432".parse().unwrap());
        assert_eq!(rows[0].2, Some(TcpState::Listen));
        assert_eq!(rows[1].1, "[::1]:3000".parse().unwrap());
        assert_eq!(rows[2].1, "0.0.0.0:8080".parse().unwrap());
        assert_eq!(rows[3].2, Some(TcpState::Established));
        assert_eq!(rows[4].1.port(), 631);
        let udp = "Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)
udp4       0      0  *.5353                 *.*
";
        let u = parse_netstat(udp);
        assert_eq!(u, vec![(Proto::Udp, "0.0.0.0:5353".parse().unwrap(), None)]);
    }

    #[test]
    fn sockets_lsof_could_not_attribute_get_the_unknown_owner() {
        let known = parse_lsof_sockets("p501\nf4\nPTCP\nn127.0.0.1:3000\nTST=LISTEN\n");
        let all = vec![
            (
                Proto::Tcp,
                "127.0.0.1:3000".parse().unwrap(),
                Some(TcpState::Listen),
            ),
            (
                Proto::Tcp,
                "127.0.0.1:5432".parse().unwrap(),
                Some(TcpState::Listen),
            ),
            (Proto::Udp, "0.0.0.0:3000".parse().unwrap(), None),
        ];
        let hidden = unattributed(&all, &known);
        assert_eq!(hidden.len(), 2, "{hidden:?}");
        assert!(hidden.iter().all(|s| s.owner == UNKNOWN_OWNER));
        assert_eq!(hidden[0].local.port(), 5432);
        assert_eq!(hidden[1].proto, Proto::Udp, "same port, other protocol");
    }

    #[test]
    fn lsof_sockets_parse_listeners_connections_and_udp() {
        let text = "p501\nf4\nPTCP\nn127.0.0.1:3000\nTST=LISTEN\nf5\nPTCP\nn[::1]:3000\nTST=LISTEN\n\
                    p77\nf9\nPTCP\nn127.0.0.1:55000->127.0.0.1:3000\nTST=ESTABLISHED\n\
                    f10\nPUDP\nn*:5353\n";
        let s = parse_lsof_sockets(text);
        assert_eq!(s.len(), 4);
        assert_eq!(s[0].owner, 501);
        assert_eq!(s[0].local, "127.0.0.1:3000".parse().unwrap());
        assert_eq!(s[0].state, Some(TcpState::Listen));
        assert_eq!(s[1].local, "[::1]:3000".parse().unwrap());
        assert_eq!(s[2].owner, 77);
        assert_eq!(s[2].remote, Some("127.0.0.1:3000".parse().unwrap()));
        assert_eq!(s[2].state, Some(TcpState::Established));
        assert_eq!(s[3].proto, Proto::Udp);
        assert_eq!(s[3].local, "0.0.0.0:5353".parse().unwrap());
        assert_eq!(s[3].state, None);
    }

    #[test]
    fn lsof_pids_are_deduplicated() {
        assert_eq!(parse_lsof_pids("p9\nf3\np2\nf1\np9\n"), vec![2, 9]);
        // A non-ASCII first character must not panic (lines are split on chars).
        assert_eq!(parse_lsof_sockets("p1\nf2\nPTCP\nnü:1\nötag\n"), Vec::new());
        assert_eq!(parse_lsof_pids(""), Vec::<u32>::new());
    }
}
