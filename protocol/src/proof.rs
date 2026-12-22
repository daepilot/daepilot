//! How a daemon shows that it is the one that wrote `daemon.token` (`daemon.prove`): whoever has the port of a daemon
//! that crashed can't.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

/// The answer to `nonce` of the daemon on `port` that knows `token`. None: not 32 bytes as base64url.
pub fn proof(token: &str, port: u16, nonce: &str) -> Option<String> {
    let bytes = URL_SAFE_NO_PAD.decode(nonce).ok()?;
    let said = format!("daepilot-daemon-v1:{port}:{nonce}");
    (bytes.len() == 32)
        .then(|| URL_SAFE_NO_PAD.encode(hmac_sha256(token.as_bytes(), said.as_bytes())))
}

/// RFC 2104.
fn hmac_sha256(key: &[u8], text: &[u8]) -> [u8; 32] {
    let mut block = [0; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::digest([&block.map(|b| b ^ 0x36), text].concat());
    Sha256::digest([&block.map(|b| b ^ 0x5c), &inner[..]].concat()).into()
}

/// Equal, in time that doesn't tell how much of it matched.
pub fn same(a: &str, b: &str) -> bool {
    let differ = a
        .bytes()
        .zip(b.bytes())
        .fold(0, |all, (x, y)| all | (x ^ y));
    a.len() == b.len() && std::hint::black_box(differ) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4231, cases 2 and 6.
    #[test]
    fn a_proof_is_an_hmac() {
        for (key, text, mac) in [
            (
                &b"Jefe"[..],
                "what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                &[0xaa; 131],
                "Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ] {
            let got = hmac_sha256(key, text.as_bytes());
            assert_eq!(got.map(|b| format!("{b:02x}")).concat(), mac);
        }
    }

    #[test]
    fn a_proof_is_for_one_token_port_and_nonce() {
        let nonce = URL_SAFE_NO_PAD.encode([7; 32]);
        let right = proof("a", 1, &nonce);
        assert!(right.is_some());
        assert_ne!(right, proof("b", 1, &nonce));
        assert_ne!(right, proof("a", 2, &nonce));
        assert_ne!(right, proof("a", 1, &URL_SAFE_NO_PAD.encode([8; 32])));
        for bad in [
            "",
            &nonce[1..],
            &format!("{nonce}AAAA"),
            &format!("{nonce}="),
        ] {
            assert_eq!(proof("a", 1, bad), None, "{bad}");
        }
    }
}
