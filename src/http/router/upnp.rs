//! UPnP, which most routers at home speak: a question to everybody on the
//! network, a description as XML, and then calls over HTTP. An answer can come
//! from any device, so only the word of a device about itself counts, and a
//! port that somebody else has forwarded is never touched.
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use reqwest::{Client, Url};
use tokio::{net::UdpSocket, time::timeout_at};

use super::{Given, Problem, Way, Wish};

pub(super) const EVERYBODY: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
/// How long devices have to answer.
const SEARCH: Duration = Duration::from_millis(2500);
const CALL: Duration = Duration::from_secs(5);
const MOST: usize = 512 * 1024;
/// Marks the ports that are Heya's own.
const OURS: &str = "Heya";

/// The part of a router that forwards ports.
#[derive(Debug, PartialEq)]
pub(super) struct Control {
    url: Url,
    service: String,
}

fn client() -> Option<Client> {
    crate::outbound::direct()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(CALL)
        .build()
        .ok()
}

/// Read an answer, but never more than a router has to say.
async fn text(mut answer: reqwest::Response) -> Option<String> {
    let mut all = Vec::new();
    while let Some(part) = answer.chunk().await.ok()? {
        if all.len() + part.len() > MOST {
            return None;
        }
        all.extend_from_slice(&part);
    }
    Some(String::from_utf8_lossy(&all).into_owned())
}

/// The address of the description in an answer, when it is on the same device.
fn location(answer: &str, from: IpAddr) -> Option<Url> {
    let line = answer.lines().find_map(|line| {
        line.split_once(':')
            .filter(|(name, _)| name.trim().eq_ignore_ascii_case("location"))
    })?;
    on_device(Url::parse(line.1.trim()).ok()?, from)
}

fn on_device(url: Url, device: IpAddr) -> Option<Url> {
    let host = url
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .ok()?;
    (url.scheme() == "http" && host == device).then_some(url)
}

/// The service that forwards ports in a description.
fn control(description: &str, at: &Url) -> Option<Control> {
    let document = roxmltree::Document::parse(description).ok()?;
    let named = |node: roxmltree::Node<'_, '_>, name: &str| {
        node.children()
            .find(|child| child.tag_name().name() == name)
            .and_then(|child| child.text())
            .map(|text| text.trim().to_owned())
    };
    let base = document
        .descendants()
        .find(|node| node.tag_name().name() == "URLBase")
        .and_then(|node| Url::parse(node.text()?.trim()).ok())
        .unwrap_or_else(|| at.clone());
    let device: IpAddr = at.host_str()?.trim_matches(['[', ']']).parse().ok()?;
    document
        .descendants()
        .filter(|node| node.tag_name().name() == "service")
        .find_map(|node| {
            let service = named(node, "serviceType")?;
            let forwards = service.starts_with("urn:schemas-upnp-org:service:WANIPConnection:")
                || service.starts_with("urn:schemas-upnp-org:service:WANPPPConnection:");
            let plain = service
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-'));
            if !forwards || !plain {
                return None;
            }
            let url = on_device(base.join(&named(node, "controlURL")?).ok()?, device)?;
            Some(Control { url, service })
        })
}

/// Find the router. `gateway` is where this computer sends what is not for home.
pub(super) async fn find(
    ask: SocketAddr,
    own: Ipv4Addr,
    gateway: Option<IpAddr>,
) -> Option<Control> {
    let socket = UdpSocket::bind((own, 0)).await.ok()?;
    for version in [1, 2] {
        let question = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {EVERYBODY}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\n\
             ST: urn:schemas-upnp-org:device:InternetGatewayDevice:{version}\r\n\r\n"
        );
        socket.send_to(question.as_bytes(), ask).await.ok()?;
    }
    let end = tokio::time::Instant::now() + SEARCH;
    let mut found: Vec<Url> = Vec::new();
    let mut buffer = [0; 2048];
    while let Ok(Ok((length, from))) = timeout_at(end, socket.recv_from(&mut buffer)).await {
        // Somebody who is not the router must not get to say where the port goes.
        if gateway.is_some_and(|gateway| gateway != from.ip()) {
            continue;
        }
        let answer = String::from_utf8_lossy(&buffer[..length]);
        if let Some(url) = location(&answer, from.ip())
            && !found.contains(&url)
        {
            found.push(url);
        }
        if gateway.is_some() || found.len() >= 4 {
            break;
        }
    }
    let client = client()?;
    for url in found {
        let Ok(answer) = client.get(url.clone()).send().await else {
            continue;
        };
        if let Some(control) = text(answer).await.and_then(|text| control(&text, &url)) {
            return Some(control);
        }
    }
    None
}

