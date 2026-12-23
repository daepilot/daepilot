//! Notices that the computer slept or is in another network, which no connection tells of: without it a dead line is
//! found out after 90 s, and the next call may be a minute later.

use std::net::IpAddr;
use std::time::{Duration, SystemTime};

/// The clock went on by this much between two looks: the computer slept.
const SLEPT: Duration = Duration::from_secs(10);

pub struct Watch {
    at: SystemTime,
    /// what it called from when it last could
    from: Vec<IpAddr>,
    offline: bool,
}

impl Watch {
    pub fn new(at: SystemTime, from: Vec<IpAddr>) -> Watch {
        let offline = from.is_empty();
        Watch { at, from, offline }
    }

    /// Asked many times a second. (Set by hand, the clock jumps as well: a new line does no harm.)
    pub fn slept(&mut self, now: SystemTime) -> bool {
        let before = std::mem::replace(&mut self.at, now);
        now.duration_since(before).is_ok_and(|d| d > SLEPT)
    }

    /// Some: it's in a network again or in another one. True: with none of the addresses it had.
    pub fn calls_from(&mut self, now: Vec<IpAddr>) -> Option<bool> {
        let offline = std::mem::replace(&mut self.offline, now.is_empty());
        if now.is_empty() || !offline && now == self.from {
            return None;
        }
        let before = std::mem::replace(&mut self.from, now);
        let same = before.iter().any(|ip| self.from.contains(ip));
        Some(!before.is_empty() && !same)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jump_of_the_clock_is_a_sleep() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let mut w = Watch::new(start, vec![]);
        let at = |s| start + Duration::from_secs(s);
        assert!(!w.slept(at(1)) && !w.slept(at(9)));
        assert!(w.slept(at(60)) && !w.slept(at(61)));
        // set back by hand
        assert!(!w.slept(start) && !w.slept(at(1)));
    }

    #[test]
    fn another_address_and_back_in_the_network() {
        let ips =
            |all: &[&str]| -> Vec<IpAddr> { all.iter().map(|i| i.parse().unwrap()).collect() };
        let mut w = Watch::new(SystemTime::now(), vec![]);
        assert_eq!(w.calls_from(vec![]), None);
        // the first one: nothing was connected before
        assert_eq!(w.calls_from(ips(&["10.0.0.1"])), Some(false));
        assert_eq!(w.calls_from(ips(&["10.0.0.1"])), None);
        // IPv6 comes a moment later, or changes as it does every day
        assert_eq!(w.calls_from(ips(&["10.0.0.1", "fd00::1"])), Some(false));
        assert_eq!(w.calls_from(ips(&["10.0.0.1", "fd00::2"])), Some(false));
        // away and back again: the connections may have lived
        assert_eq!(w.calls_from(vec![]), None);
        assert_eq!(w.calls_from(ips(&["10.0.0.1", "fd00::2"])), Some(false));
        // elsewhere
        assert_eq!(w.calls_from(vec![]), None);
        assert_eq!(w.calls_from(ips(&["192.168.0.7"])), Some(true));
    }
}
