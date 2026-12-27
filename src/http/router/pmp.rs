//! The two small protocols in which a computer asks its router for a port: PCP
//! (RFC 6887) and the older NAT-PMP (RFC 6886). Both use one UDP port, and the
//! router gives a port to the computer that asks and to nobody else.
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use tokio::{net::UdpSocket, time::timeout};

use super::{Given, Problem, Way, Wish};

pub(super) const PORT: u16 = 5351;
const TCP: u8 = 6;
/// How long to wait for each try. An answer at home takes some milliseconds.
const TRIES: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
];

/// Send until something that `read` understands comes back.
async fn ask<T>(
    socket: &UdpSocket,
    question: &[u8],
    read: impl Fn(&[u8]) -> Option<T>,
) -> Option<T> {
    for wait in TRIES {
        socket.send(question).await.ok()?;
        let answer = timeout(wait, async {
            let mut buffer = [0; 1100];
            loop {
                // A closed port shows as an error here.
                let length = socket.recv(&mut buffer).await.ok()?;
                if let Some(answer) = read(&buffer[..length]) {
                    return Some(answer);
                }
            }
        });
        match answer.await {
            Ok(Some(answer)) => return Some(answer),
            Ok(None) => return None,
            Err(_) => {}
        }
    }
    None
}

/// A socket that only hears the router.
async fn socket(router: SocketAddr) -> Option<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    socket.connect(router).await.ok()?;
    Some(socket)
}

