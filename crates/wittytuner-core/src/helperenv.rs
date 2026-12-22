// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The [`Env`] for a helper process, and what counts as "at home".
//!
//! A helper process has no one else to check where it connects, as the server does for itself. These
//! clients check each connection's address as it is resolved, and every redirect, so a name that changes
//! what it points at or a redirect can't get round them. (A client can't see an address typed as an IP
//! literal at connect time; [`check_reach`] checks one, and every driver call that takes an address from
//! elsewhere makes it.)

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use url::Url;

use crate::error::{Error, Result};
use crate::tuner::Env;

/// The level a helper logs at, as the server asks for in `WITTYMODULE_LOG`: with any
/// `WITTYMODULE_LOG_TOPICS` on, it prints debug too (the server keeps what the topic lets through).
pub fn helper_log_level(level: &str, topics: &str) -> tracing::Level {
    if !topics.trim().is_empty() {
        return tracing::Level::DEBUG;
    }
    match level.trim().to_lowercase().as_str() {
        "debug" => tracing::Level::DEBUG,
        "warn" | "warning" => tracing::Level::WARN,
        "error" | "off" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    }
}

/// How long a connection may take to be made.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolves names, and refuses the addresses a connection may not be made to.
struct Filter {
    home: bool,
}

impl Resolve for Filter {
    fn resolve(&self, name: Name) -> Resolving {
        let home = self.home;
        Box::pin(async move {
            let host = name.as_str().to_string();
            let found = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let ok: Vec<SocketAddr> = found.filter(|a| reachable(a.ip(), home)).collect();
            if ok.is_empty() {
                return Err(format!("refusing to connect to {host}").into());
            }
            Ok(Box::new(ok.into_iter()) as Addrs)
        })
    }
}

/// The redirects a helper follows: a few, to http(s) only, and not to an address it may not reach.
fn redirects(home: bool) -> Policy {
    Policy::custom(move |a| {
        let ip = a.url().host_str().and_then(literal_ip);
        if a.previous().len() >= 8 || (a.url().scheme() != "http" && a.url().scheme() != "https") {
            a.error("too many or unsafe redirects")
        } else if ip.is_some_and(|ip| !reachable(ip, home)) {
            a.error("refusing to follow a redirect to that address")
        } else {
            a.follow()
        }
    })
}

/// A client that checks each connection. `timeout` is for the whole request (none for streams). With
/// `redirect_by_hand` it follows no redirect itself: the caller does, and checks each.
pub fn client(home: bool, timeout: Option<Duration>, redirect_by_hand: bool) -> reqwest::Client {
    crate::tls::install();
    let mut b = reqwest::Client::builder()
        .dns_resolver(Arc::new(Filter { home }))
        .connect_timeout(CONNECT_TIMEOUT)
        // Some providers refuse a request that names no program.
        .user_agent("WittyMediaServer")
        // A proxy from the environment would connect for us, past the address checks here.
        .no_proxy()
        .pool_max_idle_per_host(2)
        .redirect(if redirect_by_hand { Policy::none() } else { redirects(home) });
    if let Some(t) = timeout {
        b = b.timeout(t);
    }
    b.build().unwrap_or_default()
}

/// The [`Env`] for a helper. `home` says the stream was named by the owner or a playlist on the home
/// network, so it may lead there; anything else stays on the internet.
pub fn helper_env(home: bool) -> Env {
    Env { http: client(home, Some(Duration::from_secs(30)), false), stream: client(home, None, false), ..Env::default() }
}

/// The [`Env`] for a call about this tuner.
pub fn helper_env_for(driver: &str, options: &HashMap<String, String>) -> Env {
    let opt = |k: &str| options.get(k).map(String::as_str).unwrap_or("");
    match driver {
        "iptv" => helper_env(local_playlist(opt("playlist"))),
        // A provider's panel is on the internet unless the owner put it at home.
        "xtream" => helper_env(xtream_base(opt("url")).is_some_and(|b| local_playlist(&b))),
        _ => helper_env(true),
    }
}

