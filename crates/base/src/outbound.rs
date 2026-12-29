//! Every client that talks to another machine is made here, so that
//! `HEYA_OFFLINE` holds for all of them. This computer stays reachable.

use std::{net::IpAddr, sync::LazyLock};

use reqwest::{Client, ClientBuilder, Proxy, Url};

/// Nothing listens there, so a request that is sent to it fails at once, and
/// no name is looked up.
const NOWHERE: &str = "http://127.0.0.1:1";

static OFFLINE: LazyLock<bool> =
    LazyLock::new(|| matches!(std::env::var("HEYA_OFFLINE").as_deref(), Ok("true" | "1")));

pub fn offline() -> bool {
    *OFFLINE
}

/// Whether a connection to `host` must not be made, or its name looked up.
pub fn blocked(host: &str) -> bool {
    offline() && !this_computer(host)
}

fn this_computer(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// An HTTP client that follows the proxy settings of the system.
pub fn builder() -> ClientBuilder {
    limit(Client::builder(), offline())
}

/// An HTTP client that goes to the address itself, never through a proxy.
pub fn direct() -> ClientBuilder {
    limit(Client::builder().no_proxy(), offline())
}

/// Only the test runner sets this. Release binaries never read it.
pub fn testing() -> bool {
    cfg!(debug_assertions) && std::env::var("HEYA_TEST_LOOPBACK").as_deref() == Ok("1")
}

fn check_test_host(host: &str) {
    if !this_computer(host) {
        // A background task can swallow an ordinary network error or panic.
        // Name only the host. A URL may contain a password or a signed query.
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "Test refused a connection to {host}");
        std::process::exit(86);
    }
}

fn limit(builder: ClientBuilder, offline: bool) -> ClientBuilder {
    if !offline && testing() {
        // Check redirects too, before resolving a name.
        return builder.proxy(Proxy::custom(|url: &Url| {
            check_test_host(url.host_str().unwrap_or_default());
            None::<&'static str>
        }));
    }
    if !offline {
        return builder;
    }
    builder.proxy(Proxy::custom(|url: &Url| {
        (!url.host_str().is_some_and(this_computer)).then_some(NOWHERE)
    }))
}

/// The client of the metadata service.
pub fn metadata(root: &str) -> Result<heya_metadata_client::Client, heya_metadata_client::Error> {
    let host = Url::parse(root).ok();
    if testing()
        && let Some(host) = host.as_ref().and_then(Url::host_str)
    {
        check_test_host(host);
    }
    if host.as_ref().and_then(Url::host_str).is_some_and(blocked) {
        return Err(heya_metadata_client::Error::Base);
    }
    heya_metadata_client::Client::new(root)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::path::Path;

    use super::*;

    #[test]
    fn only_this_computer_is_this_computer() {
        for host in ["localhost", "127.0.0.1", "127.9.0.1", "[::1]", "::1"] {
            assert!(this_computer(host), "{host}");
        }
        for host in [
            "192.168.1.2",
            "0.0.0.0",
            "example.org",
            "localhost.example.org",
        ] {
            assert!(!this_computer(host), "{host}");
        }
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn a_test_refuses_other_hosts_before_connecting() {
        if std::env::var_os("HEYA_TEST_OUTBOUND_PROBE").is_some() {
            // Even a broken guard can only connect to a loopback address here.
            let client = direct()
                .resolve("outside.invalid", "127.0.0.1:1".parse().unwrap())
                .build()
                .unwrap();
            let _ = client.get("http://outside.invalid:1/private").send().await;
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "outbound::tests::a_test_refuses_other_hosts_before_connecting",
            ])
            .env_remove("HEYA_OFFLINE")
            .env("HEYA_TEST_LOOPBACK", "1")
            .env("HEYA_TEST_OUTBOUND_PROBE", "1")
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(86), "{message}");
        assert!(message.contains("outside.invalid"));
        assert!(!message.contains("/private"));
    }

    #[tokio::test]
    async fn an_offline_client_reaches_only_this_computer() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 1024]);
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
        });
        for builder in [Client::builder(), Client::builder().no_proxy()] {
            let client = limit(builder, true).build().unwrap();
            let near = client.get(format!("http://{address}/")).send().await;
            assert_eq!(near.unwrap().status(), 204);
            for far in ["http://name.invalid/", "https://192.0.2.1/"] {
                let error = client.get(far).send().await.unwrap_err();
                assert!(error.is_connect(), "{far}: {error:?}");
            }
        }
    }

    /// A client that is made past this module would reach other machines from
    /// an offline server.
    #[test]
    fn every_client_is_made_here() {
        fn read(folder: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    read(&path, found);
                    continue;
                }
                if path.extension().is_none_or(|kind| kind != "rs")
                    || path.ends_with("outbound.rs")
                    || path.to_string_lossy().ends_with("tests.rs")
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let code = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
                let metadata = code.contains("heya_metadata_client");
                for (number, line) in code.lines().enumerate() {
                    let line = line.trim();
                    if line.starts_with("//") {
                        continue;
                    }
                    let client = [
                        "Client::builder()",
                        "ClientBuilder::new",
                        "Client::new()",
                        "reqwest::get(",
                        ".no_proxy()",
                        ".proxy(",
                    ]
                    .iter()
                    .any(|past| line.contains(past))
                        || (metadata && line.contains("Client::new("));
                    let socket = [
                        "to_socket_addrs",
                        "lookup_host(",
                        "SmbClient::connect(",
                        "ServiceDaemon::new",
                    ]
                    .iter()
                    .any(|past| line.contains(past))
                        && !code.contains("outbound::");
                    if client || socket {
                        found.push(format!("{}:{}: {line}", path.display(), number + 1));
                    }
                }
            }
        }
        let mut found = Vec::new();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        read(&root.join("src"), &mut found);
        for entry in std::fs::read_dir(root.join("crates")).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                read(&src, &mut found);
            }
        }
        assert!(found.is_empty(), "{}", found.join("\n"));
    }
}
