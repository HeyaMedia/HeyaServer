use std::net::Ipv6Addr;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use super::{Error, Kind};

const INVALID: &str =
    "expected smb://HOST[:PORT]/SHARE[/PATH] without credentials, query or fragment";
const KEEP: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A share and a path in it. A URL never carries credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    /// Lowercase DNS name or IP address. IPv6 without brackets.
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) share: String,
    /// `/`-separated and relative to the share. Empty for the root.
    pub(crate) path: String,
}

impl Location {
    pub(crate) fn new(host: &str, port: u16, share: &str, folder: &str) -> Result<Self, Error> {
        let invalid = || Error::new(Kind::Other, "invalid SMB host, port or share");
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        let host = host
            .parse::<Ipv6Addr>()
            .ok()
            .map(|ip| ip.to_string())
            .or_else(|| dns(host))
            .ok_or_else(invalid)?;
        if port == 0 || !safe(share) {
            return Err(invalid());
        }
        Ok(Self {
            host,
            port,
            share: share.to_owned(),
            path: path(folder)?,
        })
    }

    pub(crate) fn parse(value: &str) -> Result<Self, Error> {
        parse(value).ok_or_else(|| Error::new(Kind::Other, INVALID))
    }

    pub(crate) fn url(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut url = format!("smb://{host}");
        if self.port != 445 {
            url.push_str(&format!(":{}", self.port));
        }
        for part in std::iter::once(self.share.as_str()).chain(self.path.split('/')) {
            if !part.is_empty() {
                url.push('/');
                url.extend(utf8_percent_encode(part, KEEP));
            }
        }
        url
    }
}

/// The address `smb2` dials.
pub(super) fn addr(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn parse(value: &str) -> Option<Location> {
    if value.len() > 4096 || value.contains(['?', '#']) {
        return None;
    }
    let (scheme, tail) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("smb") {
        return None;
    }
    let tail = tail.replace('\\', "/");
    let (authority, rest) = tail.split_once('/')?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (ip, tail) = bracketed.split_once(']')?;
            let port = match tail {
                "" => None,
                tail => Some(tail.strip_prefix(':')?),
            };
            (ip.parse::<Ipv6Addr>().ok()?.to_string(), port)
        }
        None => match authority.split_once(':') {
            Some((host, port)) => (dns(host)?, Some(port)),
            None => (dns(authority)?, None),
        },
    };
    let port = match port {
        None => 445,
        Some(port) if port.bytes().all(|b| b.is_ascii_digit()) => {
            port.parse().ok().filter(|p| *p != 0)?
        }
        Some(_) => return None,
    };
    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let share = component(parts.next()?).filter(|share| safe(share))?;
    let path = parts
        .map(component)
        .filter(|part| part.as_deref() != Some("."))
        .collect::<Option<Vec<_>>>()?
        .join("/");
    Some(Location {
        host,
        port,
        share,
        path,
    })
}

fn dns(host: &str) -> Option<String> {
    let valid = host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    valid.then(|| host.to_ascii_lowercase())
}

fn component(value: &str) -> Option<String> {
    let value = percent_decode_str(value).decode_utf8().ok()?.into_owned();
    (value == "." || safe(&value)).then_some(value)
}

fn safe(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

/// Whether `value` uses the `smb` scheme, valid or not.
pub(crate) fn is_url(value: &str) -> bool {
    value
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("smb"))
}

/// A share-relative path with `/` separators. Rejects `..` and drops empty and `.` parts.
pub(crate) fn path(value: &str) -> Result<String, Error> {
    let parts = value
        .split(['/', '\\'])
        .filter(|part| !matches!(*part, "" | "."))
        .map(|part| safe(part).then_some(part))
        .collect::<Option<Vec<_>>>();
    match parts {
        Some(parts) if value.len() <= 4096 => Ok(parts.join("/")),
        _ => Err(Error::new(Kind::Other, "invalid SMB path")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(host: &str, port: u16, share: &str, path: &str) -> Location {
        Location {
            host: host.into(),
            port,
            share: share.into(),
            path: path.into(),
        }
    }

    #[test]
    fn parses_hosts_ports_and_paths() {
        let cases = [
            (
                "smb://192.168.10.10/storage",
                location("192.168.10.10", 445, "storage", ""),
            ),
            (
                "SMB://NAS.Local:4450/Media/",
                location("nas.local", 4450, "Media", ""),
            ),
            (
                "smb://nas/storage/Movies/Christmas%20Films/./x",
                location("nas", 445, "storage", "Movies/Christmas Films/x"),
            ),
            (
                "smb://nas//storage//TV\\Anime",
                location("nas", 445, "storage", "TV/Anime"),
            ),
            (
                "smb://[FE80::1]:445/share",
                location("fe80::1", 445, "share", ""),
            ),
            (
                "smb://nas/share/Ame\u{301}lie",
                location("nas", 445, "share", "Ame\u{301}lie"),
            ),
        ];
        for (url, expected) in cases {
            assert_eq!(Location::parse(url).unwrap(), expected, "{url}");
        }
    }

    #[test]
    fn rejects_credentials_traversal_and_junk() {
        for url in [
            "smb://user:secret@nas/share",
            "smb://user@nas/share",
            "smb://nas/share/../other",
            "smb://nas/share/a/%2E%2E/b",
            "smb://nas/share/a%2Fb",
            "smb://nas/share/a%5Cb",
            "smb://nas/share?x=1",
            "smb://nas/share#top",
            "smb://nas",
            "smb://nas/",
            "smb://nas:0/share",
            "smb://nas:99999/share",
            "smb://nas:+445/share",
            "smb://nas/./share",
            "smb://-nas/share",
            "smb://[nas]/share",
            "smb://nas/share/%00",
            "http://nas/share",
            "nas/share",
        ] {
            assert!(Location::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn writes_canonical_urls() {
        let url = "smb://NAS:445/storage/Movies/Am%C3%A9lie (2001)";
        assert_eq!(
            Location::parse(url).unwrap().url(),
            "smb://nas/storage/Movies/Am%C3%A9lie%20%282001%29"
        );
        assert_eq!(
            location("fe80::1", 4450, "s", "").url(),
            "smb://[fe80::1]:4450/s"
        );
        assert_eq!(addr("fe80::1", 4450), "[fe80::1]:4450");
    }

    #[test]
    fn recognizes_the_scheme_in_any_case() {
        assert!(is_url("SMB://nas/share") && is_url("smb://"));
        assert!(!is_url("/Volumes/smb://x") && !is_url("/srv/media") && !is_url("smbx://nas/s"));
    }

    #[test]
    fn normalizes_share_paths() {
        assert_eq!(path("").unwrap(), "");
        assert_eq!(
            path("/Movies\\Hallmark//./x.mkv").unwrap(),
            "Movies/Hallmark/x.mkv"
        );
        assert!(path("Movies/../../etc").is_err());
        assert!(path("..").is_err());
        assert!(path("a/\u{7}").is_err());
    }
}