/// A panel's address as the owner typed it, as the xtream driver reads it: no trailing slash or the API's
/// own file names, http(s) only, no login or query. `None` when it isn't one.
fn xtream_base(raw: &str) -> Option<String> {
    let mut addr = raw.trim().trim_end_matches('/');
    for file in ["/player_api.php", "/get.php", "/xmltv.php"] {
        addr = addr.strip_suffix(file).unwrap_or(addr);
    }
    let u = Url::parse(addr).ok()?;
    if u.host_str().is_none_or(str::is_empty)
        || !matches!(u.scheme(), "http" | "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
    {
        return None;
    }
    let base = format!("{}://{}{}", u.scheme(), u.host_str()?, u.path().trim_end_matches('/'));
    crate::iptv::check_stream_url(&base, true).ok().map(|()| base)
}

/// Addresses a cloud host answers questions about itself on. No tuner lives there, wherever its address
/// came from.
const CLOUD_METADATA: [IpAddr; 3] = [
    IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
    IpAddr::V6(Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)),
    IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
];

/// The address itself when a host is typed as one (brackets and all for IPv6).
pub fn literal_ip(host: &str) -> Option<IpAddr> {
    host.trim_start_matches('[').trim_end_matches(']').parse().ok()
}

/// An address with an IPv4 address inside it written as IPv4.
fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// Says a connection may be made to an address.
pub fn reachable(ip: IpAddr, home: bool) -> bool {
    let a = unmap(ip);
    if a.is_unspecified() || CLOUD_METADATA.contains(&a) {
        return false;
    }
    home || public_addr(a)
}

/// Says a connection may be made to the host of this address, when it is typed as an IP address.
/// What isn't one is for the resolver's filter to check, as it connects.
pub fn check_reach(home: bool, url: &str) -> Result<()> {
    let ip = Url::parse(url).ok().and_then(|u| u.host_str().and_then(literal_ip));
    match ip {
        Some(ip) if !reachable(ip, home) => Err(Error::msg(format!("refusing to connect to {ip}"))),
        _ => Ok(()),
    }
}

/// The ranges that aren't the public internet. Some lead back to private networks: NAT64 and 6to4 addresses
/// embed an IPv4 one.
const NOT_INTERNET: [(&str, u8); 25] = [
    ("0.0.0.0", 8),
    ("10.0.0.0", 8),
    ("100.64.0.0", 10),
    ("127.0.0.0", 8),
    ("169.254.0.0", 16),
    ("172.16.0.0", 12),
    ("192.0.0.0", 24),
    ("192.0.2.0", 24),
    ("192.88.99.0", 24),
    ("192.168.0.0", 16),
    ("198.18.0.0", 15),
    ("198.51.100.0", 24),
    ("203.0.113.0", 24),
    ("224.0.0.0", 4),
    ("240.0.0.0", 4),
    ("::", 96),
    ("::ffff:0:0:0", 96),
    ("100::", 64),
    ("2001::", 32),
    ("2001:db8::", 32),
    ("64:ff9b:1::", 48),
    ("fc00::", 7),
    ("fe80::", 10),
    ("fec0::", 10),
    ("ff00::", 8),
];

