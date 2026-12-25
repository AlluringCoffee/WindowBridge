//! In-process desk tests: two desks pair over loopback on ephemeral ports (no control pipe, no
//! mDNS traffic, never port 49200).

use super::*;
use crate::desk::discovery::Seen;

struct Rig {
    _d: tempfile::TempDir,
    host: Arc<Desk>,
    joiner: Arc<Desk>,
    addr: SocketAddr,
}

fn desk(dir: &Path, name: &str) -> Arc<Desk> {
    let id = Arc::new(Identity::load_or_create(&dir.join(format!("{name}-id"))).unwrap());
    let d = Desk::open(&dir.join(format!("{name}-desk")), id).unwrap();
    d.edit(|f| f.me.name = name.into()).unwrap();
    d
}

/// The host's listener with the pairing ALPN, as the agents run it.
fn serve(d: &Arc<Desk>) -> SocketAddr {
    let l = wb_net::listen_with_pairing(
        "127.0.0.1:0".parse().unwrap(),
        &d.identity(),
        d.pins(),
        d.gate(),
    )
    .unwrap();
    let addr = l.local_addr().unwrap();
    let d = d.clone();
    tokio::spawn(async move {
        loop {
            match l.accept_any().await {
                Ok(wb_net::Accepted::Pair(pc)) => {
                    let d = d.clone();
                    tokio::spawn(async move { d.handle_pair_conn(pc).await });
                }
                Ok(wb_net::Accepted::Session(_)) => {}
                Err(wb_net::NetError::EndpointClosed) => return,
                Err(_) => {}
            }
        }
    });
    addr
}

fn rig() -> Rig {
    let d = tempfile::tempdir().unwrap();
    let host = desk(d.path(), "host-pc");
    let joiner = desk(d.path(), "joiner-pc");
    let addr = serve(&host);
    Rig {
        _d: d,
        host,
        joiner,
        addr,
    }
}

fn join_req(addr: SocketAddr, pin: &str, side: Side) -> Request {
    Request::PairJoin {
        device: None,
        addr: Some(addr.to_string()),
        pin: Secret(pin.into()),
        side,
    }
}

fn other_pin(pin: &str) -> String {
    format!("{:06}", (pin.parse::<u32>().unwrap() + 1) % 1_000_000)
}

