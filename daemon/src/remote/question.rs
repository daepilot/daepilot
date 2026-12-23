//! What the person is asked before remote access is turned on or changed, in English or Korean.

use super::Remote;
use super::relay::Url;
use crate::module::{Caller, Question};
use std::net::IpAddr;

/// The ways in besides Tailscale, which is always one.
pub struct Ways {
    pub lan: bool,
    pub relay: Option<Url>,
}

impl Remote {
    /// `ips`: where it would listen, and which are Tailscale's.
    pub fn question(
        &self,
        who: &Caller,
        ips: &[(IpAddr, bool)],
        had: &Ways,
        will: &Ways,
    ) -> Question {
        let korean = self.ctx.consent.korean();
        let say = |ko: &str, en: &str| if korean { ko } else { en }.to_string();
        let at = |tailscale| {
            let some = ips.iter().filter(|(_, t)| *t == tailscale);
            let some: Vec<String> = some.map(|(ip, _)| ip.to_string()).collect();
            if some.is_empty() {
                say("지금은 없음", "none now")
            } else {
                some.join(", ")
            }
        };
        let list = |title: String, lines: Vec<String>| {
            let lines: Vec<String> = lines.iter().map(|l| format!("- {l}")).collect();
            format!("{title}\n{}", lines.join("\n"))
        };

        let mut ways = vec![format!(
            "{} ({})",
            say(
                "Tailscale로 이어진 기기",
                "Devices on your Tailscale network"
            ),
            at(true)
        )];
        if will.lan {
            ways.push(format!(
                "{} ({})",
                say(
                    "이 컴퓨터와 같은 네트워크(집, 회사, 카페 와이파이 등)에 있는 기기",
                    "Devices in any private network this computer is in: at home, at work, in a caf\u{e9}"
                ),
                at(false)
            ));
        }
        if let Some(url) = &will.relay {
            ways.push(format!(
                "{} ({url})",
                say(
                    "어디서든, 중계 서버를 거쳐서. 중계 서버는 내용은 못 보지만 언제 어디서 접속하는지는 알아요",
                    "Devices anywhere, through a relay server. It can't read what is sent, but it sees when and from where"
                ),
            ));
        }
        let mut parts = vec![list(say("들어오는 길:", "Ways in:"), ways)];

        let mut gone = vec![];
        if had.lan && !will.lan {
            gone.push(say(
                "이 컴퓨터와 같은 네트워크에 있는 기기",
                "Devices in the same private network",
            ));
        }
        if let Some(url) = had
            .relay
            .as_ref()
            .filter(|r| will.relay.as_ref() != Some(r))
        {
            gone.push(format!(
                "{} ({url})",
                say("중계 서버를 거쳐서", "Through the relay server")
            ));
        }
        if !gone.is_empty() {
            parts.push(list(say("없어지는 길:", "No longer:"), gone));
        }

        let mut then = vec![
            say(
                "이 앱은 앞으로 다시 묻지 않고 휴대폰을 연결할 수 있어요.",
                "This app can connect phones from now on without asking you again.",
            ),
            say(
                "연결된 휴대폰은 이 앱이 이 컴퓨터에서 할 수 있는 일을 할 수 있어요.",
                "A connected phone can do what this app may do on this computer.",
            ),
            say(
                "이 앱만이 아니라, 기기를 연결해도 된다고 허락한 모든 앱에 켜져요.",
                "It is on for every app you allowed to connect devices, not only for this one.",
            ),
        ];
        if self.net.autostart.is_some() {
            then.push(say(
                "켜 둔 동안에는 컴퓨터를 켜면 daepilot도 함께 시작돼요.",
                "While this is on, daepilot starts with the computer.",
            ));
        }
        parts.push(list(say("허락하면:", "If you allow it:"), then));

        Question {
            app: self
                .ctx
                .out
                .app(&who.app)
                .map_or_else(|| "daepilot".into(), |(name, _)| name),
            text: say(
                "휴대폰 같은 다른 기기에서 이 컴퓨터의 daepilot을 쓸 수 있게 허락할까요?",
                "It wants your phone and other devices to be able to use daepilot on this computer.",
            ),
            detail: parts.join("\n\n"),
        }
    }
}
