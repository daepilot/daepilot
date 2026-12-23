//! What comes before a WebSocket: which path, from where.

use crate::{HostId, OpenId, Stream, ws::accept_key};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::io::{Error, Result};
use std::net::IpAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HEAD_MAX: usize = 8 * 1024;

#[derive(Debug, PartialEq)]
pub enum Path {
    /// a daemon's line
    Host,
    /// a daemon fetches a device
    Accept(OpenId),
    /// a device calls a daemon
    To(HostId),
}

pub struct Asked {
    pub path: Path,
    pub forwarded: Option<IpAddr>,
    /// came with the head already
    pub rest: Vec<u8>,
}

fn id<const N: usize>(text: &str) -> Option<[u8; N]> {
    URL_SAFE_NO_PAD.decode(text).ok()?.try_into().ok()
}

/// The last one of that name: a proxy adds its own below the caller's.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let lines = head.lines().skip(1).filter_map(|l| l.split_once(':'));
    lines
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .last()
        .map(|(_, v)| v.trim())
}

/// What is asked for and the key to accept it with, or the status and text to answer.
fn read(head: &str) -> std::result::Result<(Path, String), (&'static str, &'static str)> {
    let mut first = head.lines().next().unwrap_or("").split(' ');
    let none = ("404 Not Found", "");
    let (Some("GET"), Some(path)) = (first.next(), first.next()) else {
        return Err(none);
    };
    let path = match path.split('?').next().unwrap_or("") {
        "/healthz" => return Err(("200 OK", "ok\n")),
        "/v1/host" => Path::Host,
        // an id that can't be one isn't there: told as such, with a code a web page can see
        p => match (p.strip_prefix("/v1/accept/"), p.strip_prefix("/v1/to/")) {
            (Some(a), _) => Path::Accept(id(a).ok_or(none)?),
            (_, Some(h)) => Path::To(id(h).unwrap_or_default()),
            _ => return Err(none),
        },
    };
    let has = |name: &str, word: &str| {
        header(head, name)
            .is_some_and(|v| v.split(',').any(|v| v.trim().eq_ignore_ascii_case(word)))
    };
    let key = header(head, "sec-websocket-key").filter(|_| {
        has("upgrade", "websocket")
            && has("connection", "upgrade")
            && has("sec-websocket-version", "13")
    });
    match key {
        Some(key) => Ok((path, accept_key(key))),
        None => Err(("400 Bad Request", "")),
    }
}

/// None: answered, and nothing more to do.
pub async fn handshake(s: &mut Box<dyn Stream>) -> Result<Option<Asked>> {
    let mut got = vec![];
    let end = loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        if got.len() > HEAD_MAX {
            return Err(Error::other("no handshake"));
        }
        if s.read_buf(&mut got).await? == 0 {
            return Err(Error::other("closed"));
        }
    };
    let rest = got.split_off(end);
    let head = String::from_utf8_lossy(&got);
    match read(&head) {
        Ok((path, key)) => {
            let up =
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade";
            let answer = format!("{up}\r\nSec-WebSocket-Accept: {key}\r\n\r\n");
            s.write_all(answer.as_bytes()).await?;
            s.flush().await?;
            // the last one: the proxy added it, what is before is from who called
            let forwarded = header(&head, "x-forwarded-for")
                .and_then(|v| v.rsplit(',').next()?.trim().parse().ok());
            Ok(Some(Asked {
                path,
                forwarded,
                rest,
            }))
        }
        Err((status, text)) => {
            let n = text.len();
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n{text}"
            );
            s.write_all(answer.as_bytes()).await?;
            s.shutdown().await?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(path: &str) -> String {
        format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\n"
        )
    }

    #[test]
    fn paths() {
        let path = |p: &str| read(&ask(p)).map(|(p, _)| p).map_err(|(s, _)| &s[..3]);
        let (host, one) = (
            URL_SAFE_NO_PAD.encode([7; 32]),
            URL_SAFE_NO_PAD.encode([8; 16]),
        );
        assert_eq!(path("/v1/host"), Ok(Path::Host));
        assert_eq!(path("/v1/host?a=b"), Ok(Path::Host));
        assert_eq!(path(&format!("/v1/to/{host}")), Ok(Path::To([7; 32])));
        assert_eq!(
            path(&format!("/v1/accept/{one}")),
            Ok(Path::Accept([8; 16]))
        );
        // nobody's: closed with 4404 once it's open
        assert_eq!(path("/v1/to/x"), Ok(Path::To([0; 32])));
        for no in [
            "/",
            "/v1",
            "/v1/",
            "/v1/accept/",
            "/v1/accept/x",
            "/v1/hosts",
        ] {
            assert_eq!(path(no), Err("404"), "{no}");
        }
        assert_eq!(read("GET /healthz HTTP/1.1\r\n\r\n").unwrap_err().1, "ok\n");
        assert_eq!(read("POST /healthz HTTP/1.1\r\n\r\n").unwrap_err().1, "");
        assert_eq!(
            read("GET /v1/host HTTP/1.1\r\n\r\n").unwrap_err().0,
            "400 Bad Request"
        );
        assert!(read("").is_err());
    }
}
