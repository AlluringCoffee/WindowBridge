//! LAN discovery (desk mode): mDNS/DNS-SD service `_windowbridge._udp.local.` with a pure-Rust
//! responder (`mdns-sd`), and the table of computers seen.
//!
//! Discovery is only a hint: it never creates trust. A paired member's address is refreshed only
//! when the advertised `id` AND `fp` both match the pinned values; an advert whose fingerprint
//! does not match the pinned one for a known device id is counted and otherwise ignored.

use super::file::{Member, device_id_of, valid_fingerprint};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

pub const SERVICE: &str = "_windowbridge._udp.local.";

/// A computer not heard from for this long is dropped from the table.
pub const EXPIRE_AFTER: Duration = Duration::from_secs(60);
/// How often the browse is renewed and the listed instances are re-verified. A continuous browse
/// alone backs its own queries off (1, 2, 4 ... seconds) and then reports nothing for a cached
/// instance, so without this a live computer's `age_ms` would grow without bound.
const REQUERY_EVERY: Duration = Duration::from_secs(10);
/// How long a re-verify waits for the instance to answer before it is reported as removed.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(4);

/// One resolved advert.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub fullname: String,
    pub device_id: String,
    pub name: String,
    pub os: String,
    /// `pm` TXT: protocol `major.minor`.
    pub pm: String,
    pub fp: String,
    pub addrs: Vec<SocketAddr>,
}

struct Entry {
    seen: Seen,
    last: Instant,
}

/// What an advert means for the desk.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Our own advert, or a malformed one.
    Ignored,
    /// A computer (paired or not) is in the table.
    Listed,
    /// A paired member was seen at a new address: store it as `last_addr`.
    Refresh { device_id: String, addr: String },
    /// A known device id with a different fingerprint: not trusted, not used.
    Mismatch,
}

pub struct Table {
    my_id: String,
    entries: BTreeMap<String, Entry>,
    pub mismatches: u64,
}

/// Heuristic: `.1` gateway addresses on common local virtual bridges (Hyper-V Default Switch
/// `192.168.0.1`, libvirt `192.168.122.1`, Docker `172.16..31.x.1`) sort numerically before a
/// machine's real LAN IP (`192.168.50.x`), so prefer real LAN host addresses when both exist.
fn is_likely_virtual_bridge_v4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[3] == 1
        && ((o[0] == 172 && (16..=31).contains(&o[1]))
            || (o[0] == 192 && o[1] == 168 && (o[2] == 0 || o[2] == 122)))
}

/// Rank candidate addresses for dialling: real LAN IPv4 -> virtual-bridge IPv4 -> link-local IPv4
/// -> IPv6. Loopback and unspecified addresses are excluded.
fn ordered_addrs(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut tier0 = Vec::new();
    let mut tier1 = Vec::new();
    let mut tier2 = Vec::new();
    let mut tier3 = Vec::new();
    for &a in addrs {
        match a.ip() {
            IpAddr::V4(ip) if ip.is_loopback() || ip.is_unspecified() => {}
            IpAddr::V4(ip) if ip.is_link_local() => tier2.push(a),
            IpAddr::V4(ip) if is_likely_virtual_bridge_v4(ip) => tier1.push(a),
            IpAddr::V4(_) => tier0.push(a),
            IpAddr::V6(ip) if ip.is_loopback() || ip.is_unspecified() => {}
            IpAddr::V6(_) => tier3.push(a),
        }
    }
    tier0
        .into_iter()
        .chain(tier1)
        .chain(tier2)
        .chain(tier3)
        .collect()
}

/// The address to dial: IPv4 first (preferring real LAN IPs over virtual bridges/link-local), then any.
fn best_addr(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    ordered_addrs(addrs)
        .into_iter()
        .next()
        .or_else(|| addrs.first().copied())
}

/// The IPv4 address to store as `last_addr`: not loopback/unspecified, real LAN IPv4 first.
fn best_v4(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    ordered_addrs(addrs).into_iter().find(|a| a.is_ipv4())
}