/// What a call failed with: the number that the router gave, or none.
type Failed = Option<u32>;

async fn call(
    control: &Control,
    action: &str,
    values: &[(&str, String)],
) -> Result<String, Failed> {
    // The values are addresses, numbers and fixed words, so none needs escaping.
    let values: String = values
        .iter()
        .map(|(name, value)| format!("<{name}>{value}</{name}>"))
        .collect();
    let service = &control.service;
    let body = format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{values}</u:{action}></s:Body></s:Envelope>"
    );
    let answer = client()
        .ok_or(None)?
        .post(control.url.clone())
        .header("content-type", "text/xml; charset=\"utf-8\"")
        .header("soapaction", format!("\"{service}#{action}\""))
        .body(body)
        .send()
        .await
        .map_err(|_| None)?;
    let good = answer.status().is_success();
    let answer = text(answer).await.ok_or(None)?;
    if good {
        Ok(answer)
    } else {
        Err(value(&answer, "errorCode").and_then(|code| code.parse().ok()))
    }
}

fn value(answer: &str, name: &str) -> Option<String> {
    let document = roxmltree::Document::parse(answer).ok()?;
    let node = document
        .descendants()
        .find(|node| node.tag_name().name() == name)?;
    Some(node.text().unwrap_or_default().trim().to_owned())
}

fn port(outside: u16) -> Vec<(&'static str, String)> {
    vec![
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", outside.to_string()),
        ("NewProtocol", "TCP".into()),
    ]
}

enum Now {
    Free,
    Ours,
    Others,
}

/// Who has the port at the router.
async fn now(control: &Control, wish: &Wish) -> Result<Now, Failed> {
    match call(
        control,
        "GetSpecificPortMappingEntry",
        &port(wish.outside_port),
    )
    .await
    {
        Ok(answer) => {
            let is = |name, what: &str| value(&answer, name).as_deref() == Some(what);
            let ours = is("NewInternalClient", &wish.inside.to_string())
                && is("NewPortMappingDescription", OURS);
            Ok(if ours { Now::Ours } else { Now::Others })
        }
        // Routers name a free port in different ways, but they do name it.
        Err(Some(_)) => Ok(Now::Free),
        Err(None) => Err(None),
    }
}

pub(super) async fn open(control: &Control, wish: &Wish) -> Result<Given, Problem> {
    match now(control, wish).await {
        Ok(Now::Others) => return Err(Problem::Taken),
        Ok(_) => {}
        Err(_) => return Err(Problem::NoRouter),
    }
    let seconds = super::LEASE.as_secs() as u32;
    let mut values = port(wish.outside_port);
    values.extend([
        ("NewInternalPort", wish.inside_port.to_string()),
        ("NewInternalClient", wish.inside.to_string()),
        ("NewEnabled", "1".into()),
        ("NewPortMappingDescription", OURS.into()),
        ("NewLeaseDuration", seconds.to_string()),
    ]);
    call(control, "AddPortMapping", &values)
        .await
        .map_err(|code| match code {
            Some(718) => Problem::Taken,
            // The router keeps a port forever or not at all. Then it would stay
            // open after the server is gone.
            Some(725) => Problem::OnlyForever,
            Some(_) => Problem::Refused,
            None => Problem::NoRouter,
        })?;
    let address = call(control, "GetExternalIPAddress", &[])
        .await
        .ok()
        .and_then(|answer| value(&answer, "NewExternalIPAddress")?.parse().ok());
    Ok(Given {
        way: Way::Upnp,
        port: wish.outside_port,
        address,
        seconds,
    })
}

