//! Which addresses are on the internet and which are at home, and who asks
//! when a request comes through a proxy.
use std::{fmt, net::IpAddr, str::FromStr};

// Exclude local, special-use, and transition networks before opening a socket.
// The IPv6 allowlist starts with assigned global unicast space.
pub(crate) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            a & 0xe000 == 0x2000
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

/// This computer or the network at home: loopback, the private ranges, the
/// shared range that VPNs use and link-local addresses.
pub(crate) fn private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || matches!(ip.octets(), [100, 64..=127, ..])
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unique_local(),
    }
}

/// An address or a network, such as `192.168.1.0/24`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    ip: IpAddr,
    bits: u8,
}

fn mask(ip: IpAddr, bits: u8) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => {
            let keep = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            IpAddr::V4((u32::from(ip) & keep).into())
        }
        IpAddr::V6(ip) => {
            let keep = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            IpAddr::V6((u128::from(ip) & keep).into())
        }
    }
}

impl Range {
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip.is_ipv4() == self.ip.is_ipv4() && mask(ip, self.bits) == self.ip
    }

    /// So much of the internet that it cannot be one home or one proxy.
    pub(crate) fn too_wide(&self) -> bool {
        self.bits < if self.ip.is_ipv4() { 8 } else { 7 }
    }

    pub(crate) fn new(ip: IpAddr, bits: u8) -> Option<Self> {
        let most = if ip.is_ipv4() { 32 } else { 128 };
        (bits <= most).then(|| Self {
            ip: mask(ip, bits),
            bits,
        })
    }
}

impl FromStr for Range {
    type Err = ();
    fn from_str(text: &str) -> Result<Self, ()> {
        let (ip, bits) = match text.trim().split_once('/') {
            Some((ip, bits)) if bits.bytes().all(|b| b.is_ascii_digit()) => {
                (ip, Some(bits.parse::<u8>().map_err(|_| ())?))
            }
            Some(_) => return Err(()),
            None => (text.trim(), None),
        };
        let given: IpAddr = ip.parse().map_err(|_| ())?;
        let ip = given.to_canonical();
        // `::ffff:192.168.1.0/120` counts its bits from the longer form.
        let shorter = if ip.is_ipv4() && given.is_ipv6() {
            96
        } else {
            0
        };
        let most = if ip.is_ipv4() { 32 } else { 128 };
        let bits = match bits {
            Some(bits) => bits.checked_sub(shorter).ok_or(())?,
            None => most,
        };
        if bits > most {
            return Err(());
        }
        Ok(Self {
            ip: mask(ip, bits),
            bits,
        })
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.ip, self.bits)
    }
}