/// The host finished processing the previous attempt (it learns of a failure asynchronously).
async fn host_idle(d: &Desk) {
    for _ in 0..200 {
        if !lock(&d.window).is_busy() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("host still busy");
}

#[tokio::test]
async fn end_to_end_pairing_over_loopback() {
    let r = rig();
    // No window open: refused.
    let v = r
        .joiner
        .handle(join_req(r.addr, "123456", Side::Left))
        .await;
    assert_eq!(v["code"], "not_accepting", "{v}");

    let show = r.host.handle(Request::PairShow).await;
    assert_eq!(show["ok"], true);
    assert_eq!(show["expires_in_s"], 120);
    let pin = show["pin"].as_str().unwrap().to_string();
    assert!(pairing::valid_pin(&pin));
    assert_eq!(r.host.handle(Request::PairStatus).await["state"], "waiting");

    // Wrong PIN: plain failure, one attempt used, nothing stored on either side.
    let v = r
        .joiner
        .handle(join_req(r.addr, &other_pin(&pin), Side::Left))
        .await;
    assert_eq!(v["code"], "wrong_pin", "{v}");
    host_idle(&r.host).await;
    let st = r.host.handle(Request::PairStatus).await;
    assert_eq!(
        (st["state"].as_str(), st["attempts_left"].as_u64()),
        (Some("waiting"), Some(2))
    );
    assert!(r.host.members().is_empty() && r.joiner.members().is_empty());

    // Right PIN: "the host is on my left".
    let v = r.joiner.handle(join_req(r.addr, &pin, Side::Left)).await;
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["member"]["name"], "host-pc");
    assert_eq!(v["member"]["side"], "left");
    assert_eq!(v["member"]["os"], this_os());
    host_idle(&r.host).await;
    let st = r.host.handle(Request::PairStatus).await;
    assert_eq!(st["state"], "paired");
    assert_eq!(st["paired_with"]["name"], "joiner-pc");

    // Both sides stored each other with the TLS fingerprints, mirrored sides, pinned.
    let hm = r.host.members();
    let jm = r.joiner.members();
    assert_eq!((hm.len(), jm.len()), (1, 1));
    assert_eq!(hm[0].cert_fingerprint, r.joiner.identity().fingerprint());
    assert_eq!(jm[0].cert_fingerprint, r.host.identity().fingerprint());
    assert_eq!(hm[0].side, Side::Right);
    assert_eq!(jm[0].side, Side::Left);
    assert_eq!(jm[0].last_addr, r.addr.to_string());
    assert!(hm[0].last_addr.starts_with("127.0.0.1:"));
    assert!(r.host.pins().contains(&r.joiner.identity().fingerprint()));
    assert!(r.joiner.pins().contains(&r.host.identity().fingerprint()));
    assert_eq!(r.host.layout().right.as_deref(), Some("joiner-pc"));
    assert_eq!(r.joiner.layout().left.as_deref(), Some("host-pc"));
    // On disk too.
    let on_disk = file::load(r.host.dir()).unwrap().unwrap();
    assert_eq!(on_disk.members, hm);

    // Pairing again with the same computer: refused before any PIN is tried.
    let v = r.joiner.handle(join_req(r.addr, &pin, Side::Left)).await;
    assert_eq!(v["code"], "already_paired", "{v}");

    // Members, status, set-side, forget.
    let m = r.host.handle(Request::Members).await;
    assert_eq!(m["members"][0]["connected"], false);
    let st = r.host.status_json();
    assert_eq!(
        (st["mode"].as_str(), st["members"].as_u64()),
        (Some("desk"), Some(1))
    );
    let jid = hm[0].device_id.clone();
    let v = r
        .host
        .handle(Request::SetSide {
            device: jid.clone(),
            side: Side::Left,
        })
        .await;
    assert_eq!(v["member"]["side"], "left", "{v}");
    assert_eq!(v["told_peer"], false, "no live connection");
    let v = r
        .host
        .handle(Request::Forget {
            device: jid.clone(),
        })
        .await;
    assert_eq!(v["ok"], true);
    assert!(!r.host.pins().contains(&r.joiner.identity().fingerprint()));
    assert!(
        file::load(r.host.dir())
            .unwrap()
            .unwrap()
            .members
            .is_empty()
    );
    let v = r.host.handle(Request::Forget { device: jid }).await;
    assert_eq!(v["code"], "unknown_device");
}

#[tokio::test]
async fn three_wrong_pins_lock_pairing() {
    let r = rig();
    let pin = r.host.handle(Request::PairShow).await["pin"]
        .as_str()
        .unwrap()
        .to_string();
    for _ in 0..3 {
        let v = r
            .joiner
            .handle(join_req(r.addr, &other_pin(&pin), Side::None))
            .await;
        assert_eq!(v["code"], "wrong_pin", "{v}");
        host_idle(&r.host).await;
    }
    let st = r.host.handle(Request::PairStatus).await;
    assert_eq!(st["state"], "locked");
    // Even the right PIN is refused now, and the joiner is told why.
    let v = r.joiner.handle(join_req(r.addr, &pin, Side::None)).await;
    assert_eq!(v["code"], "locked", "{v}");
    let v = r.host.handle(Request::PairShow).await;
    assert_eq!(v["code"], "locked");
    assert!(r.host.members().is_empty() && r.joiner.members().is_empty());
}

