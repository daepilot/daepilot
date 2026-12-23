//! The daemon's own key: what a device knows it by when somebody else is in between. X25519, made once, in
//! `remote.key` for this user only. The private half never leaves this file and this process.

use crate::safe;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use snow::params::DHChoice;
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::{Builder, HandshakeState};
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

pub const PATTERN: &str = "Noise_NK_25519_ChaChaPoly_SHA256";
/// What a handshake is for: an answer to one can't be used for the other.
pub const SEALED: &[u8] = b"daepilot-sealed-v1";
pub const RELAY: &[u8] = b"daepilot-relay-v1";
/// A handshake message: a new key and the seal of an empty payload.
pub const HANDSHAKE: usize = 32 + 16;

pub struct Key {
    private: [u8; 32],
    /// base64url
    pub public: String,
    /// what a relay knows this daemon by
    pub host: String,
}

/// 32 bytes as base64url.
pub fn decode(key: &str) -> Option<[u8; 32]> {
    URL_SAFE_NO_PAD.decode(key).ok()?.try_into().ok()
}

fn builder<'a>() -> Builder<'a> {
    Builder::new(PATTERN.parse().expect("snow knows it"))
}

impl Key {
    /// The one in `home`, made when there is none.
    pub fn load(home: &Path) -> Result<Key> {
        let file = home.join("remote.key");
        let kept = match std::fs::read_to_string(&file) {
            Ok(text) => decode(text.trim()),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            // it may be there: a new one would shut out every device
            Err(e) => return Err(e),
        };
        let private = match kept {
            Some(k) => k,
            None => {
                let new = safe::random();
                safe::write_bytes(&file, URL_SAFE_NO_PAD.encode(new).as_bytes())?;
                new
            }
        };
        let mut dh = DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .ok_or(ErrorKind::Unsupported)?;
        dh.set(&private);
        let public = dh.pubkey();
        Ok(Key {
            private,
            public: URL_SAFE_NO_PAD.encode(public),
            host: URL_SAFE_NO_PAD.encode(Sha256::digest(public)),
        })
    }

    /// Answers the first message of a handshake: what to send, and what is agreed on then.
    pub fn answer(&self, prologue: &[u8], first: &[u8]) -> Result<(Vec<u8>, HandshakeState)> {
        let mut h = builder()
            .prologue(prologue)
            .and_then(|b| b.local_private_key(&self.private))
            .and_then(Builder::build_responder)
            .map_err(Error::other)?;
        read(&mut h, first)?;
        Ok((write(&mut h)?, h))
    }
}

/// Starts a handshake with who has `key`: what to send first.
pub fn ask(prologue: &[u8], key: &[u8; 32]) -> Result<(Vec<u8>, HandshakeState)> {
    let mut h = builder()
        .prologue(prologue)
        .and_then(|b| b.remote_public_key(key))
        .and_then(Builder::build_initiator)
        .map_err(Error::other)?;
    Ok((write(&mut h)?, h))
}

/// Reads a handshake message. Anything but one with an empty payload is an error.
pub fn read(h: &mut HandshakeState, message: &[u8]) -> Result<()> {
    if message.len() != HANDSHAKE {
        return Err(ErrorKind::InvalidData.into());
    }
    h.read_message(message, &mut [0; HANDSHAKE])
        .map(drop)
        .map_err(Error::other)
}

fn write(h: &mut HandshakeState) -> Result<Vec<u8>> {
    let mut out = vec![0; HANDSHAKE];
    let n = h.write_message(&[], &mut out).map_err(Error::other)?;
    out.truncate(n);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe::fakes::World;

    #[test]
    fn a_key_is_made_once() {
        let w = World::new(None);
        let a = Key::load(&w.home).unwrap();
        let b = Key::load(&w.home).unwrap();
        assert!(a.public == b.public && a.host == b.host);
        assert!(a.public.len() == 43 && a.host.len() == 43 && a.public != a.host);
        let file = std::fs::read_to_string(w.home.join("remote.key")).unwrap();
        assert!(decode(&file).is_some() && file != a.public);
        // broken: a new one, and devices pair again
        std::fs::write(w.home.join("remote.key"), "x").unwrap();
        assert_ne!(Key::load(&w.home).unwrap().public, a.public);
        // there, but not to be read: left alone
        std::fs::remove_file(w.home.join("remote.key")).unwrap();
        std::fs::create_dir(w.home.join("remote.key")).unwrap();
        assert!(Key::load(&w.home).is_err());
    }

    /// As OpenSSL has it.
    #[test]
    fn the_public_half_and_the_host() {
        let w = World::new(None);
        let private: Vec<u8> = (1..=32).collect();
        let file = w.home.join("remote.key");
        std::fs::write(file, URL_SAFE_NO_PAD.encode(private)).unwrap();
        let key = Key::load(&w.home).unwrap();
        assert_eq!(key.public, "B6N8vBQgk8i3VdwbEOhstCY3StFqqFPtC9_AsrhtHHw");
        assert_eq!(key.host, "qqj_9wO1CyKX9PbhNQj3JCDZb9Aeu4TLB0RJyq72QEE");
    }

    #[test]
    fn only_the_right_key_and_purpose_answers() {
        let (w, x) = (World::new(None), World::new(None));
        let (mine, other) = (Key::load(&w.home).unwrap(), Key::load(&x.home).unwrap());
        let key = decode(&mine.public).unwrap();
        let (first, mut h) = ask(SEALED, &key).unwrap();
        assert!(other.answer(SEALED, &first).is_err());
        assert!(mine.answer(RELAY, &first).is_err());
        for cut in [0, 1, HANDSHAKE - 1] {
            assert!(mine.answer(SEALED, &first[..cut]).is_err());
        }
        assert!(mine.answer(SEALED, &[&first[..], &[0]].concat()).is_err());
        let (mut second, _) = mine.answer(SEALED, &first).unwrap();
        second[40] ^= 1;
        assert!(read(&mut h, &second).is_err());
    }
}