/// Whether `a` is inside the range `net/bits` (the same family only).
fn in_prefix(a: IpAddr, net: &str, bits: u8) -> bool {
    match (a, net.parse::<IpAddr>()) {
        (IpAddr::V4(a), Ok(IpAddr::V4(n))) => {
            let mask = if bits == 0 { 0 } else { u32::MAX << (32 - u32::from(bits)) };
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), Ok(IpAddr::V6(n))) => {
            let mask = if bits == 0 { 0 } else { u128::MAX << (128 - u32::from(bits)) };
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

fn public_addr(a: IpAddr) -> bool {
    let a = unmap(a);
    if let IpAddr::V6(v6) = a {
        let b = v6.octets();
        if in_prefix(a, "64:ff9b::", 96) {
            return public_addr(IpAddr::V4(Ipv4Addr::new(b[12], b[13], b[14], b[15])));
        }
        if in_prefix(a, "2002::", 16) {
            return public_addr(IpAddr::V4(Ipv4Addr::new(b[2], b[3], b[4], b[5])));
        }
    }
    !NOT_INTERNET.iter().any(|(n, bits)| in_prefix(a, n, *bits))
}

/// Says a playlist's place is on the owner's own network: a file, an address at home or on a private
/// network, or a name only a local network can resolve. A name anyone can register can point anywhere, so
/// it doesn't count, whatever it resolves to now. The owner typed this address, so a playlist from
/// elsewhere can't choose it.
pub fn local_playlist(place: &str) -> bool {
    if !place.contains("://") {
        return !place.is_empty();
    }
    let Ok(u) = Url::parse(place) else { return false };
    let Some(h) = u.host_str() else { return false };
    if let Some(a) = literal_ip(h) {
        return match unmap(a) {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local() || in_prefix(a, "100.64.0.0", 10),
            IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
        };
    }
    local_name(h)
}

fn local_name(host: &str) -> bool {
    let host = host.to_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty() {
        return false;
    }
    if !host.contains('.') {
        return true; // "localhost" or a computer's own name
    }
    [".localhost", ".local", ".localdomain", ".lan", ".home", ".home.arpa", ".fritz.box", ".internal", ".intranet"]
        .iter()
        .any(|s| host.ends_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_counts_as_a_playlist_at_home() {
        for (p, want) in [
            ("/srv/list.m3u", true),
            ("http://192.168.1.2/x.m3u", true),
            ("http://127.0.0.1/x.m3u", true),
            ("http://localhost/x.m3u", true),
            ("http://nas.local/x.m3u", true),
            ("http://nas.lan:8000/x.m3u", true),
            ("http://mediabox/x.m3u", true),
            ("http://nas.home.arpa/x.m3u", true),
            ("http://[fd00::1]/x.m3u", true),
            ("https://iptv.example.com/x.m3u", false),
            ("http://8.8.8.8/x.m3u", false),
            ("http://nas.local.example.com/x.m3u", false),
            ("http://127.0.0.1.nip.io/x.m3u", false),
        ] {
            assert_eq!(local_playlist(p), want, "{p}");
        }
    }

    #[test]
    fn who_may_be_reached() {
        for (ip, home, away) in [
            ("8.8.8.8", true, true),
            ("192.168.1.5", true, false),
            ("10.0.0.1", true, false),
            ("100.64.0.1", true, false),
            ("127.0.0.1", true, false),
            ("::1", true, false),
            ("fd00::1", true, false),
            ("169.254.10.1", true, false),
            ("169.254.169.254", false, false),
            ("fd00:ec2::254", false, false),
            ("0.0.0.0", false, false),
            ("::", false, false),
            ("224.0.0.1", true, false),
            ("::ffff:127.0.0.1", true, false),
            ("64:ff9b::7f00:1", true, false),
            ("2002:7f00:1::", true, false),
            ("2606:4700::1", true, true),
        ] {
            let a: IpAddr = ip.parse().unwrap();
            assert_eq!(reachable(a, true), home, "{ip} from home");
            assert_eq!(reachable(a, false), away, "{ip} from the internet");
        }
    }

    #[test]
    fn literal_addresses_are_checked_up_front() {
        assert!(check_reach(false, "http://10.0.0.1/x").is_err());
        assert!(check_reach(false, "http://[::1]:8000/x").is_err());
        assert!(check_reach(true, "http://10.0.0.1/x").is_ok());
        assert!(check_reach(false, "http://some.example/x").is_ok());
        assert!(check_reach(true, "http://169.254.169.254/").is_err());
    }

    #[test]
    fn log_level_follows_the_server() {
        use tracing::Level;
        assert_eq!(helper_log_level("", ""), Level::INFO);
        assert_eq!(helper_log_level("debug", ""), Level::DEBUG);
        assert_eq!(helper_log_level("Warning", ""), Level::WARN);
        assert_eq!(helper_log_level("off", ""), Level::ERROR);
        assert_eq!(helper_log_level("error", "tv"), Level::DEBUG);
    }

    #[test]
    fn helper_env_for_reads_the_place() {
        let o: HashMap<String, String> = [("playlist".to_string(), "http://example.com/x.m3u".to_string())].into();
        // Builds without panicking for every driver kind; what it allows is tested through the clients.
        let _ = helper_env_for("iptv", &o);
        let _ = helper_env_for("xtream", &o);
        let _ = helper_env_for("network", &o);
        assert!(xtream_base("http://192.168.1.2:8080/get.php").is_some());
        assert!(xtream_base("ftp://x/").is_none());
        assert!(xtream_base("http://u:p@x/").is_none());
    }
}
