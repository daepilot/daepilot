//! `wss://`, with a certificate of one's own. A program of its own: which roots a daemon trusts comes from its
//! environment.

#[path = "../../daemon/tests/common/mod.rs"]
mod common;
mod running;

use common::site::{Phone, Site};
use common::{Home, wait_for};
use daepilot::server::{Limits, ws};
use running::Running;
use serde_json::json;

#[test]
fn a_certificate_of_ones_own() {
    let files = Home::new();
    let write = |name: &str, text: String| {
        let p = files.0.join(name);
        std::fs::write(&p, text).unwrap();
        p.to_str().unwrap().to_string()
    };
    let made = |name: &str| {
        let made = rcgen::generate_simple_self_signed([name.to_string()]).unwrap();
        (made.cert.pem(), made.signing_key.serialize_pem())
    };
    let ((cert, key), (other, _)) = (made("127.0.0.1"), made("127.0.0.1"));
    let (cert, key, other) = (
        write("cert", cert),
        write("key", key),
        write("other", other),
    );
    let relay = Running::new(&["--cert", &cert, "--key", &key, "--rate", "1000000000"]);
    let url = format!("wss://{}", relay.at);

    // SAFETY: this program's only test, and nothing else runs in it yet
    unsafe { std::env::set_var("SSL_CERT_FILE", &other) };
    let s = Site::new(Limits::default());
    let on = s.enable(json!({ "relay": url, "relayToken": "secret" }));
    assert_eq!(on["relay"], json!({ "url": url, "connected": false }));
    let log = s.home.log();
    assert!(log.contains("certificate"), "{log}");

    // SAFETY: the daemon reads it only when it calls, which it doesn't now
    s.app().call("remote.disable", json!({})).unwrap();
    wait_for("nothing on its way", || s.status()["relay"].is_null());
    unsafe { std::env::set_var("SSL_CERT_FILE", &cert) };
    let on = s.enable(json!({ "relay": url }));
    assert_eq!(on["relay"]["connected"], true, "{}", s.home.log());
    let p = Phone::pair(&s, 0);
    assert!(p.url.starts_with("wss://"));
    let mut c = p.connect().unwrap();
    // much, in both directions at once
    let much = json!("x".repeat(ws::MESSAGE_MAX / 4));
    let ids: Vec<u64> = (0..4).map(|_| c.send("test.echo", much.clone())).collect();
    for id in ids {
        assert_eq!(c.answer(id).as_ref(), Ok(&much));
    }
    assert_eq!(c.call("test.echo", json!("안녕")), Ok(json!("안녕")));

    // plain where TLS is wanted
    let plain = Site::new(Limits::default());
    let on = plain.enable(json!({ "relay": relay.url() }));
    assert_eq!(on["relay"]["connected"], false);
}
