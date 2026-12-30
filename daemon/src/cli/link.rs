//! The command's connection to the running daemon.

use super::NOT_RUNNING;
use crate::safe;
use crate::server::{VERSION, files, ws};
use serde_json::{Value, json};
use std::io::{BufReader, Cursor, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

const MAX: Duration = Duration::from_secs(15);

pub struct Link {
    socket: TcpStream,
    from: ws::Reader<BufReader<Box<dyn Read>>>,
    next: u64,
}

impl Link {
    /// Connects to the daemon of this home and says who it is.
    pub fn open(home: &Path) -> Result<Link, String> {
        let none = |_| NOT_RUNNING.to_string();
        // after a crash daemon.json stays, and somebody else may have taken its port since
        if !files::lock_held(home) {
            return Err(NOT_RUNNING.into());
        }
        // written in this order
        let token = files::read_token(home).ok_or(NOT_RUNNING)?;
        let info = files::read_info(home).ok_or(NOT_RUNNING)?;
        let to = SocketAddr::from((Ipv4Addr::LOCALHOST, info.port));
        let socket = TcpStream::connect_timeout(&to, Duration::from_secs(2)).map_err(none)?;
        let rest = ws::connect(&socket, MAX, "").map_err(none)?;
        let read = socket.try_clone().map_err(|e| e.to_string())?;
        for s in [&socket, &read] {
            s.set_read_timeout(Some(MAX)).map_err(|e| e.to_string())?;
        }
        let from: Box<dyn Read> = Box::new(Cursor::new(rest).chain(read));
        let mut link = Link {
            socket,
            from: ws::Reader::new(BufReader::new(from), ws::MESSAGE_MAX, false),
            next: 0,
        };
        let nonce = safe::token();
        let answer = link.call("daemon.prove", json!({ "nonce": nonce }));
        let answer = answer.map_err(|_| NOT_RUNNING)?;
        let proof = safe::proof(&token, info.port, &nonce).unwrap_or_default();
        if !safe::same(answer["proof"].as_str().unwrap_or(""), &proof) {
            return Err(NOT_RUNNING.into());
        }
        let client = json!({ "name": "daepilot", "version": VERSION });
        link.call(
            "hello",
            // the daemon's own: an older one must hear that it's to make room, and what the command asks for stays the
            // same in every version
            json!({ "protocol": info.protocol, "daemonToken": token, "client": client }),
        )?;
        Ok(link)
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next += 1;
        let ask = json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params });
        self.socket
            .write_all(&ws::client_text(&ask.to_string()))
            .map_err(|e| e.to_string())?;
        loop {
            match self.from.read() {
                Ok(ws::Message::Text(t)) => {
                    let mut v: Value = serde_json::from_str(&t).map_err(|e| e.to_string())?;
                    if v["id"] != self.next {
                        continue;
                    }
                    return match v["error"]["message"].as_str() {
                        Some(e) => Err(e.to_string()),
                        None => Ok(v["result"].take()),
                    };
                }
                Ok(ws::Message::Ping(d)) => {
                    let _ = self.socket.write_all(&ws::client_pong(&d));
                }
                Ok(ws::Message::Pong | ws::Message::Binary(_)) => {}
                Ok(ws::Message::Close) | Err(_) => {
                    return Err(format!("the daemon didn't answer {method}"));
                }
            }
        }
    }
}
