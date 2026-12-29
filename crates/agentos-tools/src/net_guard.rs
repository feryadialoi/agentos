//! Pre-execution check that refuses shell commands naming internal hosts.
//!
//! This is a **lexical** check on the command text, not a network policy.
//! It stops the obvious cases, `curl http://127.0.0.1:4096`, `wget
//! http://memoryos:8080`, `nc worker 4097`, the cloud metadata address, and
//! the usual spellings of an address (decimal, hex, octal, short dotted
//! forms, IPv6 and IPv4-mapped IPv6). It cannot stop a command that gets to
//! an internal host without naming one: a public DNS name that resolves to a
//! private address, a redirect from a public URL, a value built at run time
//! (`$(printf ...)`, base64, a script file written earlier), or a program
//! that reads the address from a file. An OS network policy is the real
//! control; this narrows what an approved or injected command can do by
//! accident or by a careless prompt.
//!
//! Hostnames of the deployment (compose service names) are refused only
//! where they act as a host: after `scheme://`, as `name:port`, or as a word
//! of a command that also runs a network client. Plain words such as
//! `worker` in `ls worker/` or `echo worker` stay allowed.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Compose service names and well-known internal hostnames.
const INTERNAL_HOSTS: &[&str] = &[
    "agentos",
    "memoryos",
    "worker",
    "mac-relay",
    "host.docker.internal",
    "gateway.docker.internal",
    "metadata",
    "metadata.google.internal",
];

/// Hostname suffixes that name internal networks.
const INTERNAL_SUFFIXES: &[&str] = &[".internal", ".local", ".localdomain", ".lan"];

/// Programs that open network connections from a command line.
const NETWORK_CLIENTS: &[&str] = &[
    "curl", "wget", "nc", "ncat", "netcat", "socat", "telnet", "ssh", "scp", "sftp", "ftp", "ping",
    "dig", "nslookup", "host", "http", "https", "xh", "openssl", "nmap",
];

/// Returns the reason a command is refused, or `None` when it names no
/// internal host or address.
pub fn internal_target(command: &str) -> Option<String> {
    for segment in command.split([';', '\n', '|', '&']) {
        let words: Vec<&str> = segment
            .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '(' | ')'))
            .filter(|word| !word.is_empty())
            .collect();
        let runs_client = words.iter().any(|word| {
            let program = word.rsplit('/').next().unwrap_or(word);
            NETWORK_CLIENTS.contains(&program)
        });
        for word in &words {
            if let Some(reason) = word_target(word, runs_client) {
                return Some(reason);
            }
        }
    }
    None
}

fn word_target(word: &str, runs_client: bool) -> Option<String> {
    // Addresses and `localhost` are refused wherever they appear in the
    // word: `--url=http://127.0.0.1/x`, `-H Host:localhost`, `[::1]:80`.
    for piece in word
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_' | '%')))
    {
        if let Some(reason) = literal_target(piece) {
            return Some(reason);
        }
    }
    // Service names count only where they are a host.
    let host = host_of(word, runs_client)?;
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let internal = INTERNAL_HOSTS.contains(&host.as_str())
        || INTERNAL_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix));
    internal.then(|| format!("internal host `{host}`"))
}

/// The host a word names when it reads as a URL, `host:port`, or (in a
/// command that runs a network client) a bare host.
fn host_of(word: &str, runs_client: bool) -> Option<&str> {
    let after_scheme = word.split_once("://").map(|(_, rest)| rest);
    let rest = after_scheme.unwrap_or(word);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let has_port = port.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if after_scheme.is_some() || has_port || runs_client {
        (!host.is_empty()).then_some(host)
    } else {
        None
    }
}

/// `localhost` names and IP literals in any common spelling.
fn literal_target(piece: &str) -> Option<String> {
    for name in piece.split(':') {
        let lower = name.trim_matches('.').to_ascii_lowercase();
        if lower == "localhost"
            || lower.ends_with(".localhost")
            || lower == "ip6-localhost"
            || lower == "ip6-loopback"
        {
            return Some(format!("loopback name `{lower}`"));
        }
    }
    // IPv6 (with an optional `%zone`): the piece holds two or more colons.
    if piece.matches(':').count() >= 2 {
        let bare = piece.split('%').next().unwrap_or(piece).trim_matches(':');
        for candidate in [piece.split('%').next().unwrap_or(piece), bare] {
            if let Ok(address) = candidate.parse::<Ipv6Addr>() {
                return internal_v6(address).then(|| format!("internal address `{piece}`"));
            }
        }
        // `host:port` pieces of an IPv4 address such as `127.0.0.1:4096`.
        let head = piece.split(':').next().unwrap_or(piece);
        return ipv4_of(head)
            .filter(|address| internal_v4(*address))
            .map(|_| format!("internal address `{head}`"));
    }
    let head = piece.split(':').next().unwrap_or(piece);
    ipv4_of(head)
        .filter(|address| internal_v4(*address))
        .map(|_| format!("internal address `{head}`"))
}

