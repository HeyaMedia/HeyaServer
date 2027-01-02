//! Test clients may reach fixtures on this computer, including after a redirect.
use std::net::IpAddr;

pub(crate) fn guard(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    if !cfg!(debug_assertions) || std::env::var("HEYA_TEST_LOOPBACK").as_deref() != Ok("1") {
        return builder;
    }
    builder.proxy(reqwest::Proxy::custom(|url: &reqwest::Url| {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        if !host.eq_ignore_ascii_case("localhost")
            && !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        {
            // A worker might catch an error or panic. Report only the host.
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "Test refused a connection to {host}");
            std::process::exit(86);
        }
        None::<&'static str>
    }))
}