impl Table {
    pub fn new(my_id: &str) -> Table {
        Table {
            my_id: my_id.to_ascii_lowercase(),
            entries: BTreeMap::new(),
            mismatches: 0,
        }
    }

    pub fn observe(&mut self, mut s: Seen, members: &[Member], now: Instant) -> Outcome {
        s.device_id = s.device_id.trim().to_ascii_lowercase();
        s.fp = s.fp.trim().to_ascii_lowercase();
        if s.device_id == self.my_id
            || !valid_fingerprint(&s.fp)
            || device_id_of(&s.fp) != s.device_id
        {
            return Outcome::Ignored;
        }
        let member = members
            .iter()
            .find(|m| m.device_id.eq_ignore_ascii_case(&s.device_id));
        if let Some(m) = member
            && !m.cert_fingerprint.eq_ignore_ascii_case(&s.fp)
        {
            self.mismatches += 1;
            tracing::warn!(
                device_id = %s.device_id,
                "discovery: a computer claims a paired device id with a different certificate; ignored"
            );
            return Outcome::Mismatch;
        }
        let refresh = member.and_then(|m| {
            // The agent listens on IPv4 only, so only an IPv4 address is ever worth storing.
            let best = best_v4(&s.addrs)?;
            let cur = m.last_addr.parse::<SocketAddr>().ok();
            // A saved IPv6 (or unparseable) address is repaired; a current IPv4 one is kept
            // while the peer still announces it.
            let keep = cur.is_some_and(|c| c.is_ipv4() && s.addrs.contains(&c));
            (!keep && cur != Some(best)).then(|| Outcome::Refresh {
                device_id: m.device_id.clone(),
                addr: best.to_string(),
            })
        });
        self.entries
            .insert(s.device_id.clone(), Entry { seen: s, last: now });
        refresh.unwrap_or(Outcome::Listed)
    }

    /// Drop computers not seen for [`EXPIRE_AFTER`].
    pub fn expire(&mut self, now: Instant) {
        self.entries
            .retain(|_, e| now.saturating_duration_since(e.last) < EXPIRE_AFTER);
    }

    /// A `ServiceRemoved` (goodbye or TTL expiry).
    pub fn remove_fullname(&mut self, fullname: &str) {
        self.entries.retain(|_, e| e.seen.fullname != fullname);
    }

    /// Best address of a listed device (for `pair-join --device`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn addr_of(&self, device_id: &str) -> Option<SocketAddr> {
        let e = self.entries.get(&device_id.to_ascii_lowercase())?;
        best_addr(&e.seen.addrs)
    }

    /// All candidate addresses of a listed device in dialling priority order.
    pub fn addrs_of(&self, device_id: &str) -> Vec<SocketAddr> {
        let Some(e) = self.entries.get(&device_id.to_ascii_lowercase()) else {
            return Vec::new();
        };
        let ordered = ordered_addrs(&e.seen.addrs);
        if ordered.is_empty() {
            e.seen.addrs.clone()
        } else {
            ordered
        }
    }

    pub fn get(&self, device_id: &str) -> Option<&Seen> {
        self.entries
            .get(&device_id.to_ascii_lowercase())
            .map(|e| &e.seen)
    }

    /// `discover` rows.
    pub fn json(&self, members: &[Member], now: Instant) -> Vec<serde_json::Value> {
        self.entries
            .values()
            .map(|e| {
                let paired = members.iter().any(|m| {
                    m.device_id.eq_ignore_ascii_case(&e.seen.device_id)
                        && m.cert_fingerprint.eq_ignore_ascii_case(&e.seen.fp)
                });
                serde_json::json!({
                    "device_id": e.seen.device_id,
                    "name": e.seen.name,
                    "os": e.seen.os,
                    "addrs": e.seen.addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                    "paired": paired,
                    "age_ms": now.saturating_duration_since(e.last).as_millis() as u64,
                })
            })
            .collect()
    }
}