/// What counts as home while an administrator has named nothing.
pub(crate) const USUAL: [&str; 9] = [
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "::1/128",
    "fe80::/10",
    "fc00::/7",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Networks {
    /// What an administrator named. Empty means the usual networks.
    pub(crate) home: Vec<Range>,
    /// Whose word about a client counts. Empty means nobody's.
    pub(crate) proxies: Vec<Range>,
    /// The networks of Cloudflare, when the server's own domain goes through it.
    /// Anybody can send requests from there, so only Cloudflare's own header counts.
    pub(crate) edges: Vec<Range>,
    pub(crate) usual: Vec<Range>,
}

impl Default for Networks {
    fn default() -> Self {
        Self::new(Vec::new(), Vec::new(), &[])
    }
}

/// The forwarding headers of a request, each with all its lines joined by commas.
#[derive(Clone, Copy, Default)]
pub(crate) struct Forwarded<'a> {
    pub(crate) addresses: Option<&'a str>,
    pub(crate) scheme: Option<&'a str>,
    pub(crate) host: Option<&'a str>,
    /// `CF-Connecting-IP`, which Cloudflare writes and nobody can choose.
    pub(crate) visitor: Option<&'a str>,
    /// Another header that only a proxy adds, such as `Forwarded`.
    pub(crate) other: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Client {
    pub(crate) address: Option<IpAddr>,
    pub(crate) home: bool,
    /// The trusted proxy that the request came through.
    pub(crate) proxy: Option<IpAddr>,
    /// Somebody who is not trusted sent forwarding headers.
    pub(crate) ignored: bool,
    pub(crate) https: bool,
    pub(crate) host: Option<String>,
}

impl Networks {
    /// `own` are the networks of this server. Only the IPv6 ones add to the
    /// usual list: a public IPv4 network is shared with strangers.
    pub(crate) fn new(home: Vec<Range>, proxies: Vec<Range>, own: &[Range]) -> Self {
        let mut usual: Vec<Range> = USUAL.iter().filter_map(|r| r.parse().ok()).collect();
        for range in own {
            let home = range.ip.is_ipv6() && range.bits >= 64 && public_ip(range.ip);
            if home && !usual.contains(range) {
                usual.push(*range);
            }
        }
        Self {
            home,
            proxies,
            edges: Vec::new(),
            usual,
        }
    }

    pub(crate) fn with_edges(self, edges: Vec<Range>) -> Self {
        Self { edges, ..self }
    }

    pub(crate) fn at_home(&self, ip: IpAddr) -> bool {
        let named = if self.home.is_empty() {
            &self.usual
        } else {
            &self.home
        };
        named.iter().any(|range| range.contains(ip))
    }

    fn trusted(&self, ip: IpAddr) -> bool {
        self.edge(ip) || self.proxies.iter().any(|r| r.contains(ip))
    }

    fn edge(&self, ip: IpAddr) -> bool {
        self.edges.iter().any(|r| r.contains(ip))
    }

    /// Read from the right: each proxy adds the address it was asked from at
    /// the end, so what lies left of the first stranger is only a claim.
    pub(crate) fn client(&self, peer: Option<IpAddr>, sent: Forwarded<'_>) -> Client {
        let peer = peer.map(|ip| ip.to_canonical());
        let any =
            sent.other || sent.addresses.is_some() || sent.scheme.is_some() || sent.host.is_some();
        let plain = |ignored: bool| Client {
            address: peer,
            // Behind a proxy that nobody named, the real place is not known.
            home: !ignored && peer.is_some_and(|ip| self.at_home(ip)),
            proxy: None,
            ignored,
            https: false,
            host: None,
        };
        let Some(proxy) = peer.filter(|ip| self.trusted(*ip)) else {
            return plain(any);
        };
        let mut address = None;
        let mut known = true;
        let hops = sent.addresses.unwrap_or_default().rsplit(',').map(hop);
        for ip in std::iter::once(Some(proxy)).chain(hops) {
            let Some(ip) = ip else {
                known = false;
                break;
            };
            if self.edge(ip) {
                // Nobody asks Cloudflare from a private address.
                let visitor = sent.visitor.and_then(hop).filter(|ip| public_ip(*ip));
                known = visitor.is_some();
                address = visitor.or(Some(ip));
                break;
            }
            address = Some(ip);
            if !self.trusted(ip) {
                break;
            }
        }
        let last = |text: Option<&str>| {
            let text = text?.rsplit(',').next()?.trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        Client {
            address: address.or(peer),
            // Without a readable address only the proxy is known, not who asked.
            home: known && address.is_some_and(|ip| self.at_home(ip)),
            proxy: Some(proxy),
            ignored: false,
            https: last(sent.scheme).is_some_and(|s| s.eq_ignore_ascii_case("https")),
            host: last(sent.host),
        }
    }
}

/// One entry of `X-Forwarded-For`. Some proxies add a port.
fn hop(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    let ip = text
        .parse::<IpAddr>()
        .ok()
        .or_else(|| text.parse::<std::net::SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| text.strip_prefix('[')?.strip_suffix(']')?.parse().ok())?;
    Some(ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_at_home_is_not_on_the_internet() {
        for home in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.0.1",
            "192.168.1.2",
            "100.100.0.1",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:192.168.1.2",
        ] {
            let ip = home.parse().unwrap();
            assert!(private_ip(ip) && !public_ip(ip), "{home}");
        }
        for away in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "2606:4700::1111"] {
            assert!(!private_ip(away.parse().unwrap()), "{away}");
        }
    }

    fn ranges(list: &[&str]) -> Vec<Range> {
        list.iter().map(|r| r.parse().unwrap()).collect()
    }
    fn ask(net: &Networks, peer: &str, addresses: Option<&str>) -> (String, bool, bool) {
        let sent = Forwarded {
            addresses,
            ..Default::default()
        };
        let c = net.client(Some(peer.parse().unwrap()), sent);
        (c.address.unwrap().to_string(), c.home, c.ignored)
    }
    fn is(address: &str, home: bool, ignored: bool) -> (String, bool, bool) {
        (address.into(), home, ignored)
    }

    #[test]
    fn ranges_are_read_and_written_in_one_form() {
        for (given, written) in [
            ("192.168.1.7", "192.168.1.7/32"),
            (" 192.168.1.7/24 ", "192.168.1.0/24"),
            ("::ffff:192.168.1.7/120", "192.168.1.0/24"),
            ("fd12::5/8", "fd00::/8"),
            ("0.0.0.0/0", "0.0.0.0/0"),
        ] {
            assert_eq!(given.parse::<Range>().unwrap().to_string(), written);
        }
        for wrong in [
            "",
            "home",
            "1.2.3.4/33",
            "::1/129",
            "1.2.3.4/",
            "1.2.3.4/+8",
            "1.2.3/8",
            "::ffff:1.2.3.4/8",
        ] {
            assert!(wrong.parse::<Range>().is_err(), "{wrong}");
        }
        for wide in ["::/0", "0.0.0.0/1", "2000::/3"] {
            assert!(wide.parse::<Range>().unwrap().too_wide());
        }
        assert!(!"10.0.0.0/8".parse::<Range>().unwrap().too_wide());
        assert!(
            !"0.0.0.0/0"
                .parse::<Range>()
                .unwrap()
                .contains("::1".parse().unwrap())
        );
    }

    #[test]
    fn nobody_is_believed_without_a_trusted_proxy() {
        let net = Networks::default();
        assert_eq!(
            ask(&net, "192.168.1.5", None),
            is("192.168.1.5", true, false)
        );
        assert_eq!(
            ask(&net, "::ffff:192.168.1.5", None),
            is("192.168.1.5", true, false)
        );
        assert_eq!(ask(&net, "8.8.8.8", None), is("8.8.8.8", false, false));
        // The address stays that of the connection, and it is not home.
        assert_eq!(
            ask(&net, "10.0.0.56", Some("192.168.1.5")),
            is("10.0.0.56", false, true)
        );
    }

    #[test]
    fn a_trusted_proxy_tells_the_client() {
        let net = Networks::new(vec![], ranges(&["10.0.0.0/24"]), &[]);
        assert_eq!(
            ask(&net, "10.0.0.56", Some("100.100.1.2")),
            is("100.100.1.2", true, false)
        );
        assert_eq!(
            ask(&net, "10.0.0.56", Some("8.8.8.8:4433")),
            is("8.8.8.8", false, false)
        );
        // What the client wrote itself stands on the left and is not used.
        assert_eq!(
            ask(&net, "10.0.0.56", Some("192.168.1.5, 8.8.8.8")),
            is("8.8.8.8", false, false)
        );
        assert_eq!(
            ask(&net, "10.0.0.56", Some("8.8.8.8, 10.0.0.9")),
            is("8.8.8.8", false, false)
        );
        // Nothing readable: the proxy's address, and not home.
        assert_eq!(ask(&net, "10.0.0.56", None), is("10.0.0.56", false, false));
        assert_eq!(
            ask(&net, "10.0.0.56", Some("192.168.1.5, unknown")),
            is("10.0.0.56", false, false)
        );
        assert_eq!(
            ask(&net, "10.0.0.56", Some("unknown, 10.0.0.9")),
            is("10.0.0.9", false, false)
        );
    }

    #[test]
    fn a_stranger_at_cloudflare_cannot_say_that_it_is_at_home() {
        let net = Networks::new(vec![], ranges(&["10.0.0.0/24"]), &[])
            .with_edges(ranges(&["104.16.0.0/13", "2a06:98c0::/29"]));
        let ask = |peer: &str, addresses, visitor| {
            let sent = Forwarded {
                addresses: Some(addresses),
                visitor,
                ..Default::default()
            };
            let c = net.client(Some(peer.parse().unwrap()), sent);
            (c.address.unwrap().to_string(), c.home)
        };
        let far = ("8.8.8.8".to_owned(), false);
        let edge = ("104.16.0.1".to_owned(), false);
        let lie = "192.168.1.5";
        assert_eq!(ask("104.16.0.1", lie, Some("8.8.8.8")), far);
        assert_eq!(ask("104.16.0.1", lie, None), edge);
        assert_eq!(ask("104.16.0.1", lie, Some(lie)), edge);
        // Through a proxy at home as well.
        let both = "192.168.1.5, 104.16.0.1";
        assert_eq!(ask("10.0.0.56", both, Some("8.8.8.8")), far);
        // Who does not come from Cloudflare cannot use its header.
        assert_eq!(ask("10.0.0.56", "8.8.8.8", Some("9.9.9.9")), far);
    }

    #[test]
    fn named_networks_replace_the_usual_ones() {
        let net = Networks::new(ranges(&["192.168.1.0/24"]), vec![], &[]);
        assert!(ask(&net, "192.168.1.5", None).1);
        assert!(!ask(&net, "192.168.2.5", None).1);
    }

    #[test]
    fn scheme_and_host_count_only_from_a_trusted_proxy() {
        let sent = Forwarded {
            scheme: Some("http, HTTPS"),
            host: Some("a.example, b.example"),
            ..Default::default()
        };
        let from = |net: &Networks| {
            let c = net.client(Some("10.0.0.56".parse().unwrap()), sent);
            (c.https, c.host)
        };
        assert_eq!(from(&Networks::default()), (false, None));
        let net = Networks::new(vec![], ranges(&["10.0.0.56"]), &[]);
        assert_eq!(from(&net), (true, Some("b.example".into())));
    }

    #[test]
    fn the_ipv6_network_of_the_server_is_home() {
        let own = ranges(&[
            "2a01:4f8:1:2::7/64",
            "8.8.8.8/24",
            "2a01:4f8::/32",
            "fe80::1/64",
        ]);
        let net = Networks::new(vec![], vec![], &own);
        assert!(ask(&net, "2a01:4f8:1:2::9", None).1);
        assert!(!ask(&net, "2a01:4f8:1:3::9", None).1);
        assert!(!ask(&net, "8.8.8.9", None).1);
        assert_eq!(net.usual.len(), USUAL.len() + 1);
    }
}
