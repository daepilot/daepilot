//! "Tailscale" in these tests is 127.0.0.1: nothing here listens on a network.

use super::*;
use crate::safe::fakes::*;
use std::net::Ipv4Addr;
use std::sync::mpsc::{Receiver, channel};

const ALL: &[Grant] = &[Grant::Run, Grant::Process, Grant::Extension, Grant::Remote];
const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

struct Scene {
    w: World,
    r: Arc<Remote>,
    ips: Arc<Mutex<Vec<IpAddr>>>,
    came: Receiver<TcpStream>,
}

impl Drop for Scene {
    fn drop(&mut self) {
        self.r.stop();
    }
}

fn remote(
    w: &World,
    ips: &Arc<Mutex<Vec<IpAddr>>>,
    of_it: fn(IpAddr) -> bool,
) -> (Arc<Remote>, Receiver<TcpStream>) {
    let (tx, came) = channel();
    let (tx, ips) = (Mutex::new(tx), ips.clone());
    let accept: Accept = Arc::new(move |s| tx.lock().unwrap().send(s).unwrap());
    let quick = Duration::from_millis(5);
    let net = Net {
        find: Box::new(move || ips.lock().unwrap().clone()),
        of_it,
        look: quick,
        tick: quick,
    };
    (Remote::with(w.ctx(), accept, net), came)
}

impl Scene {
    fn new() -> Scene {
        let w = World::new(Some(true));
        w.out.grant("a", ALL);
        w.out.grant("b", ALL);
        let ips = Arc::new(Mutex::new(vec![HERE]));
        let (r, came) = remote(&w, &ips, |ip| ip.is_loopback());
        r.started();
        Scene { w, r, ips, came }
    }