/// Take the port back, when it is still Heya's own.
pub(super) async fn close(control: &Control, wish: &Wish) -> bool {
    match now(control, wish).await {
        Ok(Now::Ours) => call(control, "DeletePortMapping", &port(wish.outside_port))
            .await
            .is_ok(),
        Ok(_) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Router, http::HeaderMap, http::StatusCode, routing::get};

    use super::*;

    const DESCRIPTION: &str = r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">
        <device><serviceList><service>
        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        <controlURL>/control</controlURL></service></serviceList></device></root>"#;

    /// Who has the port, and what this pretend router says to a lease.
    type Port = Arc<Mutex<Option<(String, String)>>>;

    async fn router(port: Port, leases: bool) -> SocketAddr {
        let web = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = web.local_addr().unwrap();
        let calls = move |headers: HeaderMap, body: String| {
            let port = port.clone();
            async move {
                let action = headers["soapaction"].to_str().unwrap().to_owned();
                let mut port = port.lock().unwrap();
                let wrong = |code: u32| {
                    let text = format!("<a><errorCode>{code}</errorCode></a>");
                    (StatusCode::INTERNAL_SERVER_ERROR, text)
                };
                let good = |text: String| (StatusCode::OK, format!("<a>{text}</a>"));
                if action.contains("GetSpecific") {
                    match &*port {
                        None => wrong(714),
                        Some((client, what)) => good(format!(
                            "<NewInternalClient>{client}</NewInternalClient>\
                             <NewPortMappingDescription>{what}</NewPortMappingDescription>"
                        )),
                    }
                } else if action.contains("AddPort") {
                    if !leases {
                        return wrong(725);
                    }
                    let of = |name| value(&body, name).unwrap();
                    *port = Some((of("NewInternalClient"), of("NewPortMappingDescription")));
                    good(String::new())
                } else if action.contains("Delete") {
                    *port = None;
                    good(String::new())
                } else {
                    good("<NewExternalIPAddress>8.8.4.4</NewExternalIPAddress>".into())
                }
            }
        };
        let app = Router::new()
            .route("/root.xml", get(|| async { DESCRIPTION }))
            .route("/control", axum::routing::post(calls));
        tokio::spawn(async move { axum::serve(web, app).await });
        let search = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ask = search.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0; 1000];
            while let Ok((_, from)) = search.recv_from(&mut buffer).await {
                let answer = format!("HTTP/1.1 200 OK\r\nLocation: http://{at}/root.xml\r\n\r\n");
                let _ = search.send_to(answer.as_bytes(), from).await;
            }
        });
        ask
    }

    fn wish() -> Wish {
        Wish {
            own: Ipv4Addr::LOCALHOST,
            inside: Ipv4Addr::LOCALHOST,
            inside_port: 3070,
            outside_port: 443,
            nonce: [0; 12],
        }
    }

    async fn found(ask: SocketAddr) -> Control {
        let home = Some(IpAddr::from(Ipv4Addr::LOCALHOST));
        find(ask, Ipv4Addr::LOCALHOST, home).await.unwrap()
    }

    #[tokio::test]
    async fn a_router_forwards_renews_and_takes_back() {
        let port = Port::default();
        let control = found(router(port.clone(), true).await).await;
        for _ in 0..2 {
            let given = open(&control, &wish()).await.unwrap();
            assert_eq!((given.port, given.seconds), (443, 3600));
            assert_eq!(given.address, Some(IpAddr::from([8, 8, 4, 4])));
        }
        assert!(close(&control, &wish()).await);
        assert_eq!(*port.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn a_port_of_somebody_else_stays_as_it_is() {
        let theirs = Some(("192.168.1.9".to_owned(), "Console".to_owned()));
        let port: Port = Arc::new(Mutex::new(theirs.clone()));
        let control = found(router(port.clone(), true).await).await;
        assert_eq!(open(&control, &wish()).await.unwrap_err(), Problem::Taken);
        assert!(close(&control, &wish()).await);
        assert_eq!(*port.lock().unwrap(), theirs);
    }

    #[tokio::test]
    async fn a_port_that_would_stay_forever_is_not_opened() {
        let port = Port::default();
        let control = found(router(port.clone(), false).await).await;
        assert_eq!(
            open(&control, &wish()).await.unwrap_err(),
            Problem::OnlyForever
        );
        assert_eq!(*port.lock().unwrap(), None);
    }

    #[test]
    fn a_device_speaks_only_for_itself() {
        let from: IpAddr = "192.168.1.1".parse().unwrap();
        let answer = |url: &str| format!("HTTP/1.1 200 OK\r\nLOCATION: {url}\r\n\r\n");
        assert!(location(&answer("http://192.168.1.1:5000/a.xml"), from).is_some());
        assert!(location(&answer("http://192.168.1.2:5000/a.xml"), from).is_none());
        assert!(location(&answer("http://example.com/a.xml"), from).is_none());
        let at = Url::parse("http://192.168.1.1:5000/a.xml").unwrap();
        assert!(control(DESCRIPTION, &at).is_some());
        let elsewhere = DESCRIPTION.replace("/control", "http://192.168.1.2/control");
        assert!(control(&elsewhere, &at).is_none());
    }
}