#[tokio::test]
async fn cancel_closes_the_window_and_bad_requests_are_refused() {
    let r = rig();
    let pin = r.host.handle(Request::PairShow).await["pin"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(r.host.handle(Request::PairCancel).await["ok"], true);
    assert!(!r.host.gate().is_open());
    let v = r.joiner.handle(join_req(r.addr, &pin, Side::None)).await;
    assert_eq!(v["code"], "not_accepting", "{v}");
    let v = r
        .joiner
        .handle(join_req(r.addr, "12a456", Side::None))
        .await;
    assert_eq!(v["code"], "bad_request");
    // Nobody listens there (an ephemeral port we just closed).
    let dead = {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap()
    };
    let v = r.joiner.handle(join_req(dead, "123456", Side::None)).await;
    assert!(
        v["code"] == "unreachable" || v["code"] == "not_accepting",
        "{v}"
    );
    let v = r
        .joiner
        .handle(Request::PairJoin {
            device: Some("0123456789abcdef".into()),
            addr: None,
            pin: Secret("123456".into()),
            side: Side::None,
        })
        .await;
    assert_eq!(v["code"], "unknown_device");
}

#[tokio::test]
async fn discovery_refreshes_a_member_and_rejects_a_mismatch() {
    let r = rig();
    let jfp = r.joiner.identity().fingerprint();
    let jid = device_id_of(&jfp);
    r.host
        .store_member(&PeerInfo {
            device_id: jid.clone(),
            name: "joiner-pc".into(),
            os: "linux".into(),
            fp: jfp.clone(),
            addr: "192.168.1.5:49200".into(),
            side: Side::Left,
        })
        .unwrap();
    let mut rx = r.host.subscribe();
    let seen = |fp: &str, addr: &str| Seen {
        fullname: format!("{jid}.{}", discovery::SERVICE),
        device_id: jid.clone(),
        name: "joiner-pc".into(),
        os: "linux".into(),
        pm: "1.3".into(),
        fp: fp.into(),
        addrs: vec![addr.parse().unwrap()],
    };
    r.host
        .on_mdns(Event::Seen(seen(&jfp, "192.168.1.77:49200")));
    assert!(rx.has_changed().unwrap());
    rx.mark_unchanged();
    assert_eq!(r.host.members()[0].last_addr, "192.168.1.77:49200");
    assert_eq!(
        file::load(r.host.dir()).unwrap().unwrap().members[0].last_addr,
        "192.168.1.77:49200"
    );
    // Same id, other certificate: counted, never used.
    let evil = format!("{}{}", &jfp[..16], "0".repeat(48));
    r.host
        .on_mdns(Event::Seen(seen(&evil, "192.168.1.66:49200")));
    assert!(!rx.has_changed().unwrap());
    assert_eq!(r.host.members()[0].last_addr, "192.168.1.77:49200");
    assert_eq!(r.host.status_json()["fingerprint_mismatches"], 1);
    // The paired computer renamed itself: its advert updates the member (and the layout).
    let mut renamed = seen(&jfp, "192.168.1.77:49200");
    renamed.name = "Laptop".into();
    r.host.on_mdns(Event::Seen(renamed));
    assert!(rx.has_changed().unwrap());
    assert_eq!(r.host.members()[0].name, "Laptop");
    assert_eq!(r.host.layout().left.as_deref(), Some("Laptop"));
    let d = r.host.handle(Request::Discover).await;
    assert_eq!(d["mdns"], "unavailable");
    assert_eq!(d["devices"][0]["paired"], true);
    assert_eq!(d["devices"].as_array().unwrap().len(), 1);
    // Rename is stored and reported.
    let v = r
        .host
        .handle(Request::Rename {
            name: "  Desk PC\n".into(),
        })
        .await;
    assert_eq!(v["me"]["name"], "Desk PC");
    assert_eq!(
        file::load(r.host.dir()).unwrap().unwrap().me.name,
        "Desk PC"
    );
    let v = r.host.handle(Request::Rename { name: " ".into() }).await;
    assert_eq!(v["code"], "bad_request");
}

#[test]
fn secret_is_redacted_and_serde_transparent() {
    let s = Secret("123456".into());
    assert_eq!(format!("{s:?}"), "<redacted>");
    let req: Request = serde_json::from_str(
        r#"{"cmd":"pair_join","addr":"10.0.0.2","pin":"654321","side":"right"}"#,
    )
    .unwrap();
    assert!(!format!("{req:?}").contains("654321"));
    match req {
        Request::PairJoin { pin, side, .. } => {
            assert_eq!(pin.0, "654321");
            assert_eq!(side, Side::Right);
        }
        _ => panic!(),
    }
}

#[test]
fn live_display_size_preserves_left_snapped_seam() {
    let mut f = DeskFile::new("me00".into(), "PC-Tim".into());
    let mut m = Member::basic(
        "peer1".into(),
        "linux-ai".into(),
        "linux".into(),
        "a".repeat(64),
        "192.168.50.45:49200".into(),
        Side::Left,
    );
    m.x = Some(-1920);
    m.y = Some(0);
    f.upsert(m);
    assert!(f.set_me_size(3840, 2160));
    assert!(f.set_member_size("peer1", 3440, 1440));
    let nodes = f.map_nodes();
    assert_eq!((nodes[0].width, nodes[0].height), (3840, 2160));
    assert_eq!(
        (nodes[1].x, nodes[1].width, nodes[1].height),
        (-3440, 3440, 1440)
    );
    let segs =
        wb_core::map::compute_segments(&nodes[0], &nodes[1..], wb_core::map::DEFAULT_GAP_TOL);
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].edge, wb_proto::Edge::Left);
}