fn number(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}
fn long(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn pcp_question(wish: &Wish, seconds: u32) -> Vec<u8> {
    let mut text = vec![2, 1, 0, 0];
    text.extend(seconds.to_be_bytes());
    text.extend(wish.inside.to_ipv6_mapped().octets());
    text.extend(wish.nonce);
    text.extend([TCP, 0, 0, 0]);
    text.extend(wish.inside_port.to_be_bytes());
    text.extend(wish.outside_port.to_be_bytes());
    text.extend(Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets());
    text
}

enum Answer {
    Given {
        port: u16,
        address: Option<IpAddr>,
        seconds: u32,
    },
    Refused,
    /// The router speaks the older protocol only.
    Older,
}

fn pcp_answer(wish: &Wish, text: &[u8]) -> Option<Answer> {
    if text.first() == Some(&0) {
        return Some(Answer::Older);
    }
    if text.len() < 24 || text[0] != 2 || text[1] != 0x81 {
        return None;
    }
    // 1 is a version that the router does not speak, 4 a question that it does not know.
    match text[3] {
        0 => {}
        1 | 4 => return Some(Answer::Older),
        _ => return Some(Answer::Refused),
    }
    if text.len() < 60 || text[24..36] != wish.nonce || number(text, 40) != wish.inside_port {
        return None;
    }
    let address: [u8; 16] = text[44..60].try_into().ok()?;
    let address = Ipv6Addr::from(address).to_canonical();
    Some(Answer::Given {
        port: number(text, 42),
        address: (!address.is_unspecified()).then_some(address),
        seconds: long(text, 4),
    })
}

fn older_question(wish: &Wish, seconds: u32) -> Vec<u8> {
    let mut text = vec![0, 2, 0, 0];
    text.extend(wish.inside_port.to_be_bytes());
    let outside = if seconds == 0 { 0 } else { wish.outside_port };
    text.extend(outside.to_be_bytes());
    text.extend(seconds.to_be_bytes());
    text
}

fn older_answer(wish: &Wish, text: &[u8]) -> Option<Answer> {
    if text.len() < 8 || text[..2] != [0, 130] {
        return None;
    }
    if number(text, 2) != 0 {
        return Some(Answer::Refused);
    }
    (text.len() >= 16 && number(text, 8) == wish.inside_port).then(|| Answer::Given {
        port: number(text, 10),
        address: None,
        seconds: long(text, 12),
    })
}

fn older_address(text: &[u8]) -> Option<IpAddr> {
    (text.len() >= 12 && text[..4] == [0, 128, 0, 0])
        .then(|| IpAddr::from([text[8], text[9], text[10], text[11]]))
}

/// Ask for the port, or for the same one again. `Err(NoRouter)` when nobody answers.
pub(super) async fn open(router: SocketAddr, wish: &Wish) -> Result<Given, Problem> {
    if wish.own != wish.inside {
        // These protocols know no other computer than the one that asks.
        return Err(Problem::NoRouter);
    }
    let socket = socket(router).await.ok_or(Problem::NoRouter)?;
    let seconds = super::LEASE.as_secs() as u32;
    let read = |text: &[u8]| pcp_answer(wish, text);
    match ask(&socket, &pcp_question(wish, seconds), read).await {
        Some(Answer::Given {
            port,
            address,
            seconds,
        }) if seconds > 0 && port > 0 => {
            return Ok(Given {
                way: Way::Pcp,
                port,
                address,
                seconds,
            });
        }
        Some(Answer::Older) | None => {}
        Some(_) => return Err(Problem::Refused),
    }
    let read = |text: &[u8]| older_answer(wish, text);
    match ask(&socket, &older_question(wish, seconds), read).await {
        Some(Answer::Given { port, seconds, .. }) if seconds > 0 && port > 0 => {
            let address = ask(&socket, &[0, 0], older_address).await;
            Ok(Given {
                way: Way::NatPmp,
                port,
                address,
                seconds,
            })
        }
        Some(_) => Err(Problem::Refused),
        None => Err(Problem::NoRouter),
    }
}

/// Take the port back. True when the router confirms it.
pub(super) async fn close(router: SocketAddr, way: Way, wish: &Wish) -> bool {
    let Some(socket) = socket(router).await else {
        return false;
    };
    let answer = if way == Way::Pcp {
        ask(&socket, &pcp_question(wish, 0), |text| {
            pcp_answer(wish, text)
        })
        .await
    } else {
        ask(&socket, &older_question(wish, 0), |text| {
            older_answer(wish, text)
        })
        .await
    };
    matches!(answer, Some(Answer::Given { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wish() -> Wish {
        Wish {
            own: Ipv4Addr::LOCALHOST,
            inside: Ipv4Addr::LOCALHOST,
            inside_port: 3070,
            outside_port: 443,
            nonce: *b"twelve bytes",
        }
    }

    /// A pretend router on this computer.
    async fn router(answer: impl Fn(&[u8]) -> Option<Vec<u8>> + Send + 'static) -> SocketAddr {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let at = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0; 100];
            while let Ok((length, from)) = socket.recv_from(&mut buffer).await {
                if let Some(text) = answer(&buffer[..length]) {
                    let _ = socket.send_to(&text, from).await;
                }
            }
        });
        at
    }

    fn older(text: &[u8]) -> Vec<u8> {
        if text[1] == 0 {
            return vec![0, 128, 0, 0, 0, 0, 0, 1, 8, 8, 4, 4];
        }
        let mut answer = vec![0, 130, 0, 0, 0, 0, 0, 1];
        answer.extend(&text[4..6]);
        answer.extend(8443_u16.to_be_bytes());
        answer.extend(&text[8..12]);
        answer
    }

    #[tokio::test]
    async fn a_router_gives_the_port_and_takes_it_back() {
        let at = router(|text| {
            let mut answer = text.to_vec();
            answer[1] |= 0x80;
            answer.splice(8..24, [0; 16]);
            answer.splice(44..60, Ipv4Addr::new(8, 8, 4, 4).to_ipv6_mapped().octets());
            Some(answer)
        })
        .await;
        let given = open(at, &wish()).await.unwrap();
        assert_eq!(
            (given.way, given.port, given.seconds),
            (Way::Pcp, 443, 3600)
        );
        assert_eq!(given.address, Some(IpAddr::from([8, 8, 4, 4])));
        assert!(close(at, Way::Pcp, &wish()).await);
    }

    #[tokio::test]
    async fn an_older_router_is_asked_in_its_own_way() {
        let at = router(|text| match text[0] {
            2 => Some(vec![0, 129, 0, 1, 0, 0, 0, 1]),
            _ => Some(older(text)),
        })
        .await;
        let given = open(at, &wish()).await.unwrap();
        // It gave another port than the one that was asked for.
        assert_eq!((given.way, given.port), (Way::NatPmp, 8443));
        assert_eq!(given.address, Some(IpAddr::from([8, 8, 4, 4])));
    }

    #[tokio::test]
    async fn a_refusal_and_silence_are_told_apart() {
        let refuses = router(|text| {
            let mut answer = vec![2, text[1] | 0x80, 0, 2];
            answer.resize(24, 0);
            Some(answer)
        })
        .await;
        assert_eq!(open(refuses, &wish()).await.unwrap_err(), Problem::Refused);
        let silent = router(|_| None).await;
        assert_eq!(open(silent, &wish()).await.unwrap_err(), Problem::NoRouter);
    }
}
