//! Posting against a local relay (`nak serve`). Run: cargo test --test post -- --ignored --nocapture
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use nosnya_core::engine::{Engine, Observer};
use nostr::prelude::*;

struct Nop;
impl Observer for Nop {
    fn changed(&self) {}
}

struct Relay(Child);
impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn nak() -> String {
    std::env::var("NAK").unwrap_or_else(|_| format!("{}/go/bin/nak", std::env::var("HOME").unwrap()))
}

#[test]
#[ignore]
fn post_message_reaches_relay() {
    let port = 10600 + (std::process::id() % 300) as u16;
    let relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");

    // a channel created by someone else
    let owner = Keys::generate();
    let create = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"test-room"}"#).finalize(&owner).unwrap();
    let out = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    {
        use std::io::Write;
        out.stdin.as_ref().unwrap().write_all(create.as_json().as_bytes()).unwrap();
    }
    let o = out.wait_with_output().unwrap();
    println!("publish channel: {}", String::from_utf8_lossy(&o.stderr).trim());
    let cid = create.id.to_hex();

    let dir = std::env::temp_dir().join(format!("nosnya-post-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_observer(Arc::new(Nop));
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    let nsec = e.generate_key().unwrap();
    assert!(nsec.starts_with("nsec1"));
    e.clone().start();
    std::thread::sleep(Duration::from_secs(2));

    let sent = e.post_message(cid.clone(), "こんにちは nosnya".into(), None).unwrap();
    println!("sent to {sent:?}");
    assert_eq!(sent, vec![url.clone()]);
    std::thread::sleep(Duration::from_millis(500));

    // it shows up locally right away
    let mine = e.messages(cid.clone(), 10, None);
    assert_eq!(mine.len(), 1);
    assert!(mine[0].mine);
    // and the relay has it, with the root tag and no cluster tag (cluster off)
    let q = Command::new(nak()).args(["req", "-k", "42", "-e", &cid, &url]).output().unwrap();
    let got = String::from_utf8_lossy(&q.stdout);
    println!("relay has: {got}");
    assert!(got.contains("こんにちは nosnya"));
    assert!(got.contains(r#"["e",""#) && got.contains("root"));
    assert!(!got.contains(r#"["C","#));
    assert!(got.contains(r#"["client","nosnya"]"#), "client tag sent by default");
    let mine = e.messages(cid.clone(), 10, None);
    assert_eq!(mine[0].client.as_deref(), Some("nosnya"));

    // client tag can be turned off
    e.set_send_client_tag(false);
    e.post_message(cid.clone(), "via なし".into(), None).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let q = Command::new(nak()).args(["req", "-k", "42", "-e", &cid, &url]).output().unwrap();
    let line = String::from_utf8_lossy(&q.stdout).lines().find(|l| l.contains("via なし")).unwrap().to_string();
    assert!(!line.contains(r#""client""#));
    e.set_send_client_tag(true);

    // reply carries both markers
    let reply_to = mine[0].id.clone();
    e.post_message(cid.clone(), "返信".into(), Some(reply_to.clone())).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let msgs = e.messages(cid.clone(), 10, None);
    let reply = msgs.iter().find(|m| m.content == "返信").unwrap();
    assert_eq!(reply.reply_to.as_deref(), Some(reply_to.as_str()));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(e.unsent_count(), 0, "relay accepted everything");

    // offline: the relay goes away, a post waits in the outbox and goes out on reconnect
    drop(relay);
    std::thread::sleep(Duration::from_millis(800));
    let sent = e.post_message(cid.clone(), "オフライン中の投稿".into(), None).unwrap();
    println!("offline sent to {sent:?}, unsent={}", e.unsent_count());
    assert_eq!(e.unsent_count(), 1);
    let _relay2 = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    for _ in 0..40 {
        if e.unsent_count() == 0 { break; }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(e.unsent_count(), 0, "resent after reconnect");
    let q = Command::new(nak()).args(["req", "-k", "42", "-e", &cid, &url]).output().unwrap();
    assert!(String::from_utf8_lossy(&q.stdout).contains("オフライン中の投稿"));
}

#[test]
#[ignore]
fn global_feed_live() {
    let dir = std::env::temp_dir().join(format!("nosnya-feed-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_observer(Arc::new(Nop));
    e.configure_cluster(false);
    e.clone().start();
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(8));
    let rows = e.feed("global".into(), 20, None);
    println!("global rows {}", rows.len());
    for r in rows.iter().rev().take(5) {
        println!("  {} k{} {}: {}", r.created_at, r.kind, r.author, r.content.chars().take(40).collect::<String>());
    }
    assert!(!rows.is_empty());
    let oldest = rows.first().unwrap().created_at;
    e.clone().load_older_feed("global".into(), oldest);
    std::thread::sleep(Duration::from_secs(6));
    let older = e.feed("global".into(), 50, Some(oldest));
    println!("older than {oldest}: {}", older.len());
    assert!(!older.is_empty());
    // with a key and no follows, home = only me
    e.generate_key().unwrap();
    assert!(e.feed("home".into(), 10, None).is_empty());
}

#[test]
#[ignore]
fn follow_keeps_existing_list() {
    let port = 10950 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let a = Keys::generate().public_key().to_hex();
    let b = Keys::generate().public_key().to_hex();
    // an existing follow list made by another client
    let old = EventBuilder::new(Kind::ContactList, "{\"relay\":1}")
        .tag(Tag::parse(["p", a.as_str()]).unwrap())
        .finalize(&me)
        .unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(old.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();

    let dir = std::env::temp_dir().join(format!("nosnya-follow-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    // wait until our list is loaded
    for _ in 0..40 {
        if e.profile(me.public_key().to_hex()).following == Some(1) { break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(e.profile(me.public_key().to_hex()).following, Some(1));
    assert!(e.profile(a.clone()).followed_by_me);
    e.set_following(b.clone(), true).unwrap();
    // the relay has the new list once a kind 3 with two p tags is there (publishing is async)
    let mut got = String::new();
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(250));
        let q = Command::new(nak()).args(["req", "-k", "3", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
        got = String::from_utf8_lossy(&q.stdout).to_string();
        if got.lines().any(|l| l.matches("[\"p\"").count() == 2) {
            break;
        }
    }
    println!("{got}");
    let newest = got.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).max_by_key(|v| v["created_at"].as_u64()).unwrap();
    let ps: Vec<String> = newest["tags"].as_array().unwrap().iter().map(|t| t[1].as_str().unwrap().to_string()).collect();
    assert!(ps.contains(&a) && ps.contains(&b), "kept old follow and added new");
    assert_eq!(newest["content"], "{\"relay\":1}");
    assert!(!got.contains("\"client\""));
    e.set_following(a.clone(), false).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!e.profile(a).followed_by_me);
    assert!(e.profile(b).followed_by_me);
}

#[test]
#[ignore]
fn quoted_note_uses_local_cache() {
    // 1) fetch a quoted note through a relay
    let port = 11700 + (std::process::id() % 40) as u16;
    let relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let k = Keys::generate();
    let quoted = EventBuilder::new(Kind::TextNote, "引用される投稿").finalize(&k).unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(quoted.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();
    let dir = std::env::temp_dir().join(format!("nosnya-qc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec![url.clone()]);
        e.configure_cluster(false);
        e.clone().start();
        std::thread::sleep(Duration::from_secs(2));
        assert!(e.quoted_note(quoted.id.to_hex(), vec![]).is_none(), "first time: not cached, asks relays");
        let mut got = None;
        for _ in 0..20 {
            got = e.quoted_note(quoted.id.to_hex(), vec![]);
            if got.is_some() { break; }
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(got.unwrap().content, "引用される投稿");
    }
    drop(relay);
    // 2) new app launch, no relay at all: served from nostrdb immediately
    std::thread::sleep(Duration::from_millis(500));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec!["ws://localhost:1/".into()]);
    e.configure_cluster(false);
    let t = std::time::Instant::now();
    let n = e.quoted_note(quoted.id.to_hex(), vec![]).expect("cached after restart");
    println!("offline cache hit in {:?}", t.elapsed());
    assert_eq!(n.content, "引用される投稿");
}

#[test]
#[ignore]
fn thread_reply_tags_and_replies() {
    let port = 11800 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let alice = Keys::generate();
    let root = EventBuilder::new(Kind::TextNote, "root").finalize(&alice).unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(root.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();
    let dir = std::env::temp_dir().join(format!("nosnya-th-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.generate_key().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let rid = root.id.to_hex();
    e.open_thread(rid.clone());
    for _ in 0..20 {
        if e.note(rid.clone()).is_some() { break; }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(e.note(rid.clone()).is_some());
    // reply to root, then reply to the reply
    e.post_note("reply 1".into(), Some(rid.clone())).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let r1 = e.replies(rid.clone(), 50);
    assert_eq!(r1.len(), 1);
    e.post_note("reply 2".into(), Some(r1[0].id.clone())).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // reply 2 is not a direct reply to root
    assert_eq!(e.replies(rid.clone(), 50).len(), 1);
    let r2 = e.replies(r1[0].id.clone(), 50);
    assert_eq!(r2.len(), 1);
    assert_eq!(e.parent_id(r2[0].id.clone()).as_deref(), Some(r1[0].id.as_str()));
    let q = Command::new(nak()).args(["req", "-k", "1", "-a", &e.my_pubkey().unwrap(), &url]).output().unwrap();
    let out = String::from_utf8_lossy(&q.stdout).to_string();
    let line = out.lines().find(|l| l.contains("reply 2")).unwrap();
    assert!(line.contains(&format!(r#"["e","{rid}","","root"]"#)), "{line}");
    assert!(line.contains(&format!(r#"["e","{}","","reply"]"#, r1[0].id)));
    assert!(line.contains(&format!(r#"["p","{}"]"#, alice.public_key().to_hex())), "keeps thread participants");
    // reactions
    e.react(rid.clone(), alice.public_key().to_hex(), "+".into()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let rx = e.note_reactions(rid.clone());
    assert_eq!(rx.len(), 1);
    assert!(rx[0].mine);
}

#[test]
#[ignore]
fn yo_send_and_receive() {
    let port = 11900 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let bob = Keys::generate();
    // bob's kind 0 on the relay
    let prof = EventBuilder::new(Kind::Metadata, r#"{"name":"bob"}"#).finalize(&bob).unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(prof.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();

    let mk = |name: &str| {
        let dir = std::env::temp_dir().join(format!("nosra-yo-{name}-{}", std::process::id()));
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec![url.clone()]);
        e.configure_cluster(false);
        e.clone().start();
        e
    };
    let alice = mk("a");
    alice.generate_key().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let sent = alice.send_yo(bob.public_key().to_bech32().unwrap()).unwrap();
    assert_eq!(sent.len(), 1);
    std::thread::sleep(Duration::from_millis(500));
    // the event on the relay matches the SPEC shape exactly
    let q = Command::new(nak()).args(["req", "-k", "7", "-a", &alice.my_pubkey().unwrap(), &url]).output().unwrap();
    let ev: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&q.stdout).lines().next().unwrap()).unwrap();
    println!("{ev}");
    assert_eq!(ev["content"], ":yo:");
    let tags: Vec<Vec<String>> = serde_json::from_value(ev["tags"].clone()).unwrap();
    assert_eq!(tags.len(), 5, "no extra tags (no client / cluster)");
    assert_eq!(tags[0][0], "e");
    assert_eq!(tags[0][1], prof.id.to_hex());
    assert_eq!(tags[0][3], bob.public_key().to_hex());
    assert_eq!(tags[1], vec!["p".to_string(), bob.public_key().to_hex(), tags[1][2].clone()]);
    assert_eq!(tags[2], vec!["k", "0"]);
    assert_eq!(tags[3], vec!["emoji", "yo", "https://kojira.github.io/nostr-yo/yo.png"]);
    assert_eq!(tags[4], vec!["t", "yo"]);
    let sent_list = alice.yos(false, 10);
    assert_eq!(sent_list.len(), 1);
    assert_eq!(sent_list[0].pubkey, bob.public_key().to_hex());

    // bob receives it
    let b = mk("b");
    b.login(bob.secret_key().to_bech32().unwrap()).unwrap();
    b.open_yos();
    let mut got = vec![];
    for _ in 0..30 {
        got = b.yos(true, 10);
        if !got.is_empty() { break; }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].pubkey, alice.my_pubkey().unwrap());
    // and in notifications it is flagged as a Yo
    b.open_feed("notifications".into());
    std::thread::sleep(Duration::from_millis(500));
    let n = b.feed("notifications".into(), 10, None);
    assert!(n.iter().any(|r| r.is_yo), "notification flagged is_yo");
    // a plain like to bob's profile is not a Yo
    b.react(prof.id.to_hex(), bob.public_key().to_hex(), "+".into()).ok();
    assert_eq!(b.yos(true, 10).len(), 1);
}

#[test]
#[ignore]
fn cluster_off_uses_nip65() {
    // two local relays: A is the default, B is only in the user's NIP-65 list
    let pa = 12000 + (std::process::id() % 40) as u16;
    let pb = pa + 50;
    let _ra = Relay(Command::new(nak()).args(["serve", "--port", &pa.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let _rb = Relay(Command::new(nak()).args(["serve", "--port", &pb.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let (ua, ub) = (format!("ws://localhost:{pa}/"), format!("ws://localhost:{pb}/"));
    let me = Keys::generate();
    let list = EventBuilder::new(Kind::RelayList, "")
        .tag(Tag::parse(["r", ub.as_str()]).unwrap())
        .tag(Tag::parse(["r", "wss://read-only.example/", "read"]).unwrap())
        .finalize(&me)
        .unwrap();
    let mut c = Command::new(nak()).args(["event", &ua]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(list.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();

    let dir = std::env::temp_dir().join(format!("nosra-n65-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![ua.clone()]);
    e.configure_cluster(true);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_secs(2)); // kind 10002 arrives from A
    e.clone().set_cluster_enabled(false);
    let mut urls = vec![];
    for _ in 0..30 {
        urls = e.cluster_info().relays.iter().map(|r| r.url.clone()).collect::<Vec<_>>();
        if urls.contains(&ub) { break; }
        std::thread::sleep(Duration::from_millis(200));
    }
    let info = e.cluster_info();
    println!("{} -> {urls:?}", info.status);
    assert!(urls.contains(&ub), "NIP-65 write relay used");
    assert!(urls.contains(&"wss://read-only.example/".to_string()), "read relay used too");
    assert!(!urls.contains(&ua), "default relay not used");
    assert!(info.status.contains("NIP-65"));
    // posts go to the NIP-65 relay
    std::thread::sleep(Duration::from_secs(1));
    let sent = e.post_note("nip65 test".into(), None).unwrap();
    assert!(sent.contains(&ub), "{sent:?}");
}

#[test]
#[ignore]
fn backoff_give_up_and_late_delivery() {
    let pa = 12200 + (std::process::id() % 40) as u16;
    let pb = pa + 50;
    let (ua, ub) = (format!("ws://localhost:{pa}/"), format!("ws://localhost:{pb}/"));
    let _ra = Relay(Command::new(nak()).args(["serve", "--port", &pa.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let dir = std::env::temp_dir().join(format!("nosra-bo-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    // A is up, B is down (nothing listening), C does not resolve
    let uc = "wss://no-such-host.invalid/".to_string();
    e.set_fallback_relays(vec![ua.clone(), ub.clone(), uc.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.generate_key().unwrap();
    let state = |u: &str| e.cluster_info().relays.iter().find(|r| r.url == u).map(|r| r.state.clone()).unwrap_or_default();
    // DNS failure: gives up at once
    for _ in 0..40 { if state(&uc) == "gaveup" { break; } std::thread::sleep(Duration::from_millis(200)); }
    assert_eq!(state(&uc), "gaveup", "dns failure gives up");
    std::thread::sleep(Duration::from_secs(1));
    // post while B is down: A gets it now
    let sent = e.post_note("B が落ちている間の投稿".into(), None).unwrap();
    assert_eq!(sent, vec![ua.clone()]);
    // B: refused, retried with 1s/2s/4s backoff, then gives up (~7s plus connect attempts)
    let t = std::time::Instant::now();
    for _ in 0..80 { if state(&ub) == "gaveup" { break; } std::thread::sleep(Duration::from_millis(250)); }
    println!("B gave up after {:?}", t.elapsed());
    assert_eq!(state(&ub), "gaveup");
    // B comes back; waking the given-up relays delivers the pending post to B
    let _rb = Relay(Command::new(nak()).args(["serve", "--port", &pb.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    e.retry_relays();
    for _ in 0..40 { if state(&ub) == "connected" { break; } std::thread::sleep(Duration::from_millis(200)); }
    assert_eq!(state(&ub), "connected");
    std::thread::sleep(Duration::from_secs(1));
    let q = Command::new(nak()).args(["req", "-k", "1", "-a", &e.my_pubkey().unwrap(), &ub]).output().unwrap();
    assert!(String::from_utf8_lossy(&q.stdout).contains("B が落ちている間の投稿"), "late delivery to B");
    assert_eq!(e.unsent_count(), 0);
}

#[test]
#[ignore]
fn event_json_roundtrip() {
    let dir = std::env::temp_dir().join(format!("nosra-ej-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.configure_cluster(false);
    e.set_fallback_relays(vec!["ws://localhost:1/".into()]);
    e.generate_key().unwrap();
    e.post_note("json \"quote\" テスト\nline2".into(), None).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let me = e.my_pubkey().unwrap();
    let id = e.feed(format!("user:{me}"), 1, None)[0].id.clone();
    let j = e.event_json(id.clone()).unwrap();
    println!("{j}");
    let v: serde_json::Value = serde_json::from_str(&j).unwrap();
    assert_eq!(v["id"], id);
    assert!(j.starts_with("{\n  \"id\""));
    // what we show is the real signed event
    let ev = Event::from_json(&j).unwrap();
    assert!(ev.verify().is_ok());
}

#[test]
#[ignore]
fn seen_on_relays() {
    let pa = 12400 + (std::process::id() % 40) as u16;
    let pb = pa + 50;
    let (ua, ub) = (format!("ws://localhost:{pa}/"), format!("ws://localhost:{pb}/"));
    let _ra = Relay(Command::new(nak()).args(["serve", "--port", &pa.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let _rb = Relay(Command::new(nak()).args(["serve", "--port", &pb.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    // someone else's note on both relays
    let k = Keys::generate();
    let n = EventBuilder::new(Kind::TextNote, "both relays").finalize(&k).unwrap();
    for u in [&ua, &ub] {
        let mut c = Command::new(nak()).args(["event", u]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(n.as_json().as_bytes()).unwrap();
        }
        c.wait().unwrap();
    }
    let dir = std::env::temp_dir().join(format!("nosra-so-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![ua.clone(), ub.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.generate_key().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    e.open_feed("global".into());
    let mut seen = vec![];
    for _ in 0..30 {
        seen = e.seen_on(n.id.to_hex());
        if seen.len() == 2 { break; }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("theirs: {seen:?}");
    assert_eq!(seen.len(), 2, "received from both relays");
    // our own post: relays that accepted it
    e.post_note("mine".into(), None).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let me = e.my_pubkey().unwrap();
    let mine = e.feed(format!("user:{me}"), 1, None)[0].id.clone();
    let s = e.seen_on(mine);
    println!("mine: {s:?}");
    assert!(s.contains(&ua) && s.contains(&ub));
}

#[test]
#[ignore]
fn create_channel_labels_and_joins() {
    let port = 11050 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let dir = std::env::temp_dir().join(format!("nosnya-mkch-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(e.create_channel("  ".into(), "".into(), "".into(), None).is_err());
    let id = e.create_channel("テスト部屋".into(), "説明".into(), "".into(), Some("趣味".into())).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let joined = e.joined_channels();
    assert!(joined.iter().any(|r| r.id == id && r.name == "テスト部屋" && r.joined), "joined: {:?}", joined.iter().map(|r| r.name.clone()).collect::<Vec<_>>());
    assert_eq!(e.my_channel_category(id.clone()).as_deref(), Some("趣味"));
    assert!(e.new_channels(1, 50, false).iter().any(|r| r.id == id && r.category.as_deref() == Some("趣味")));
    let q = Command::new(nak()).args(["req", "-k", "40", "-k", "1985", "-k", "10005", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let got = String::from_utf8_lossy(&q.stdout).to_string();
    assert_eq!(got.lines().count(), 3, "{got}");
    // leaving removes it from the list
    e.set_joined(id.clone(), false).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!e.joined_channels().iter().any(|r| r.id == id));
}

#[test]
#[ignore]
fn profile_edit_keeps_other_fields() {
    let port = 11150 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    // an existing kind 0 from another client, with a field we do not edit
    let old = EventBuilder::new(Kind::Metadata, r#"{"name":"old","about":"hi","pronouns":"she/her","displayName":"Old"}"#).finalize(&me).unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(old.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();
    let dir = std::env::temp_dir().join(format!("nosnya-prof-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let mut p = e.my_profile_fields().unwrap();
    assert_eq!(p.name, "old");
    assert_eq!(p.display_name, "Old");
    p.name = "new".into();
    p.about = "".into();
    p.birth_month = 8;
    p.birth_day = 25;
    std::thread::sleep(Duration::from_secs(1));
    e.update_profile(p).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let q = Command::new(nak()).args(["req", "-k", "0", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let got = String::from_utf8_lossy(&q.stdout).to_string();
    let newest = got.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).max_by_key(|v| v["created_at"].as_u64()).unwrap();
    let m: serde_json::Value = serde_json::from_str(newest["content"].as_str().unwrap()).unwrap();
    println!("{m}");
    assert_eq!(m["name"], "new");
    assert_eq!(m["pronouns"], "she/her", "kept a field we do not edit");
    assert_eq!(m["display_name"], "Old");
    assert!(m.get("about").is_none() && m.get("displayName").is_none());
    assert_eq!(m["birthday"]["month"], 8);
    assert!(m["birthday"].get("year").is_none());
}

/// A fake NWC wallet on a local relay: answers pay_invoice / get_balance (NIP-04).
#[test]
#[ignore]
fn nwc_pay_with_fake_wallet() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let port = 11250 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let wallet = Keys::generate();
    let app = Keys::generate();
    let uri = format!("nostr+walletconnect://{}?relay={}&secret={}", wallet.public_key().to_hex(), url, app.secret_key().to_secret_hex());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (w, u, a) = (wallet.clone(), url.clone(), app.public_key());
    rt.spawn(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(u.as_str()).await.unwrap();
        let f = serde_json::json!({"kinds": [23194], "#p": [w.public_key().to_hex()]});
        ws.send(Message::text(format!("[\"REQ\",\"w\",{f}]"))).await.unwrap();
        while let Some(Ok(Message::Text(t))) = ws.next().await {
            let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
            if v[0] != "EVENT" { continue }
            let ev = Event::from_json(v[2].to_string()).unwrap();
            let req: serde_json::Value = serde_json::from_str(&nip04::decrypt(w.secret_key(), &a, &ev.content).unwrap()).unwrap();
            let res = match req["method"].as_str().unwrap() {
                "pay_invoice" => serde_json::json!({"result_type": "pay_invoice", "result": {"preimage": "00ff"}}),
                _ => serde_json::json!({"result_type": "get_balance", "result": {"balance": 21_000_000}}),
            };
            let enc = nip04::encrypt(w.secret_key(), &a, res.to_string()).unwrap();
            let out = EventBuilder::new(Kind::WalletConnectResponse, enc)
                .tag(Tag::public_key(a))
                .tag(Tag::event(ev.id))
                .finalize(&w)
                .unwrap();
            ws.send(Message::text(format!("[\"EVENT\",{}]", out.as_json()))).await.unwrap();
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    let dir = std::env::temp_dir().join(format!("nosnya-nwc-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    assert_eq!(e.nwc_balance(uri.clone()).unwrap(), 21_000);
    assert_eq!(e.nwc_pay(uri.clone(), "lnbc210n1fake".into()).unwrap(), "00ff");
    assert!(e.nwc_pay("nostr+walletconnect://bad".into(), "x".into()).is_err());
}

/// wss:// is checked by the OS trust store: a self-made CA that is not trusted is refused,
/// public relays (normal CAs) still work.
#[test]
#[ignore]
fn wss_uses_platform_trust() {
    let dir = std::env::temp_dir().join(format!("nosnya-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_string_lossy().to_string();
    let sh = |c: &str| assert!(Command::new("sh").arg("-c").arg(c).current_dir(&d).status().unwrap().success(), "{c}");
    sh("openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 2 -subj /CN=nosnya-test-ca 2>/dev/null");
    sh("openssl req -newkey rsa:2048 -nodes -keyout srv.key -out srv.csr -subj /CN=127.0.0.1 2>/dev/null");
    sh("printf 'subjectAltName=IP:127.0.0.1\\nextendedKeyUsage=serverAuth\\n' > ext.cnf && openssl x509 -req -in srv.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out srv.pem -days 2 -extfile ext.cnf 2>/dev/null");
    let rt = tokio::runtime::Runtime::new().unwrap();
    // untrusted self-made CA: TLS must fail with a certificate error
    let port = 11350 + (std::process::id() % 40) as u16;
    let _srv = Relay(Command::new("openssl").args(["s_server", "-quiet", "-accept", &port.to_string(), "-cert", "srv.pem", "-key", "srv.key"]).current_dir(&d).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_millis(800));
    let r = rt.block_on(nosnya_core::tls::connect_ws(&format!("wss://127.0.0.1:{port}/")));
    let Err(e) = r else { panic!("must not connect") };
    let msg = format!("{e:?}");
    println!("untrusted: {msg}");
    assert!(msg.to_lowercase().contains("certificate") || msg.contains("UnknownIssuer") || msg.contains("InvalidCertificate"), "{msg}");
    // a public relay still connects
    let ok = rt.block_on(nosnya_core::tls::connect_ws("wss://yabu.me/"));
    assert!(ok.is_ok(), "{:?}", ok.err());
}

#[test]
#[ignore]
fn repost_and_quote() {
    let port = 11400 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let other = Keys::generate();
    let orig = EventBuilder::new(Kind::TextNote, "元の投稿").finalize(&other).unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    { use std::io::Write; c.stdin.take().unwrap().write_all(orig.as_json().as_bytes()).unwrap(); }
    c.wait().unwrap();
    let me = Keys::generate();
    let dir = std::env::temp_dir().join(format!("nosnya-rq-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(2));
    let id = orig.id.to_hex();
    e.repost(id.clone()).unwrap();
    e.quote_note(id.clone(), "これいい".into(), false).unwrap();
    e.quote_note(id.clone(), "".into(), true).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let q = Command::new(nak()).args(["req", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let evs: Vec<serde_json::Value> = String::from_utf8_lossy(&q.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let rp = evs.iter().find(|v| v["kind"] == 6).expect("repost");
    assert_eq!(rp["content"], "", "the original is never copied into the repost");
    assert!(rp["tags"].as_array().unwrap().iter().any(|t| t[0] == "e" && t[1] == id.as_str()));
    let e_tag = rp["tags"].as_array().unwrap().iter().find(|t| t[0] == "e").unwrap();
    assert!(e_tag[2].as_str().unwrap().starts_with("ws"), "relay hint in the e tag: {e_tag}");
    assert!(rp["tags"].as_array().unwrap().iter().any(|t| t[0] == "p" && t[1] == other.public_key().to_hex().as_str()));
    let quotes: Vec<_> = evs.iter().filter(|v| v["kind"] == 1).collect();
    assert_eq!(quotes.len(), 2);
    for qv in &quotes {
        assert!(qv["content"].as_str().unwrap().contains("nostr:nevent1"));
        let q = qv["tags"].as_array().unwrap().iter().find(|t| t[0] == "q").expect("q tag").clone();
        assert_eq!(q[1], id.as_str());
        assert!(q[2].as_str().unwrap().starts_with("ws"), "relay hint in q: {q}");
        assert_eq!(q[3], other.public_key().to_hex().as_str());
    }
    // a plain post that mentions a note also gets a q tag (NIP-18)
    let note1 = nostr::nips::nip19::ToBech32::to_bech32(&orig.id).unwrap();
    e.post_note(format!("見て nostr:{note1}"), None).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let q2 = Command::new(nak()).args(["req", "-k", "1", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let mentioned = String::from_utf8_lossy(&q2.stdout).lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).find(|v| v["content"].as_str().unwrap().starts_with("見て")).unwrap();
    assert!(mentioned["tags"].as_array().unwrap().iter().any(|t| t[0] == "q" && t[1] == id.as_str()), "{mentioned}");
    assert!(!mentioned["tags"].as_array().unwrap().iter().any(|t| t[0] == "e"), "a quote is not a reply");
    let has_p = |v: &serde_json::Value| v["tags"].as_array().unwrap().iter().any(|t| t[0] == "p");
    let silent = quotes.iter().find(|v| v["content"].as_str().unwrap().starts_with("これいい")).unwrap();
    assert!(!has_p(silent), "no p tag when not notifying");
    let loud = quotes.iter().find(|v| v["content"].as_str().unwrap().starts_with("nostr:")).unwrap();
    assert!(has_p(loud), "p tag when notifying");
    // the repost shows the original in the feed
    let rows = e.feed("global".into(), 50, None);
    let r = rows.iter().find(|r| r.kind == 6).expect("repost row");
    assert_eq!(r.reposted.as_ref().map(|o| o.id.clone()), Some(id));
}

/// A deleted note (NIP-09) disappears from the timeline and from reposts of it.
#[test]
#[ignore]
fn deleted_note_hidden_even_when_reposted() {
    let port = 11450 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let alice = Keys::generate();
    let bob = Keys::generate();
    let note = EventBuilder::new(Kind::TextNote, "あとで消す投稿").finalize(&alice).unwrap();
    // an old-style repost by someone else that embeds the full note
    let rp = EventBuilder::new(Kind::Repost, note.as_json())
        .tag(Tag::parse(["e", note.id.to_hex().as_str(), url.as_str()]).unwrap())
        .tag(Tag::parse(["p", alice.public_key().to_hex().as_str()]).unwrap())
        .custom_created_at(Timestamp::from(note.created_at.as_secs() + 1))
        .finalize(&bob)
        .unwrap();
    let del = EventBuilder::new(Kind::EventDeletion, "").tag(Tag::parse(["e", note.id.to_hex().as_str()]).unwrap()).finalize(&alice).unwrap();
    let send = |ev: &Event| {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    };
    send(&note);
    send(&rp);
    let dir = std::env::temp_dir().join(format!("nosnya-del-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(2));
    let rows = e.feed("global".into(), 50, None);
    assert!(rows.iter().any(|r| r.id == note.id.to_hex()));
    assert!(rows.iter().any(|r| r.kind == 6 && r.reposted.is_some()));
    // the author deletes it
    send(&del);
    e.close_feed("global".into());
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(2));
    let rows = e.feed("global".into(), 50, None);
    assert!(!rows.iter().any(|r| r.id == note.id.to_hex()), "deleted note still shown");
    let r = rows.iter().find(|r| r.kind == 6).expect("repost row");
    assert!(r.reposted.is_none(), "the repost must not show the deleted note from its embedded copy");
}

/// Mute (NIP-51 kind 10000) hides people and words everywhere; reports are NIP-56.
#[test]
#[ignore]
fn mute_and_report() {
    let port = 11500 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let troll = Keys::generate();
    let friend = Keys::generate();
    // an existing mute list from another app: keep its entries and private content
    let old = EventBuilder::new(Kind::MuteList, me.nip04_encrypt(&me.public_key(), r#"[["other","private","extra"]]"#).unwrap())
        .tag(Tag::parse(["t", "spamtag"]).unwrap())
        .finalize(&me)
        .unwrap();
    let send = |ev: &Event| {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    };
    send(&old);
    let a = EventBuilder::new(Kind::TextNote, "荒らしの投稿").finalize(&troll).unwrap();
    let b = EventBuilder::new(Kind::TextNote, "ふつうの投稿").finalize(&friend).unwrap();
    let c = EventBuilder::new(Kind::TextNote, "宣伝です SPAMWORD").finalize(&friend).unwrap();
    for ev in [&a, &b, &c] { send(ev); }
    let dir = std::env::temp_dir().join(format!("nosnya-mute-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(e.feed("global".into(), 50, None).len(), 3);
    let session = e.mute_session();
    assert!(e.set_muted(session, troll.public_key().to_hex(), true).is_err());
    assert!(e.migrate_mutes(session, "wrong".into()).is_err());
    e.migrate_mutes(session, old.id.to_hex()).unwrap();
    assert!(e.public_mute_revision().is_none());
    e.set_muted_word_local("local-only".into(), true).unwrap();
    e.set_muted(session, troll.public_key().to_hex(), true).unwrap();
    e.set_muted_word(e.mute_session(), "spamword".into(), true).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let rows = e.feed("global".into(), 50, None);
    assert_eq!(rows.len(), 1, "{:?}", rows.iter().map(|r| r.content.clone()).collect::<Vec<_>>());
    assert_eq!(rows[0].content, "ふつうの投稿");
    assert!(e.is_muted(troll.public_key().to_hex()));
    let list = e.mute_list();
    assert_eq!(list.people.len(), 1);
    assert_eq!(list.words, vec!["spamword".to_string()]);
    // the list on the relay kept the other app's entry and private content
    std::thread::sleep(Duration::from_millis(500));
    let q = Command::new(nak()).args(["req", "-k", "10000", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let newest = String::from_utf8_lossy(&q.stdout).lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).max_by_key(|v| v["created_at"].as_u64()).unwrap();
    assert_eq!(newest["tags"], serde_json::json!([]));
    let data = me.nip44_decrypt(&me.public_key(), newest["content"].as_str().unwrap()).unwrap();
    assert!(!data.contains("local-only"));
    let tags: Vec<Vec<String>> = serde_json::from_str(&data).unwrap();
    assert!(tags.iter().any(|t| t == &["other", "private", "extra"]));
    assert!(tags.iter().any(|t| t == &["word", "spamword"]));
    assert!(tags.iter().any(|t| t[0] == "t" && t[1] == "spamtag"));
    assert!(tags.iter().any(|t| t[0] == "p" && t[1] == troll.public_key().to_hex().as_str()));
    // unmute brings them back
    e.set_muted(e.mute_session(), troll.public_key().to_hex(), false).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.feed("global".into(), 50, None).len(), 2);
    // reports
    e.report_note(a.id.to_hex(), troll.public_key().to_hex(), "spam".into(), "繰り返し宣伝".into()).unwrap();
    e.report_user(troll.public_key().to_hex(), "impersonation".into(), "".into()).unwrap();
    assert!(e.report_user(troll.public_key().to_hex(), "bogus".into(), "".into()).is_err());
    std::thread::sleep(Duration::from_millis(500));
    let q = Command::new(nak()).args(["req", "-k", "1984", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let reps: Vec<serde_json::Value> = String::from_utf8_lossy(&q.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(reps.len(), 2);
    assert!(reps.iter().any(|r| r["tags"].as_array().unwrap().iter().any(|t| t[0] == "e" && t[2] == "spam")));
    assert!(reps.iter().any(|r| r["tags"].as_array().unwrap().iter().any(|t| t[0] == "p" && t[2] == "impersonation")));
}

/// Link spam: replies / mentions with a URL from people we do not follow are hidden.
#[test]
#[ignore]
fn stranger_link_replies_hidden() {
    let port = 11550 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let friend = Keys::generate();
    let spammer = Keys::generate();
    let send = |ev: &Event| {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    };
    // I follow `friend`
    send(&EventBuilder::new(Kind::ContactList, "").tag(Tag::parse(["p", friend.public_key().to_hex().as_str()]).unwrap()).finalize(&me).unwrap());
    let mine = EventBuilder::new(Kind::TextNote, "投稿したよ").finalize(&me).unwrap();
    send(&mine);
    let reply = |k: &Keys, text: &str| EventBuilder::new(Kind::TextNote, text)
        .tag(Tag::parse(["e", mine.id.to_hex().as_str(), "", "root"]).unwrap())
        .tag(Tag::parse(["p", me.public_key().to_hex().as_str()]).unwrap())
        .finalize(k).unwrap();
    let spam = reply(&spammer, "Claim your airdrop! https://free-airdrop.example/claim");
    let spam2 = reply(&spammer, "free-nostr-gift.xyz で受け取って");
    let ok1 = reply(&spammer, "いい投稿ですね");
    let ok2 = reply(&friend, "これ見て https://example.com/a");
    for ev in [&spam, &spam2, &ok1, &ok2] { send(ev); }
    let dir = std::env::temp_dir().join(format!("nosnya-sl-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    e.open_feed("notifications".into());
    std::thread::sleep(Duration::from_secs(2));
    let notifs: Vec<String> = e.feed("notifications".into(), 50, None).into_iter().map(|r| r.content).collect();
    println!("{notifs:?}");
    assert_eq!(notifs.len(), 2, "{notifs:?}");
    assert!(notifs.iter().all(|c| !c.contains("airdrop") && !c.contains("gift")));
    assert_eq!(e.unread_notifications(0), 2);
    let replies: Vec<String> = e.replies(mine.id.to_hex(), 50).into_iter().map(|r| r.content).collect();
    assert_eq!(replies.len(), 2, "{replies:?}");
    // the setting turns it off
    e.set_hide_stranger_links(false);
    assert_eq!(e.feed("notifications".into(), 50, None).len(), 4);
}

/// Device-only mutes: hidden locally, nothing published, kept across restarts.
#[test]
#[ignore]
fn local_mute_not_published() {
    let port = 11600 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let other = Keys::generate();
    let note = EventBuilder::new(Kind::TextNote, "見たくない投稿").finalize(&other).unwrap();
    let note2 = EventBuilder::new(Kind::TextNote, "ネタバレ注意").finalize(&me).unwrap();
    for ev in [&note, &note2] {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    }
    let dir = std::env::temp_dir().join(format!("nosnya-lm-{}", std::process::id()));
    let mk = || {
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec![url.clone()]);
        e.configure_cluster(false);
        e.clone().start();
        e.login(me.secret_key().to_bech32().unwrap()).unwrap();
        e
    };
    let e = mk();
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(e.feed("global".into(), 50, None).len(), 2);
    e.set_muted_local(other.public_key().to_hex(), true).unwrap();
    e.set_muted_word_local("ネタバレ".into(), true).unwrap();
    assert_eq!(e.feed("global".into(), 50, None).len(), 0);
    assert_eq!(e.mute_state(other.public_key().to_hex()), "local");
    assert!(e.mute_list().people.is_empty(), "public list stays empty");
    std::thread::sleep(Duration::from_millis(600));
    let q = Command::new(nak()).args(["req", "-k", "10000", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    assert!(String::from_utf8_lossy(&q.stdout).trim().is_empty(), "nothing published");
    drop(e);
    // a new engine on the same data dir still has them
    let e2 = mk();
    let l = e2.local_mute_list();
    assert_eq!(l.people.len(), 1);
    assert_eq!(l.words, vec!["ネタバレ".to_string()]);
    e2.set_muted_local(other.public_key().to_hex(), false).unwrap();
    assert_eq!(e2.mute_state(other.public_key().to_hex()), "");
}

/// Reposting / quoting a channel message (kind 42): looked up by id, any kind.
#[test]
#[ignore]
fn repost_and_quote_chat_message() {
    let port = 11650 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let ch = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"t"}"#).finalize(&me).unwrap();
    let msg = EventBuilder::new(Kind::ChannelMessage, "チャットの発言").tag(Tag::parse(["e", ch.id.to_hex().as_str(), "", "root"]).unwrap()).finalize(&me).unwrap();
    for ev in [&ch, &msg] {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    }
    let dir = std::env::temp_dir().join(format!("nosnya-rqc-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    e.open_channel(ch.id.to_hex());
    std::thread::sleep(Duration::from_secs(2));
    let id = msg.id.to_hex();
    e.repost(id.clone()).unwrap();
    e.quote_note(id.clone(), "ほーん".into(), false).unwrap();
    assert!(e.quote_message(String::new(), id.clone(), "invalid".into(), false).is_err());
    let attachment = "https://example.invalid/img.webp";
    e.quote_message(ch.id.to_hex(), id.clone(), attachment.into(), false).unwrap();
    e.open_feed("global".into());
    std::thread::sleep(Duration::from_secs(1));
    let result = Command::new(nak()).args(["req", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let events: Vec<serde_json::Value> = String::from_utf8_lossy(&result.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let notes: Vec<_> = events.iter().filter(|v| v["kind"] == 1).collect();
    assert_eq!(notes.len(), 1, "only the explicit timeline quote");
    assert!(notes[0]["content"].as_str().unwrap().starts_with("ほーん\n\nnostr:nevent1"));
    let quotes: Vec<_> = events.iter().filter(|v| v["kind"] == 42 && v["id"] != id).collect();
    assert_eq!(quotes.len(), 1);
    assert!(quotes[0]["content"].as_str().unwrap().starts_with(&format!("{attachment}\n\nnostr:nevent1")));
    let tags = quotes[0]["tags"].as_array().unwrap();
    assert!(tags.iter().any(|t| t[0] == "e" && t[1] == ch.id.to_hex() && t[3] == "root"));
    assert!(tags.iter().any(|t| t[0] == "q" && t[1] == id));
    assert!(!tags.iter().any(|t| t[0] == "p"));
    let rows = e.feed("global".into(), 50, None);
    let rp = rows.iter().find(|r| r.kind == 16).expect("generic repost row in the feed");
    let o = rp.reposted.as_ref().expect("original resolved");
    assert_eq!(o.id, id);
    // quote card lookup
    let q = e.quoted_note(id.clone(), vec![]).expect("quoted chat message");
    assert_eq!(q.kind, 42);
    assert!(q.content.contains("チャットの発言"));
    // a fresh engine (original not stored) fetches it by id from relays
    let dir2 = std::env::temp_dir().join(format!("nosnya-rqc2-{}", std::process::id()));
    let e2 = Engine::new(dir2.to_string_lossy().into_owned()).unwrap();
    e2.set_fallback_relays(vec![url.clone()]);
    e2.configure_cluster(false);
    e2.clone().start();
    std::thread::sleep(Duration::from_secs(1));
    std::thread::sleep(Duration::from_secs(2));
    let _ = e2.quoted_note(id.clone(), vec![]);
    std::thread::sleep(Duration::from_secs(1));
    assert!(e2.quoted_note(id, vec![]).is_some(), "fetched by id without a kind filter");
}

/// 1,100 follows: the home REQ must stay under the relay's message limit (it is
/// split), so the relay does not drop us and the timeline arrives.
#[test]
#[ignore]
fn many_follows_req_is_split() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    // a tiny relay in front of nak serve that drops any message over 128 KB and counts connections
    let port = 12100 + (std::process::id() % 40) as u16;
    let back = port + 50;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &back.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let conns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let c2 = conns.clone();
    rt.spawn(async move {
        let l = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        loop {
            let (s, _) = l.accept().await.unwrap();
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(ws) = tokio_tungstenite::accept_async(s).await else { return };
                let (up, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{back}/")).await.unwrap();
                let (mut cw, mut cr) = ws.split();
                let (mut uw, mut ur) = up.split();
                loop {
                    tokio::select! {
                        m = cr.next() => match m {
                            Some(Ok(Message::Text(t))) => {
                                if t.len() > 128 * 1024 { return; } // like strfry: drop the connection
                                if uw.send(Message::text(t.to_string())).await.is_err() { return; }
                            }
                            _ => return,
                        },
                        m = ur.next() => match m {
                            Some(Ok(Message::Text(t))) => { if cw.send(Message::text(t.to_string())).await.is_err() { return; } }
                            _ => return,
                        },
                    }
                }
            });
        }
    });
    std::thread::sleep(Duration::from_millis(300));
    let url = format!("ws://127.0.0.1:{port}/");
    let me = Keys::generate();
    let friends: Vec<Keys> = (0..1100).map(|_| Keys::generate()).collect();
    let mut contact = EventBuilder::new(Kind::ContactList, "");
    for f in &friends {
        contact = contact.tag(Tag::parse(["p", f.public_key().to_hex().as_str()]).unwrap());
    }
    let contact = contact.finalize(&me).unwrap();
    // the last friend posted; it must reach the home timeline
    let note = EventBuilder::new(Kind::TextNote, "フォローの最後の人の投稿").finalize(&friends[1099]).unwrap();
    for ev in [&contact, &note] {
        let mut c = Command::new(nak()).args(["event", &format!("ws://127.0.0.1:{back}/")]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    }
    let dir = std::env::temp_dir().join(format!("nosnya-mf-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    e.open_feed("home".into());
    std::thread::sleep(Duration::from_secs(6));
    let rows = e.feed("home".into(), 50, None);
    let n = conns.load(std::sync::atomic::Ordering::SeqCst);
    println!("connections {n}, rows {}", rows.len());
    assert!(rows.iter().any(|r| r.content == "フォローの最後の人の投稿"), "home timeline got the note");
    assert!(n <= 2, "reconnected {n} times");
}

/// @ completion candidates, p tags for nostr:npub mentions, replying from notifications.
#[test]
#[ignore]
fn mentions_and_reply_from_notifications() {
    let port = 12200 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let alice = Keys::generate();
    let bob = Keys::generate();
    let send = |ev: &Event| {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    };
    send(&EventBuilder::new(Kind::Metadata, r#"{"name":"alice","display_name":"ありす"}"#).finalize(&alice).unwrap());
    send(&EventBuilder::new(Kind::Metadata, r#"{"name":"albert"}"#).finalize(&bob).unwrap());
    send(&EventBuilder::new(Kind::ContactList, "").tag(Tag::parse(["p", alice.public_key().to_hex().as_str()]).unwrap()).finalize(&me).unwrap());
    // alice mentions me in a note, and replies to me in a channel
    let ch = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"room"}"#).finalize(&alice).unwrap();
    let note = EventBuilder::new(Kind::TextNote, "やあ").tag(Tag::parse(["p", me.public_key().to_hex().as_str()]).unwrap()).finalize(&alice).unwrap();
    let msg = EventBuilder::new(Kind::ChannelMessage, "チャンネルから")
        .tag(Tag::parse(["e", ch.id.to_hex().as_str(), "", "root"]).unwrap())
        .tag(Tag::parse(["p", me.public_key().to_hex().as_str()]).unwrap())
        .finalize(&alice)
        .unwrap();
    for ev in [&ch, &note, &msg] { send(ev); }
    let dir = std::env::temp_dir().join(format!("nosnya-mention-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    e.open_feed("global".into());
    e.open_feed("notifications".into());
    // profiles are fetched when shown (the profile screen opens them)
    e.open_profile(alice.public_key().to_hex());
    e.open_profile(bob.public_key().to_hex());
    for _ in 0..40 {
        let a = e.profile(alice.public_key().to_hex()).username;
        let b = e.profile(bob.public_key().to_hex()).username;
        if !a.is_empty() && !b.is_empty() { break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    // completion: "al" finds both, the followed one first
    let c = e.mention_candidates("al".into(), vec![], 10);
    let names: Vec<String> = c.iter().map(|m| m.username.clone()).collect();
    println!("{names:?}");
    assert_eq!(names.first().map(String::as_str), Some("alice"), "{names:?}");
    assert!(names.contains(&"albert".to_string()));
    assert!(e.mention_candidates("ありす".into(), vec![], 10).iter().any(|m| m.username == "alice"));
    assert!(e.mention_candidates("zzz".into(), vec![], 10).is_empty());
    // a post with nostr:npub gets a p tag
    let npub = nostr::nips::nip19::ToBech32::to_bech32(&bob.public_key()).unwrap();
    e.post_note(format!("こんにちは nostr:{npub} さん"), None).unwrap();
    // reply from the notifications: note -> kind 1, channel message -> kind 42 in that channel
    e.reply_to_event(note.id.to_hex(), "返信です".into()).unwrap();
    e.reply_to_event(msg.id.to_hex(), "チャンネルで返信".into()).unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let q = Command::new(nak()).args(["req", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let evs: Vec<serde_json::Value> = String::from_utf8_lossy(&q.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let has_tag = |v: &serde_json::Value, k: &str, val: &str| v["tags"].as_array().unwrap().iter().any(|t| t[0] == k && t[1] == val);
    let m = evs.iter().find(|v| v["content"].as_str().unwrap().starts_with("こんにちは")).unwrap();
    assert!(has_tag(m, "p", &bob.public_key().to_hex()), "mention p tag");
    let r1 = evs.iter().find(|v| v["content"] == "返信です").unwrap();
    assert_eq!(r1["kind"], 1);
    assert!(has_tag(r1, "e", &note.id.to_hex()) && has_tag(r1, "p", &alice.public_key().to_hex()));
    let r2 = evs.iter().find(|v| v["content"] == "チャンネルで返信").unwrap();
    assert_eq!(r2["kind"], 42, "a channel message is answered in the channel");
    assert!(has_tag(r2, "e", &ch.id.to_hex()) && has_tag(r2, "e", &msg.id.to_hex()));
    assert!(has_tag(r2, "p", &alice.public_key().to_hex()), "the author is notified");
}

/// Custom emoji typed as :shortcode: (palette) get NIP-30 emoji tags when posting.
#[test]
#[ignore]
fn custom_emoji_tags_on_post() {
    let port = 12300 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let list = EventBuilder::new(Kind::Custom(10030), "")
        .tag(Tag::parse(["emoji", "nyan", "https://e.example/nyan.png"]).unwrap())
        .tag(Tag::parse(["emoji", "kani", "https://e.example/kani.png"]).unwrap())
        .finalize(&me)
        .unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    { use std::io::Write; c.stdin.take().unwrap().write_all(list.as_json().as_bytes()).unwrap(); }
    c.wait().unwrap();
    let dir = std::env::temp_dir().join(format!("nosnya-emo-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    for _ in 0..20 {
        if e.my_emojis().len() == 2 { break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(e.my_emojis().len(), 2);
    e.post_note(":nyan::nyan::kani: 🐯 :unknown:".into(), None).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let q = Command::new(nak()).args(["req", "-k", "1", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    let v: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&q.stdout).lines().next().unwrap()).unwrap();
    let emoji: Vec<(String, String)> = v["tags"].as_array().unwrap().iter().filter(|t| t[0] == "emoji").map(|t| (t[1].as_str().unwrap().to_string(), t[2].as_str().unwrap().to_string())).collect();
    println!("{emoji:?}");
    assert_eq!(emoji.len(), 2, "one tag per shortcode, none for unknown");
    assert!(emoji.contains(&("nyan".into(), "https://e.example/nyan.png".into())));
    assert!(emoji.contains(&("kani".into(), "https://e.example/kani.png".into())));
}

#[test]
#[ignore]
fn drawing_post_gallery_and_delete() {
    use nosnya_core::draw::*;
    use nosnya_core::engine::DrawPost;
    let port = 12500 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let dir = std::env::temp_dir().join(format!("nosnya-draw-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    let d = Drawing {
        width: 800,
        height: 800,
        background: "#ffffff".into(),
        layers: vec![Layer { name: "a".into(), visible: true, opacity: 1.0, author: String::new(), strokes: vec![Stroke { color: "#e94560".into(), width: 4.0, opacity: 1.0, points: (0..50).map(|i| Point { x: i as f32 * 10.0, y: 400.0 + (i as f32 / 4.0).sin() * 40.0 }).collect() }], pixels: None }],
    };
    let enc = encode(&d).unwrap();
    let naddr = e
        .post_drawing(DrawPost {
            identifier: "test-1".into(),
            title: "ねこ".into(),
            summary: "はじめての絵".into(),
            hashtags: vec!["#Cat".into()],
            collab: "anyone".into(),
            content: enc.content.clone(),
            width: 800,
            height: 800,
            layers: 1,
            pixel: false,
            image_url: "https://example.com/a.webp".into(),
            parent: String::new(),
            timeline: true,
        })
        .unwrap();
    assert!(naddr.starts_with("naddr1"));
    // local gallery (nostrdb ingests on its own threads: a moment)
    std::thread::sleep(Duration::from_millis(300));
    let rows = e.drawings("mine".into(), 10);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "ねこ");
    assert_eq!(rows[0].collab, "anyone");
    assert_eq!(e.drawings("collab".into(), 10).len(), 0, "my own drawing is not in コラボ募集");
    assert!(draw_decode(rows[0].content.clone()).is_some());
    // relay got the drawing, the collab setting and the timeline note
    let mut got = String::new();
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(250));
        let q = Command::new(nak()).args(["req", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
        got = String::from_utf8_lossy(&q.stdout).to_string();
        if got.lines().count() >= 3 { break; }
    }
    let evs: Vec<serde_json::Value> = got.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let kinds: Vec<u64> = evs.iter().map(|v| v["kind"].as_u64().unwrap()).collect();
    assert!(kinds.contains(&31892) && kinds.contains(&31893) && kinds.contains(&1), "{kinds:?}");
    let note = evs.iter().find(|v| v["kind"] == 1).unwrap();
    let text = note["content"].as_str().unwrap();
    assert!(text.contains("はじめての絵") && text.contains("https://example.com/a.webp") && text.contains("nostr:naddr1"), "{text}");
    assert!(!text.contains("kind"), "no kind number in the text");
    let drawing = evs.iter().find(|v| v["kind"] == 31892).unwrap();
    let tags = drawing["tags"].to_string();
    assert!(tags.contains("[\"t\",\"cat\"]") && tags.contains("[\"alt\""));
    // replacing keeps one drawing; deleting hides it
    let id = rows[0].id.clone();
    e.delete_drawing(id, "test-1".into()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.drawings("mine".into(), 10).len(), 0);
    // garbage is refused
    let mut bad = DrawPost { identifier: "x".into(), title: String::new(), summary: String::new(), hashtags: vec![], collab: "anyone".into(), content: "nd:zzzzz".into(), width: 800, height: 800, layers: 1, pixel: false, image_url: String::new(), parent: String::new(), timeline: false };
    assert!(e.post_drawing(bad.clone()).is_err());
    bad.content = "hello".into();
    assert!(e.post_drawing(bad).is_err());
}

#[test]
#[ignore]
fn drawing_collab_family() {
    use nosnya_core::draw::*;
    use nosnya_core::engine::DrawPost;
    let port: u16 = std::env::var("DRAWPORT").ok().and_then(|v| v.parse().ok()).unwrap_or(12550 + (std::process::id() % 40) as u16);
    let _relay = if std::env::var("DRAWPORT").is_err() { Some(Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())) } else { None };
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let (ka, kb, kc) = (Keys::generate(), Keys::generate(), Keys::generate());
    let engine = |k: &Keys, n: &str| {
        let dir = std::env::temp_dir().join(format!("nosnya-collab-{n}-{}", std::process::id()));
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec![url.clone()]);
        e.configure_cluster(false);
        e.clone().start();
        e.login(k.secret_key().to_bech32().unwrap()).unwrap();
        e
    };
    let (a, b, c) = (engine(&ka, "a"), engine(&kb, "b"), engine(&kc, "c"));
    // A follows B (not C); the first follow list needs a moment after login
    let mut ok = false;
    for _ in 0..40 {
        if a.set_following(kb.public_key().to_hex(), true).is_ok() { ok = true; break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(ok);
    let layer = |name: &str, y: f32, color: &str| Drawing {
        width: 800,
        height: 800,
        background: "#ffffff".into(),
        layers: vec![Layer { name: name.into(), visible: true, opacity: 1.0, author: String::new(), strokes: vec![Stroke { color: color.into(), width: 6.0, opacity: 1.0, points: (0..20).map(|i| Point { x: 100.0 + i as f32 * 30.0, y }).collect() }], pixels: None }],
    };
    let post = |e: &Engine, id: &str, d: &Drawing, parent: &str, collab: &str| {
        e.post_drawing(DrawPost { identifier: id.into(), title: id.into(), summary: String::new(), hashtags: vec![], collab: collab.into(), content: encode(d).unwrap().content, width: 800, height: 800, layers: 1, pixel: false, image_url: String::new(), parent: parent.into(), timeline: false })
    };
    post(&a, "a1", &layer("A", 100.0, "#e94560"), "", "follows").unwrap();
    let root = format!("31892:{}:a1", ka.public_key().to_hex());
    std::thread::sleep(Duration::from_millis(800));
    // B and C see A's drawing, its setting and A's follow list
    let wait = |e: &Engine, cond: &dyn Fn(&Engine) -> bool| {
        for _ in 0..40 {
            if cond(e) { return true; }
            std::thread::sleep(Duration::from_millis(250));
        }
        false
    };
    for e in [&b, &c] {
        e.open_drawing_family(root.clone());
        e.open_drawings();
    }
    let okb = wait(&b, &|e| { e.open_drawing_family(root.clone()); e.can_add_to_drawing(root.clone()) });
    assert!(okb, "B (followed) may add");
    assert!(wait(&c, &|e| { e.open_drawing_family(root.clone()); e.drawing(ka.public_key().to_hex(), "a1".into()).is_some() && e.drawing_family(root.clone()).len() == 1 }));
    std::thread::sleep(Duration::from_millis(800));
    assert!(!c.can_add_to_drawing(root.clone()), "C (not followed) may not");
    assert!(post(&c, "c1", &layer("C", 300.0, "#222222"), &root, "anyone").is_err(), "refused locally");
    // B adds onto A
    post(&b, "b1", &layer("B", 200.0, "#4d96ff"), &root, "anyone").unwrap();
    let addr_b = format!("31892:{}:b1", kb.public_key().to_hex());
    // A sees the family: A -> B
    a.open_drawing_family(root.clone());
    assert!(wait(&a, &|e| { e.open_drawing_family(root.clone()); e.drawing_family(root.clone()).len() == 2 }), "family {:?}", a.drawing_family(root.clone()).len());
    let fam = a.drawing_family(root.clone());
    assert_eq!(fam[0].row.address, root);
    assert_eq!(fam[0].children, 1);
    assert_eq!(fam[1].row.address, addr_b);
    assert_eq!(fam[1].depth, 1);
    // merged picture: A's layer under B's, authors recorded
    let m = a.drawing_merged(addr_b.clone()).unwrap();
    assert_eq!(m.layers.len(), 2);
    assert_eq!(m.layers[0].name, "A");
    assert_eq!(m.layers[1].name, "B");
    assert_eq!(m.layers[1].author, kb.public_key().to_hex()[..8]);
    let path = a.drawing_path(addr_b.clone());
    assert_eq!(path.iter().map(|r| r.title.clone()).collect::<Vec<_>>(), vec!["a1", "b1"]);
    // the addition names both and notifies A
    let q = Command::new(nak()).args(["req", "-k", "31892", "-a", &kb.public_key().to_hex(), &url]).output().unwrap();
    let ev: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&q.stdout).lines().next().unwrap()).unwrap();
    let tags = ev["tags"].to_string();
    assert!(tags.contains(&format!("[\"a\",\"{root}\"")) && tags.contains("\"root\"") && tags.contains(&format!("[\"p\",\"{}\"]", ka.public_key().to_hex())), "{tags}");
    // an addition by C made outside the rules (another client) is not shown
    let forged = EventBuilder::new(Kind::Custom(31892), encode(&layer("C", 300.0, "#222222")).unwrap().content)
        .tags([Tag::parse(["d", "c1"]).unwrap(), Tag::parse(["a", root.as_str(), "", "root"]).unwrap()])
        .finalize(&kc)
        .unwrap();
    let mut cmd = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        cmd.stdin.take().unwrap().write_all(forged.as_json().as_bytes()).unwrap();
    }
    cmd.wait().unwrap();
    a.open_drawing_family(root.clone());
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(a.drawing_family(root.clone()).len(), 2, "C's addition is hidden");
    // A closes the family: B's earlier addition stays
    std::thread::sleep(Duration::from_millis(1100));
    a.set_drawing_collab("a1".into(), "none".into()).unwrap();
    assert!(b.set_drawing_collab("b1".into(), "anyone".into()).is_err(), "only the first drawer decides");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(a.drawing_family(root.clone()).len(), 2, "made while allowed: stays");
    assert!(!b.can_add_to_drawing(root.clone()) || { b.open_drawing_family(root.clone()); wait(&b, &|e| !e.can_add_to_drawing(root.clone())) });
}

/// Seeds a relay (DRAWPORT) with a small drawing family for UI checks; prints the root address.
#[test]
#[ignore]
fn seed_drawing_family() {
    use nosnya_core::draw::*;
    use nosnya_core::engine::DrawPost;
    let Ok(port) = std::env::var("DRAWPORT") else { return };
    let url = format!("ws://localhost:{port}/");
    let mk = |n: &str| {
        let k = Keys::generate();
        let dir = std::env::temp_dir().join(format!("nosnya-seed-{n}-{}", std::process::id()));
        let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
        e.set_fallback_relays(vec![url.clone()]);
        e.configure_cluster(false);
        e.clone().start();
        e.login(k.secret_key().to_bech32().unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let _ = e.update_profile(nosnya_core::engine::EditableProfile { name: n.to_string(), display_name: n.to_string(), about: String::new(), picture: String::new(), banner: String::new(), website: String::new(), nip05: String::new(), lud16: String::new(), birth_year: 0, birth_month: 0, birth_day: 0 });
        (k, e)
    };
    let wave = |y: f32, color: &str, n: usize| (0..n).map(|i| Stroke { color: color.into(), width: 8.0, opacity: 1.0, points: (0..30).map(|j| Point { x: 80.0 + j as f32 * 22.0, y: y + i as f32 * 30.0 + (j as f32 / 3.0 + i as f32).sin() * 12.0 }).collect() }).collect::<Vec<_>>();
    let d = |name: &str, s: Vec<Stroke>| Drawing { width: 800, height: 800, background: "#ffffff".into(), layers: vec![Layer { name: name.into(), visible: true, opacity: 1.0, author: String::new(), strokes: s, pixels: None }] };
    let post = |e: &Engine, id: &str, dr: Drawing, parent: &str, title: &str| {
        let mut r = Err(nosnya_core::engine::NosnyaError::Msg("x".into()));
        for _ in 0..20 {
            r = e.post_drawing(DrawPost { identifier: id.into(), title: title.into(), summary: String::new(), hashtags: vec![], collab: "anyone".into(), content: encode(&dr).unwrap().content, width: 800, height: 800, layers: 1, pixel: false, image_url: String::new(), parent: parent.into(), timeline: false });
            if r.is_ok() { break; }
            e.open_drawing_family(parent.into());
            std::thread::sleep(Duration::from_millis(400));
        }
        r.unwrap();
    };
    let (ka, a) = mk("あおい");
    std::thread::sleep(Duration::from_secs(1));
    post(&a, "root", d("空", wave(120.0, "#4d96ff", 4)), "", "海の絵");
    let root = format!("31892:{}:root", ka.public_key().to_hex());
    std::thread::sleep(Duration::from_secs(1));
    let (kb, b) = mk("べに");
    post(&b, "b", d("太陽", wave(320.0, "#e94560", 3)), &root, "夕日を足した");
    let addr_b = format!("31892:{}:b", kb.public_key().to_hex());
    std::thread::sleep(Duration::from_secs(1));
    let (_kc, c) = mk("くろ");
    post(&c, "c", d("鳥", wave(480.0, "#222222", 2)), &addr_b, "鳥");
    let (_kd, dd) = mk("みどり");
    post(&dd, "d", d("草", wave(620.0, "#3dd6a3", 3)), &addr_b, "草");
    let (_kf, f) = mk("きいろ");
    post(&f, "f", d("星", wave(560.0, "#ffb648", 2)), &root, "星");
    std::thread::sleep(Duration::from_secs(1));
    println!("ROOT {root}\nB {addr_b}");
}

#[test]
#[ignore]
fn relay_list_edit_read_write() {
    use nosnya_core::engine::MyRelay;
    let pa = 12650 + (std::process::id() % 20) as u16;
    let pb = pa + 30;
    let _ra = Relay(Command::new(nak()).args(["serve", "--port", &pa.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let _rb = Relay(Command::new(nak()).args(["serve", "--port", &pb.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let (ua, ub) = (format!("ws://localhost:{pa}/"), format!("ws://localhost:{pb}/"));
    let me = Keys::generate();
    // an existing list from another client, with an extra tag that must survive
    let old = EventBuilder::new(Kind::RelayList, "")
        .tag(Tag::parse(["r", ua.as_str()]).unwrap())
        .tag(Tag::parse(["x-client", "keep"]).unwrap())
        .finalize(&me)
        .unwrap();
    let mut c = Command::new(nak()).args(["event", &ua]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(old.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();
    let dir = std::env::temp_dir().join(format!("nosnya-relays-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![ua.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    for _ in 0..40 {
        e.fetch_my_relay_list();
        if e.my_relay_list().is_some() { break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(e.my_relay_list().unwrap(), vec![MyRelay { url: ua.clone(), read: true, write: true }]);
    // bad input
    assert!(e.save_my_relay_list(vec![]).is_err());
    assert!(e.save_my_relay_list(vec![MyRelay { url: ua.clone(), read: true, write: false }]).is_err(), "needs a write relay");
    assert!(e.save_my_relay_list(vec![MyRelay { url: "not a url".into(), read: true, write: true }]).is_err());
    assert_eq!(e.normalize_relay("localhost:9".into()).as_deref(), Some("wss://localhost:9/"));
    // A read-only, B write-only
    std::thread::sleep(Duration::from_millis(1100));
    e.save_my_relay_list(vec![MyRelay { url: ua.clone(), read: true, write: false }, MyRelay { url: ub.clone(), read: false, write: true }]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.my_relay_list().unwrap(), vec![MyRelay { url: ua.clone(), read: true, write: false }, MyRelay { url: ub.clone(), read: false, write: true }]);
    // both relays have the new list (B was not connected before)
    std::thread::sleep(Duration::from_secs(2));
    for u in [&ua, &ub] {
        let q = Command::new(nak()).args(["req", "-k", "10002", "-a", &me.public_key().to_hex(), u]).output().unwrap();
        let newest = String::from_utf8_lossy(&q.stdout).lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).max_by_key(|v| v["created_at"].as_u64()).expect(u);
        let tags = newest["tags"].to_string();
        assert!(tags.contains(&format!("[\"r\",\"{ua}\",\"read\"]")) && tags.contains(&format!("[\"r\",\"{ub}\",\"write\"]")), "{u}: {tags}");
        assert!(tags.contains("x-client"), "other tags kept");
    }
    // Both relays are still connected for reading. Only B may receive public posts.
    for _ in 0..40 {
        if e.connected_relays() == 2 { break; }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(e.connected_relays(), 2);
    let channel = "a1".repeat(32);
    assert_eq!(e.post_note("writer only".into(), None).unwrap(), vec![ub.clone()]);
    assert_eq!(e.post_message(channel, "writer chat".into(), None).unwrap(), vec![ub.clone()]);
    for u in [&ub, &ua] {
        let mut contents = String::new();
        for _ in 0..20 {
            let q = Command::new(nak()).args(["req", "-k", "1", "-k", "42", "-a", &me.public_key().to_hex(), u]).output().unwrap();
            assert!(q.status.success());
            contents = String::from_utf8(q.stdout).unwrap();
            if u == &ua || (contents.contains("writer only") && contents.contains("writer chat")) { break; }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(contents.contains("writer only"), u == &ub);
        assert_eq!(contents.contains("writer chat"), u == &ub);
    }
}

#[test]
#[ignore]
fn delete_own_note_and_message() {
    let port = 12720 + (std::process::id() % 20) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let other = Keys::generate();
    let dir = std::env::temp_dir().join(format!("nosnya-delown-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // a channel and a message in it, and a note
    let ch = EventBuilder::new(Kind::ChannelCreation, r#"{"name":"t","about":"","picture":""}"#).finalize(&other).unwrap();
    let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    {
        use std::io::Write;
        c.stdin.take().unwrap().write_all(ch.as_json().as_bytes()).unwrap();
    }
    c.wait().unwrap();
    let cid = ch.id.to_hex();
    e.open_channel(cid.clone());
    std::thread::sleep(Duration::from_millis(800));
    e.post_message(cid.clone(), "消すメッセージ".into(), None).unwrap();
    e.post_note("消すノート".into(), None).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let msg = e.messages(cid.clone(), 50, None).into_iter().find(|m| m.content == "消すメッセージ").unwrap();
    let note = e.feed("global".into(), 50, None).into_iter().find(|r| r.content == "消すノート").expect("note in global");
    let v0 = e.channel_version(cid.clone(), 50);
    let f0 = e.feed_version("global".into());
    // someone else's event cannot be deleted
    assert!(e.delete_event(ch.id.to_hex()).is_err());
    e.delete_event(msg.id.clone()).unwrap();
    e.delete_event(note.id.clone()).unwrap();
    // right away (what the lists check on the next tick)
    assert_ne!(e.feed_version("global".into()), f0, "timeline redraws at once");
    std::thread::sleep(Duration::from_millis(150));
    let gone = e.deleted_among(vec![msg.id.clone(), note.id.clone(), cid.clone()]);
    assert!(gone.contains(&msg.id) && gone.contains(&note.id) && !gone.contains(&cid), "{gone:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(e.messages(cid.clone(), 50, None).iter().all(|m| m.id != msg.id), "message hidden");
    assert!(e.feed("global".into(), 50, None).iter().all(|r| r.id != note.id), "note hidden");
    assert_ne!(e.channel_version(cid.clone(), 50), v0, "channel redraws");
    // the relay honours NIP-09 (nak serve drops the deleted events): both are gone there too
    let mut gone = false;
    for _ in 0..20 {
        let q = Command::new(nak()).args(["req", "-a", &me.public_key().to_hex(), "-k", "1", "-k", "42", &url]).output().unwrap();
        let out = String::from_utf8_lossy(&q.stdout).to_string();
        if !out.contains(&msg.id) && !out.contains(&note.id) { gone = true; break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(gone, "relay deleted both");
}

#[test]
#[ignore]
fn reaction_chips_custom_emoji_and_unreact() {
    let port = 12820 + (std::process::id() % 20) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let other = Keys::generate();
    let other2 = Keys::generate();
    let author = Keys::generate();
    let note = EventBuilder::new(Kind::TextNote, "たべもの").finalize(&author).unwrap();
    // two different custom emoji with the same shortcode, and a ❤
    let rx = |k: &Keys, content: &str, emoji: Option<&str>| {
        let mut b = EventBuilder::new(Kind::Reaction, content).tag(Tag::parse(["e", note.id.to_hex().as_str()]).unwrap()).tag(Tag::parse(["p", author.public_key().to_hex().as_str()]).unwrap());
        if let Some(u) = emoji {
            b = b.tag(Tag::parse(["emoji", content.trim_matches(':'), u]).unwrap());
        }
        b.finalize(k).unwrap()
    };
    let send = |ev: &Event| {
        let mut c = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        { use std::io::Write; c.stdin.take().unwrap().write_all(ev.as_json().as_bytes()).unwrap(); }
        c.wait().unwrap();
    };
    send(&note);
    send(&rx(&other, ":sushi:", Some("https://a.example/sushi.png")));
    send(&rx(&other2, ":sushi:", Some("https://b.example/other-sushi.png")));
    send(&rx(&other, "+", None));
    let dir = std::env::temp_dir().join(format!("nosnya-rxchip-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    e.open_feed("global".into());
    let chips = |e: &Engine| e.feed("global".into(), 50, None).into_iter().find(|r| r.id == note.id.to_hex()).map(|r| r.reactions).unwrap_or_default();
    for _ in 0..40 {
        if chips(&e).len() == 3 { break; }
        std::thread::sleep(Duration::from_millis(250));
    }
    let c = chips(&e);
    // same shortcode, different image: two chips
    assert_eq!(c.len(), 3, "{:?}", c.iter().map(|r| (r.content.clone(), r.url.clone(), r.count)).collect::<Vec<_>>());
    let sushi_a = c.iter().find(|r| r.url.as_deref() == Some("https://a.example/sushi.png")).unwrap().clone();
    // tapping someone's custom emoji chip sends the same emoji (same image)
    e.react_with(note.id.to_hex(), author.public_key().to_hex(), sushi_a.content.clone(), sushi_a.url.clone()).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let c = chips(&e);
    let a = c.iter().find(|r| r.url.as_deref() == Some("https://a.example/sushi.png")).unwrap();
    assert_eq!((a.count, a.mine), (2, true));
    let b = c.iter().find(|r| r.url.as_deref() == Some("https://b.example/other-sushi.png")).unwrap();
    assert_eq!((b.count, b.mine), (1, false), "the other image is not mine");
    // the relay got the emoji tag with that image
    let q = Command::new(nak()).args(["req", "-k", "7", "-a", &me.public_key().to_hex(), &url]).output().unwrap();
    assert!(String::from_utf8_lossy(&q.stdout).contains("[\"emoji\",\"sushi\",\"https://a.example/sushi.png\"]"));
    // tapping my chip again takes it back
    assert_eq!(e.unreact(note.id.to_hex(), sushi_a.content.clone(), sushi_a.url.clone()).unwrap(), 1);
    std::thread::sleep(Duration::from_millis(400));
    let c = chips(&e);
    let a = c.iter().find(|r| r.url.as_deref() == Some("https://a.example/sushi.png")).unwrap();
    assert_eq!((a.count, a.mine), (1, false));
    // who reacted: the taken-back one is gone too
    let g = e.note_reactors(note.id.to_hex());
    assert!(g.iter().all(|g| g.people.iter().all(|p| p.pubkey != me.public_key().to_hex())));
}

/// Our own note must show up in the home feed right after posting, and the feed
/// version must change so the app redraws (nostrdb ingests asynchronously).
#[test]
#[ignore]
fn own_post_shows_at_once() {
    let port = 12860 + (std::process::id() % 20) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let dir = std::env::temp_dir().join(format!("nosnya-own-{}", std::process::id()));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(vec![url.clone()]);
    e.configure_cluster(false);
    e.clone().start();
    e.login(me.secret_key().to_bech32().unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let v0 = e.feed_version("home".into());
    e.post_note("いま投稿した".into(), None).unwrap();
    // right after the call returns
    let now = e.feed("home".into(), 50, None).iter().any(|r| r.content == "いま投稿した");
    let v1 = e.feed_version("home".into());
    println!("visible at once: {now}, version changed at once: {}", v0 != v1);
    let mut later = false;
    let mut ms = 0;
    while ms < 3000 {
        if e.feed("home".into(), 50, None).iter().any(|r| r.content == "いま投稿した") { later = true; break; }
        std::thread::sleep(Duration::from_millis(10));
        ms += 10;
    }
    println!("visible after {ms} ms: {later}");
    assert!(now, "own note must be in the feed when post_note returns");
    assert_ne!(v0, v1, "feed version must change when post_note returns");
}

#[test]
#[ignore]
fn broadcast_preserves_original_on_two_relays() {
    let port = 13100 + (std::process::id() % 40) as u16;
    let urls = [format!("ws://localhost:{port}/"), format!("ws://localhost:{}/", port + 50)];
    let _relays = [port, port + 50].map(|p| Relay(Command::new(nak()).args(["serve", "--port", &p.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()));
    std::thread::sleep(Duration::from_secs(1));
    let n = EventBuilder::new(Kind::TextNote, "署名を変えずに転送").finalize(&Keys::generate()).unwrap();
    let mut c = Command::new(nak()).args(["event", &urls[0]]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    use std::io::Write;
    c.stdin.take().unwrap().write_all(n.as_json().as_bytes()).unwrap();
    assert!(c.wait().unwrap().success());
    let dir = std::env::temp_dir().join(format!("nosnya-two-{}", n.id));
    let e = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    e.set_fallback_relays(urls.to_vec());
    e.configure_cluster(false);
    e.clone().start();
    e.generate_key().unwrap();
    e.open_feed("global".into());
    for _ in 0..50 {
        if e.can_broadcast(n.id.to_hex()) { break; }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(e.broadcast_post(n.id.to_hex()).unwrap(), 2);
    std::thread::sleep(Duration::from_millis(500));
    let got = Command::new(nak()).args(["req", "-i", &n.id.to_hex(), &urls[1]]).output().unwrap();
    let forwarded = Event::from_json(&got.stdout).unwrap();
    forwarded.verify().unwrap();
    assert_eq!(forwarded.as_json(), n.as_json());
}

/// No fallback to public tags or a blank replacement on decryption failure,
/// no writes as the wrong account and no migration of an unconfirmed revision.
#[test]
#[ignore]
fn private_mute_failure_keeps_original() {
    let port = 13650 + (std::process::id() % 40) as u16;
    let _relay = Relay(Command::new(nak()).args(["serve", "--port", &port.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    std::thread::sleep(Duration::from_secs(1));
    let url = format!("ws://localhost:{port}/");
    let me = Keys::generate();
    let other = Keys::generate();
    let dir = std::env::temp_dir().join(format!("nosnya-mute-failure-{}", me.public_key()));
    let engine = Engine::new(dir.to_string_lossy().into_owned()).unwrap();
    engine.set_fallback_relays(vec![url.clone()]);
    engine.configure_cluster(false);
    engine.login(me.secret_key().to_bech32().unwrap()).unwrap();
    let session = engine.mute_session();
    assert!(engine.set_muted_word(session, "offline".into(), true).is_err());
    let bad = EventBuilder::new(Kind::MuteList, "broken")
        .tag(Tag::parse(["word", "legacy"]).unwrap())
        .tag(Tag::parse(["p", &other.public_key().to_hex()]).unwrap())
        .finalize(&me).unwrap();
    let mut child = Command::new(nak()).args(["event", &url]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    { use std::io::Write; child.stdin.take().unwrap().write_all(bad.as_json().as_bytes()).unwrap(); }
    assert!(child.wait().unwrap().success());
    engine.clone().start();
    for _ in 0..100 {
        if engine.public_mute_revision().is_some() { break; }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(engine.public_mute_revision(), Some(bad.id.to_hex()));
    assert!(!engine.private_mutes_readable());
    assert!(engine.is_muted(other.public_key().to_hex()));
    let error = engine.migrate_mutes(session, bad.id.to_hex()).unwrap_err();
    assert!(error.to_string().contains("復号"), "{error}");
    assert!(engine.set_muted_word(session, "extra".into(), true).is_err());
    engine.login(other.secret_key().to_bech32().unwrap()).unwrap();
    assert!(!engine.is_muted(other.public_key().to_hex()));
    assert!(engine.set_muted_word(session, "other".into(), true).is_err());
    engine.login_readonly(me.public_key().to_hex()).unwrap();
    assert!(engine.set_muted_word(engine.mute_session(), "readonly".into(), true).is_err());
    std::thread::sleep(Duration::from_millis(300));
    let q = Command::new(nak()).args(["req", "-k", "10000", &url]).output().unwrap();
    let events: Vec<Event> = String::from_utf8_lossy(&q.stdout).lines().map(|l| Event::from_json(l).unwrap()).collect();
    assert_eq!(events, vec![bad]);
}