    fn on() -> Scene {
        let s = Scene::new();
        s.call(&app("a"), "remote.enable", json!({})).unwrap();
        s
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, ErrorKind> {
        self.r.call(who, method, params).map_err(|e| e.kind)
    }

    fn at(&self) -> Option<SocketAddr> {
        address(&self.r)
    }

    fn code(&self, grants: &[Grant]) -> String {
        self.call(&app("a"), "remote.invite", json!({ "grants": grants }))
            .unwrap()["code"]
            .as_str()
            .unwrap()
            .into()
    }

    fn pair(&self, code: &str) -> Result<Value, ErrorKind> {
        self.r.pair(code, "Phone").map_err(|e| e.kind)
    }

    /// Pairs a phone for app a: (its id, its token).
    fn phone(&self) -> (String, String) {
        let p = self
            .pair(&self.code(&[Grant::Run, Grant::Process]))
            .unwrap();
        (
            p["device"].as_str().unwrap().into(),
            p["token"].as_str().unwrap().into(),
        )
    }

    fn connect(&self, (id, token): &(String, String), conn: u64) -> Caller {
        let Who { app, kind, grants } = self.r.hello(id, token).unwrap();
        let who = Caller {
            conn,
            app,
            kind,
            grants,
        };
        self.r.came(&who);
        who
    }

    fn closed(&self) -> Vec<u64> {
        self.w.out.closed.lock().unwrap().clone()
    }
}

fn address(r: &Remote) -> Option<SocketAddr> {
    let status = r.call(&cli(9), "remote.status", json!({})).unwrap();
    let url = status["remote"]["urls"][0].as_str()?;
    Some(
        url.strip_prefix("ws://")
            .unwrap()
            .strip_suffix("/v1")
            .unwrap()
            .parse()
            .unwrap(),
    )
}

fn app(name: &str) -> Caller {
    caller(1, name, ALL)
}

#[test]
fn off_until_the_person_says_yes() {
    let s = Scene::new();
    let off = json!({ "remote": { "enabled": false, "urls": [] } });
    assert_eq!(s.call(&app("a"), "remote.status", json!({})).unwrap(), off);
    assert_eq!(
        s.call(&app("a"), "remote.invite", json!({ "grants": ["run"] })),
        Err(ErrorKind::Unsupported)
    );
    *s.w.person.yes.lock().unwrap() = Some(false);
    assert_eq!(
        s.call(&app("a"), "remote.enable", json!({})),
        Err(ErrorKind::ConsentDenied)
    );
    // the app leaves before the person decides
    *s.w.person.yes.lock().unwrap() = None;
    std::thread::scope(|t| {
        let r = &s.r;
        let asked = t.spawn(|| r.call(&caller(9, "a", ALL), "remote.enable", json!({})));
        until("the question", || s.w.asked() == 2);
        // one question at a time
        assert_eq!(
            s.call(&app("a"), "remote.enable", json!({})),
            Err(ErrorKind::Exists)
        );
        s.w.out.close(9);
        assert_eq!(
            asked.join().unwrap().unwrap_err().kind,
            ErrorKind::ConsentDenied
        );
    });
    assert!(s.at().is_none());

    *s.w.person.yes.lock().unwrap() = Some(true);
    let on = s.call(&app("a"), "remote.enable", json!({})).unwrap();
    assert_eq!(on["remote"]["enabled"], true);
    let at = s.at().unwrap();
    assert!(at.ip() == HERE && (20_000..32_000).contains(&at.port()));
    // on already: nothing to ask
    assert_eq!(s.call(&app("b"), "remote.enable", json!({})).unwrap(), on);
    assert_eq!(
        s.call(&app("b"), "remote.enable", json!({ "port": 1 })),
        Err(ErrorKind::Exists)
    );
    assert_eq!(s.w.asked(), 3);

    let mine = TcpStream::connect(at).unwrap();
    let theirs = s.came.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(theirs.peer_addr().unwrap(), mine.local_addr().unwrap());
    assert_eq!(s.call(&app("a"), "remote.disable", json!({})).unwrap(), off);
    assert!(TcpStream::connect(at).is_err());
}

#[test]
fn without_a_tailscale_address_there_is_nothing_to_turn_on() {
    let s = Scene::new();
    s.ips.lock().unwrap().clear();
    assert_eq!(
        s.call(&app("a"), "remote.enable", json!({})),
        Err(ErrorKind::Unsupported)
    );
    assert_eq!(s.w.asked(), 0);
    // everywhere, or an address of another network: never, whatever the finder says
    for ip in ["0.0.0.0", "::", "192.168.0.1"] {
        *s.ips.lock().unwrap() = vec![ip.parse().unwrap()];
        assert!(
            s.call(&app("a"), "remote.enable", json!({})).is_err(),
            "{ip}"
        );
        assert!(s.at().is_none());
    }
}

#[test]
fn it_follows_the_address_and_comes_back_after_a_restart() {
    let mut s = Scene::on();
    let at = s.at().unwrap();
    s.ips.lock().unwrap().clear();
    until("no door", || s.at().is_none());
    assert!(TcpStream::connect(at).is_err());
    assert_eq!(
        s.call(&app("a"), "remote.invite", json!({ "grants": ["run"] })),
        Err(ErrorKind::Unsupported)
    );
    s.ips.lock().unwrap().push(HERE);
    until("the same door", || s.at() == Some(at));
    let phone = s.phone();

    s.r.stop();
    assert!(s.r.hello(&phone.0, &phone.1).is_none());
    (s.r, s.came) = remote(&s.w, &s.ips, |ip| ip.is_loopback());
    assert!(s.at().is_none());
    s.r.started();
    until("the same door", || s.at() == Some(at));
    assert_eq!(s.w.asked(), 1);
    assert!(s.r.hello(&phone.0, &phone.1).is_some());
}

#[test]
fn who_comes_from_another_network_is_hung_up_on() {
    let s = Scene::on();
    // ours to listen on, but nobody calls from there
    let st = std::mem::take(&mut *s.r.lock());
    let (r, came) = remote(&s.w, &s.ips, |_| false);
    let at = st.doors[0].0;
    *r.lock() = st;
    let mine = TcpStream::connect(at).unwrap();
    let turn = r.lock().turn;
    until("it is taken", || {
        assert!(r.knocks(turn).unwrap().is_empty());
        mine.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        match std::io::Read::read(&mut &mine, &mut [0; 1]) {
            Ok(n) => n == 0,
            Err(e) => e.kind() == Io::ConnectionReset || e.kind() == Io::ConnectionAborted,
        }
    });
    assert!(came.try_recv().is_err());
}

#[test]
fn a_code_works_once() {
    let s = Scene::on();
    let invite = s
        .call(&app("a"), "remote.invite", json!({ "grants": ["run"] }))
        .unwrap();
    let code = invite["code"].as_str().unwrap();
    assert!(
        code.len() == CODE && code.bytes().all(|b| LETTERS.contains(&b)),
        "{code}"
    );
    let left = invite["expiresAt"].as_u64().unwrap() - safe::now_ms();
    assert!(
        (290_000..=300_000).contains(&left)
            && invite["urls"][0]
                .as_str()
                .unwrap()
                .starts_with("ws://127.0.0.1:")
    );
    // a bad name costs nothing and tells nothing
    for name in ["", " ", "a\u{202e}b", &"x".repeat(61)] {
        assert_eq!(s.r.pair(code, name).unwrap_err().kind, ErrorKind::Invalid);
        assert_eq!(
            s.r.pair("WRONG", name).unwrap_err().kind,
            ErrorKind::Invalid
        );
    }
    // as somebody types it
    let typed = format!("{}-{} ", code[..5].to_lowercase(), &code[5..]);
    let got = s.pair(&typed).unwrap();
    assert_eq!(
        (&got["app"], &got["grants"]),
        (&json!("a"), &json!(["run"]))
    );
    assert_eq!(s.pair(code), Err(ErrorKind::Unauthorized));
    // only the hash is kept
    let file = std::fs::read_to_string(s.w.home.join("devices.json")).unwrap();
    let token = got["token"].as_str().unwrap();
    assert!(!file.contains(token) && file.contains(&safe::hash(token)));
}

#[test]
fn a_code_is_gone_after_five_wrong_ones_or_five_minutes() {
    let s = Scene::on();
    let code = s.code(&[Grant::Run]);
    for _ in 0..TRIES - 1 {
        assert_eq!(s.pair("AAAAAAAAAA"), Err(ErrorKind::Unauthorized));
    }
    s.pair(&code).unwrap();
    // counted for each code there is, whoever tries
    let mine = s.code(&[Grant::Run]);
    let theirs = s
        .call(&app("b"), "remote.invite", json!({ "grants": ["run"] }))
        .unwrap()["code"]
        .clone();
    for _ in 0..TRIES {
        assert_eq!(s.pair(""), Err(ErrorKind::Unauthorized));
    }
    assert_eq!(s.pair(&mine), Err(ErrorKind::Unauthorized));
    assert_eq!(
        s.pair(theirs.as_str().unwrap()),
        Err(ErrorKind::Unauthorized)
    );
    // a new one takes the place of the last
    let (old, new) = (s.code(&[Grant::Run]), s.code(&[Grant::Run]));
    assert_eq!(s.pair(&old), Err(ErrorKind::Unauthorized));
    s.r.lock().invites[0].until = Instant::now();
    assert_eq!(s.pair(&new), Err(ErrorKind::Unauthorized));
    // turned off: gone too
    let code = s.code(&[Grant::Run]);
    s.call(&app("a"), "remote.disable", json!({})).unwrap();
    assert_eq!(s.pair(&code), Err(ErrorKind::Unauthorized));
}

#[test]
fn codes_use_every_letter_and_differ() {
    let codes: HashSet<String> = (0..500).map(|_| new_code()).collect();
    assert_eq!(codes.len(), 500);
    let used: HashSet<char> = codes.iter().flat_map(|c| c.chars()).collect();
    assert_eq!(used.len(), LETTERS.len());
}

#[test]
fn a_device_has_a_part_of_what_its_app_has_now() {
    let s = Scene::on();
    for grants in [json!([]), json!(["everything"])] {
        assert_eq!(
            s.call(&app("a"), "remote.invite", json!({ "grants": grants })),
            Err(ErrorKind::Invalid)
        );
    }
    // never these; not what the app doesn't have; not what this connection doesn't have
    for grants in [
        json!(["extension"]),
        json!(["run", "remote"]),
        json!(["folder"]),
    ] {
        assert_eq!(
            s.call(&app("a"), "remote.invite", json!({ "grants": grants })),
            Err(ErrorKind::Forbidden)
        );
    }
    let less = caller(1, "a", &[Grant::Run, Grant::Remote]);
    assert_eq!(
        s.call(&less, "remote.invite", json!({ "grants": ["process"] })),
        Err(ErrorKind::Forbidden)
    );
    // the command line isn't an app a device could act for
    assert_eq!(
        s.call(&cli(3), "remote.invite", json!({ "grants": ["run"] })),
        Err(ErrorKind::Unsupported)
    );

    let (id, token) = s.phone();
    let who = s.r.hello(&id, &token).unwrap();
    assert_eq!(
        who,
        Who {
            app: "a".into(),
            kind: Kind::Device(id.clone()),
            grants: vec![Grant::Run, Grant::Process]
        }
    );
    assert!(
        s.r.hello(&id, "").is_none()
            && s.r.hello(&id, &safe::hash(&token)).is_none()
            && s.r.hello("", &token).is_none()
    );
    s.w.out.grant("a", &[Grant::Run, Grant::Remote]);
    assert_eq!(s.r.hello(&id, &token).unwrap().grants, [Grant::Run]);
    // the app may no longer let devices in, or is gone
    s.w.out.grant("a", &[Grant::Run]);
    assert!(s.r.hello(&id, &token).is_none());
    s.w.out.apps.lock().unwrap().remove("a");
    assert!(s.r.hello(&id, &token).is_none());
}

#[test]
fn removing_a_device_or_turning_it_off_hangs_up() {
    let s = Scene::on();
    let (one, two) = (s.phone(), s.phone());
    let first = s.connect(&one, 11);
    s.connect(&one, 12);
    s.connect(&two, 13);
    let list = |who: &Caller| {
        s.call(who, "device.list", json!({})).unwrap()["devices"]
            .as_array()
            .unwrap()
            .clone()
    };
    let mine = list(&app("a"));
    assert!(
        mine.len() == 2
            && mine[0]["connected"] == true
            && mine[0]["name"] == "Phone"
            && mine[0].get("tokenHash").is_none()
    );
    assert!(list(&app("b")).is_empty() && list(&cli(3)).len() == 2);
    // a device looks after none, whatever the server let through
    assert_eq!(
        s.call(&first, "device.list", json!({})),
        Err(ErrorKind::Forbidden)
    );
    assert_eq!(
        s.call(&app("b"), "device.remove", json!({ "id": one.0 })),
        Err(ErrorKind::NotFound)
    );

    s.call(&app("a"), "device.remove", json!({ "id": one.0 }))
        .unwrap();
    let mut closed = s.closed();
    closed.sort();
    assert_eq!(closed, [11, 12]);
    assert!(s.r.hello(&one.0, &one.1).is_none());
    // it said hello just before
    s.r.came(&Caller { conn: 14, ..first });
    assert_eq!(s.closed().last(), Some(&14));

    s.call(&app("a"), "remote.disable", json!({})).unwrap();
    assert_eq!(s.closed().last(), Some(&13));
    assert!(s.r.hello(&two.0, &two.1).is_none());
    // paired still, once it is on again
    s.call(&app("a"), "remote.enable", json!({})).unwrap();
    s.connect(&two, 15);
    s.r.removed("a");
    assert_eq!(s.closed().last(), Some(&15));
    // the app that turned it on is gone, and nobody else uses it
    assert!(s.at().is_none() && list(&cli(3)).is_empty());
}