/// What this computer advertises.
#[derive(Clone, Debug)]
pub struct Advert {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub pm: String,
    pub fp: String,
    pub port: u16,
}

pub enum Event {
    Seen(Seen),
    Gone(String),
}

/// The running responder + browser.
pub struct Mdns {
    daemon: mdns_sd::ServiceDaemon,
    fullname: Option<String>,
}

fn service_info(a: &Advert) -> anyhow::Result<mdns_sd::ServiceInfo> {
    let props: std::collections::HashMap<String, String> = [
        ("id", a.device_id.as_str()),
        ("name", a.name.as_str()),
        ("os", a.os.as_str()),
        ("pm", a.pm.as_str()),
        ("fp", a.fp.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let host = format!("wb-{}.local.", a.device_id);
    Ok(
        mdns_sd::ServiceInfo::new(SERVICE, &a.device_id, &host, "", a.port, props)?
            .enable_addr_auto(),
    )
}

fn seen_of(r: &mdns_sd::ResolvedService) -> Seen {
    let p = |k: &str| r.get_property_val_str(k).unwrap_or("").to_string();
    let mut addrs: Vec<SocketAddr> = r
        .get_addresses()
        .iter()
        .map(|ip| SocketAddr::new(ip.to_ip_addr(), r.get_port()))
        .collect();
    addrs.sort();
    Seen {
        fullname: r.get_fullname().to_string(),
        device_id: p("id"),
        name: super::file::clean_name(&p("name")),
        os: p("os"),
        pm: p("pm"),
        fp: p("fp"),
        addrs,
    }
}

impl Mdns {
    /// Start advertising and browsing; `on_event` runs on a dedicated thread.
    pub fn start(a: &Advert, on_event: impl Fn(Event) + Send + 'static) -> anyhow::Result<Mdns> {
        let daemon = mdns_sd::ServiceDaemon::new()?;
        let mut m = Mdns {
            daemon,
            fullname: None,
        };
        m.advertise(a)?;
        let mut rx = m.daemon.browse(SERVICE)?;
        let daemon = m.daemon.clone();
        std::thread::Builder::new()
            .name("wb-mdns".into())
            .spawn(move || {
                let mut known: std::collections::HashSet<String> = Default::default();
                let mut requeries = 0u32;
                let mut next = Instant::now() + REQUERY_EVERY;
                loop {
                    let wait = next.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait) {
                        Ok(mdns_sd::ServiceEvent::ServiceResolved(r)) => {
                            let seen = seen_of(&r);
                            known.insert(seen.fullname.clone());
                            on_event(Event::Seen(seen))
                        }
                        Ok(mdns_sd::ServiceEvent::ServiceRemoved(_, full)) => {
                            known.remove(&full);
                            on_event(Event::Gone(full))
                        }
                        Ok(_) => {}
                        Err(mdns_sd::RecvTimeoutError::Timeout) => {
                            requeries = requeries.saturating_add(1);
                            let interval = if requeries >= 3 {
                                Duration::from_secs(30)
                            } else {
                                REQUERY_EVERY
                            };
                            next = Instant::now() + interval;
                            for full in &known {
                                let _ = daemon.verify(full.clone(), VERIFY_TIMEOUT);
                            }
                            let _ = daemon.stop_browse(SERVICE);
                            if let Ok(new_rx) = daemon.browse(SERVICE) {
                                rx = new_rx;
                            }
                        }
                        Err(mdns_sd::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(m)
    }

    /// (Re-)register this computer's advert (after a rename).
    pub fn advertise(&mut self, a: &Advert) -> anyhow::Result<()> {
        if let Some(f) = self.fullname.take() {
            let _ = self.daemon.unregister(&f);
        }
        let info = service_info(a)?;
        let full = info.get_fullname().to_string();
        self.daemon.register(info)?;
        self.fullname = Some(full);
        Ok(())
    }
}

impl Drop for Mdns {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::file::Side;

    fn fp(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn seen(c: char, fpc: char, addr: &str) -> Seen {
        Seen {
            fullname: format!("{}.{SERVICE}", device_id_of(&fp(c))),
            device_id: device_id_of(&fp(c)),
            name: format!("pc-{c}"),
            os: "linux".into(),
            pm: "1.3".into(),
            fp: fp(fpc),
            addrs: vec![addr.parse().unwrap()],
        }
    }

    fn member(c: char, addr: &str) -> Member {
        Member::basic(
            device_id_of(&fp(c)),
            format!("pc-{c}"),
            "linux".into(),
            fp(c),
            addr.into(),
            Side::Left,
        )
    }

    #[test]
    fn refreshes_a_paired_members_address() {
        let now = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        let members = vec![member('a', "192.168.1.5:49200")];
        // Same address: listed only.
        assert_eq!(
            t.observe(seen('a', 'a', "192.168.1.5:49200"), &members, now),
            Outcome::Listed
        );
        // DHCP moved it: refresh.
        assert_eq!(
            t.observe(seen('a', 'a', "192.168.1.9:49200"), &members, now),
            Outcome::Refresh {
                device_id: device_id_of(&fp('a')),
                addr: "192.168.1.9:49200".into()
            }
        );
        let rows = t.json(&members, now);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["paired"], true);
        assert_eq!(rows[0]["addrs"][0], "192.168.1.9:49200");
        assert_eq!(
            t.addr_of(&device_id_of(&fp('a'))).unwrap().to_string(),
            "192.168.1.9:49200"
        );
        // An unpaired computer is listed, never refreshed.
        assert_eq!(
            t.observe(seen('b', 'b', "192.168.1.7:49200"), &members, now),
            Outcome::Listed
        );
        assert_eq!(t.json(&members, now)[1]["paired"], false);
        t.remove_fullname(&seen('b', 'b', "1.1.1.1:1").fullname);
        assert_eq!(t.json(&members, now).len(), 1);
    }

    #[test]
    fn v6_only_announcement_does_not_replace_a_v4_address() {
        let now = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        let members = vec![member('a', "192.168.50.48:49200")];
        assert_eq!(
            t.observe(seen('a', 'a', "[fd22::1]:49200"), &members, now),
            Outcome::Listed
        );
    }

    #[test]
    fn v4_announcement_replaces_a_v6_address() {
        let now = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        let members = vec![member('a', "[fd22::1]:49200")];
        assert_eq!(
            t.observe(seen('a', 'a', "192.168.50.48:49200"), &members, now),
            Outcome::Refresh {
                device_id: device_id_of(&fp('a')),
                addr: "192.168.50.48:49200".into()
            }
        );
    }

    #[test]
    fn v6_never_refreshes_and_saved_v6_is_repaired_with_v4() {
        let now = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        // Saved v6, v6-only announcement: nothing usable to store.
        let members = vec![member('a', "[fd22::1]:49200")];
        assert_eq!(
            t.observe(seen('a', 'a', "[fd22::2]:49200"), &members, now),
            Outcome::Listed
        );
        // Saved v6 still announced alongside a v4: repair to the v4.
        let mut s = seen('a', 'a', "[fd22::1]:49200");
        s.addrs.push("192.168.50.48:49200".parse().unwrap());
        assert_eq!(
            t.observe(s, &members, now),
            Outcome::Refresh {
                device_id: device_id_of(&fp('a')),
                addr: "192.168.50.48:49200".into()
            }
        );
        // Saved v4 still announced next to a v6: unchanged.
        let members = vec![member('a', "192.168.50.48:49200")];
        let mut s = seen('a', 'a', "[fd22::1]:49200");
        s.addrs.push("192.168.50.48:49200".parse().unwrap());
        assert_eq!(t.observe(s, &members, now), Outcome::Listed);
    }

    #[test]
    fn fingerprint_mismatch_is_rejected_and_counted() {
        let now = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        let members = vec![member('a', "192.168.1.5:49200")];
        // Claims member a's device id with b's certificate: device id does not match fp -> malformed.
        assert_eq!(
            t.observe(seen('a', 'b', "192.168.1.66:49200"), &members, now),
            Outcome::Ignored
        );
        // A certificate whose first 16 hex digits collide with a's id but differs after: mismatch.
        let mut evil = seen('a', 'a', "192.168.1.66:49200");
        evil.fp = format!("{}{}", &fp('a')[..16], "f".repeat(48));
        assert_eq!(t.observe(evil, &members, now), Outcome::Mismatch);
        assert_eq!(t.mismatches, 1);
        assert!(t.json(&members, now).is_empty(), "never listed or used");
        assert!(t.addr_of(&device_id_of(&fp('a'))).is_none());
        // Our own advert is ignored.
        assert_eq!(
            t.observe(seen('0', '0', "192.168.1.1:49200"), &members, now),
            Outcome::Ignored
        );
    }

    #[test]
    fn a_new_sighting_refreshes_age() {
        let t0 = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        t.observe(seen('a', 'a', "192.168.1.5:49200"), &[], t0);
        let t1 = t0 + Duration::from_secs(30);
        assert_eq!(t.json(&[], t1)[0]["age_ms"], 30_000);
        t.observe(seen('a', 'a', "192.168.1.5:49200"), &[], t1);
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(t.json(&[], t2)[0]["age_ms"], 2_000);
    }

    #[test]
    fn silent_computers_expire_after_60_s() {
        let t0 = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        t.observe(seen('a', 'a', "192.168.1.5:49200"), &[], t0);
        t.observe(
            seen('b', 'b', "192.168.1.7:49200"),
            &[],
            t0 + Duration::from_secs(30),
        );
        t.expire(t0 + Duration::from_secs(59));
        assert_eq!(t.json(&[], t0).len(), 2);
        // a is 60 s old, b only 30 s.
        t.expire(t0 + Duration::from_secs(60));
        let rows = t.json(&[], t0 + Duration::from_secs(60));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["device_id"], device_id_of(&fp('b')));
        assert!(t.addr_of(&device_id_of(&fp('a'))).is_none());
        t.expire(t0 + Duration::from_secs(90));
        assert!(t.json(&[], t0).is_empty());
    }

    #[test]
    fn goodbye_removes_only_that_instance() {
        let t0 = Instant::now();
        let mut t = Table::new(&device_id_of(&fp('0')));
        t.observe(seen('a', 'a', "192.168.1.5:49200"), &[], t0);
        t.observe(seen('b', 'b', "192.168.1.7:49200"), &[], t0);
        t.remove_fullname(&seen('a', 'a', "1.1.1.1:1").fullname);
        let rows = t.json(&[], t0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["device_id"], device_id_of(&fp('b')));
    }

    #[test]
    fn prefers_ipv4() {
        let a: Vec<SocketAddr> = vec![
            "[fe80::1]:49200".parse().unwrap(),
            "169.254.3.3:49200".parse().unwrap(),
            "172.17.0.1:49200".parse().unwrap(), // docker0 bridge
            "192.168.0.1:49200".parse().unwrap(), // Hyper-V Default Switch
            "192.168.50.238:49200".parse().unwrap(),
        ];
        assert_eq!(best_addr(&a).unwrap().to_string(), "192.168.50.238:49200");
        assert_eq!(best_v4(&a).unwrap().to_string(), "192.168.50.238:49200");
        // When only virtual-bridge IPv4 exists alongside link-local/IPv6, it still wins over those.
        assert_eq!(best_addr(&a[..4]).unwrap().to_string(), "172.17.0.1:49200");
        assert_eq!(best_addr(&a[..1]).unwrap().to_string(), "[fe80::1]:49200");
        assert!(best_addr(&[]).is_none());
        assert!(best_v4(&a[..1]).is_none());
    }
}