/// Parses an IPv4 address the way `inet_aton` does: one to four parts, each
/// decimal, `0x` hex or leading-zero octal. A bare number counts only when
/// it is at least 2^24 or written in hex, so ordinary arguments (`-n 10`,
/// `sleep 5`) are not read as addresses.
fn ipv4_of(text: &str) -> Option<Ipv4Addr> {
    if text.is_empty() {
        return None;
    }
    let parts: Vec<&str> = text.split('.').collect();
    if parts.len() > 4 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    // Two and three part forms (`127.1`) are read only for loopback: a
    // version such as `10.0` or `10.1.2` is not an address.
    if matches!(parts.len(), 2 | 3) && parts[0] != "127" {
        return None;
    }
    let mut numbers = Vec::with_capacity(parts.len());
    for part in &parts {
        let number = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16).ok()?
        } else if part.len() > 1 && part.starts_with('0') {
            u64::from_str_radix(part, 8).ok()?
        } else {
            part.parse::<u64>().ok()?
        };
        numbers.push(number);
    }
    if numbers.len() == 1 {
        let hex = text.starts_with("0x") || text.starts_with("0X");
        if !hex && numbers[0] < (1 << 24) {
            return None;
        }
    }
    let last_bits = 8 * (5 - numbers.len() as u32);
    let (init, last) = numbers.split_at(numbers.len() - 1);
    if init.iter().any(|n| *n > 255) || last[0] >= (1u64 << last_bits) {
        return None;
    }
    let mut value: u64 = last[0];
    for (index, n) in init.iter().enumerate() {
        value |= n << (8 * (3 - index as u32));
    }
    Some(Ipv4Addr::from(value as u32))
}

/// Whether an address is not one of the public internet.
pub fn internal_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            internal_v4(v4) || v4.is_broadcast() || v4.is_multicast() || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            // `64:ff9b::/96` leads to the IPv4 address at its end.
            let [a, b, .., high, low] = v6.segments();
            let [c, d] = high.to_be_bytes();
            let [e, f] = low.to_be_bytes();
            let translated = (a, b) == (0x64, 0xff9b) && internal_v4(Ipv4Addr::new(c, d, e, f));
            internal_v6(v6) || v6.is_multicast() || translated
        }
    }
}

fn internal_v4(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();
    address.is_loopback()
        || address.is_unspecified()
        || address.is_private()
        || address.is_link_local()
        || (a == 100 && (64..128).contains(&b))
}

fn internal_v6(address: Ipv6Addr) -> bool {
    if let Some(v4) = address.to_ipv4_mapped() {
        return internal_v4(v4);
    }
    let first = address.segments()[0];
    address.is_loopback()
        || address.is_unspecified()
        || (first & 0xfe00) == 0xfc00
        || (first & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::internal_target;

    #[test]
    fn refuses_loopback_private_link_local_and_metadata() {
        for command in [
            "curl http://127.0.0.1:4096/api/runs",
            "curl -s localhost:4096",
            "curl http://LOCALHOST./x",
            "curl http://foo.localhost/",
            "wget -qO- http://169.254.169.254/latest/meta-data/",
            "curl http://10.0.0.5:8080",
            "curl http://172.16.3.4",
            "curl http://172.31.255.255",
            "curl http://192.168.1.1/",
            "curl http://100.64.0.1/",
            "curl http://0.0.0.0:4096",
            "curl 'http://127.0.0.1:4096'",
            "curl --url=http://127.0.0.1/x",
            "echo hi && curl http://127.1:4096",
            "curl http://2130706433:4096",
            "curl http://0x7f000001",
            "curl http://0177.0.0.1",
            "curl http://[::1]:4096/",
            "curl http://[::ffff:127.0.0.1]/",
            "curl http://[fd00:ec2::254]/",
            "curl http://[fe80::1%25eth0]/",
            "curl http://metadata.google.internal/computeMetadata/v1/",
            "nc 127.0.0.1 4096",
            "python3 -c 'import urllib.request as u; u.urlopen(\"http://127.0.0.1:4096\")'",
        ] {
            assert!(
                internal_target(command).is_some(),
                "should refuse: {command}"
            );
        }
    }

    #[test]
    fn refuses_the_deployment_service_names_as_hosts() {
        for command in [
            "curl http://memoryos:8080/health",
            "curl -s http://worker:4097/mcp",
            "wget http://mac-relay:4098/mcp",
            "curl http://agentos:4096",
            "curl http://user:pw@memoryos/x",
            "nc worker 4097",
            "curl memoryos",
            "ping mac-relay",
            "curl http://thing.internal/",
            "echo ok; curl http://MemoryOS:8080",
        ] {
            assert!(
                internal_target(command).is_some(),
                "should refuse: {command}"
            );
        }
    }

    #[test]
    fn allows_public_hosts_and_ordinary_commands() {
        for command in [
            "curl https://example.com/api?x=1",
            "curl -s https://api.github.com/repos/a/b",
            "wget https://1.1.1.1/",
            "curl http://8.8.8.8/",
            "curl http://172.32.0.1/",
            "curl http://100.128.0.1/",
            "curl http://[2606:4700:4700::1111]/",
            "git clone https://github.com/a/b.git",
            "ls worker/",
            "echo worker memoryos agentos",
            "git log --author=worker",
            "cat worker.txt",
            "sleep 10",
            "head -n 100 file.txt",
            "seq 1 192",
            "echo 1700000000",
            "cargo test -p agentos-tools",
            "grep -rn localhost_is_not_a_word_here src",
            "ls /workspace/agentos",
            "printf '%s' 10.0",
        ] {
            assert_eq!(internal_target(command), None, "should allow: {command}");
        }
    }
}
