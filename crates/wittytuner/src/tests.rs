// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Tests with fakes only: a fake server (the `Host`), playlists and guides in a temporary folder. Nothing
//! touches a real tuner, a network or a media folder.

use crate::{
    fail::{Fail, public_text},
    host::{GuideId, Host, Prefs, PutAnswer, Tools},
    manager::{MASKED, Manager},
    sources,
    store::Store,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use wittytuner_core::ChannelView;

#[derive(Default)]
struct Fake {
    ids: Mutex<Vec<GuideId>>,
    puts: Mutex<Vec<(String, u32, bool, String)>>,
    forgotten: Mutex<Vec<String>>,
    changed: Mutex<u32>,
    demo: bool,
}

#[async_trait]
impl Host for Fake {
    async fn guide_ids(&self) -> Result<Vec<GuideId>, String> {
        Ok(self.ids.lock().unwrap().clone())
    }
    async fn guide_put(&self, source: &str, part: u32, last: bool, xmltv: &str) -> Result<PutAnswer, String> {
        self.puts.lock().unwrap().push((source.into(), part, last, xmltv.into()));
        Ok(PutAnswer { programmes: if last { 7 } else { 0 }, matched: BTreeMap::new() })
    }
    async fn guide_forget(&self, source: &str) -> Result<(), String> {
        self.forgotten.lock().unwrap().push(source.into());
        Ok(())
    }
    async fn ticket(&self, path: &str, _ttl: i64) -> Result<String, String> {
        Ok(format!("ticket=abc&path={path}"))
    }
    async fn channels_changed(&self) {
        *self.changed.lock().unwrap() += 1;
    }
    async fn tools(&self) -> Tools {
        Tools::default()
    }
    async fn prefs(&self) -> Prefs {
        Prefs { demo: self.demo, ..Prefs::default() }
    }
}

const PLAYLIST: &str = "#EXTM3U\n\
#EXTINF:-1 tvg-id=\"one.example\" tvg-chno=\"1\" tvg-name=\"Channel One\" group-title=\"News\",Channel One\nhttp://192.0.2.10/one.ts\n\
#EXTINF:-1 tvg-chno=\"2\" tvg-name=\"Channel Two HD\" group-title=\"News\",Channel Two HD\nhttp://192.0.2.10/two.ts\n\
#EXTINF:-1 tvg-chno=\"3\",Channel Three\nhttp://192.0.2.10/three.ts\n";

struct Rig {
    m: Arc<Manager>,
    host: Arc<Fake>,
    dir: tempfile::TempDir,
}

fn rig_with(host: Fake) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(host);
    let store = Store::open(Some(dir.path().join("data"))).unwrap();
    let m = Manager::new(store, host.clone(), false);
    Rig { m, host, dir }
}

fn rig() -> Rig {
    rig_with(Fake::default())
}

impl Rig {
    fn file(&self, name: &str, text: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p.to_string_lossy().into_owned()
    }

    async fn tuner(&self) -> i64 {
        let p = self.file("list.m3u", PLAYLIST);
        let o = BTreeMap::from([("playlist".to_string(), p)]);
        self.m.create("iptv", "Playlist", o, true, 0).await.unwrap().id
    }
}

fn contract() -> Value {
    serde_json::from_str(include_str!("../../../features/tv.tuner.json")).unwrap()
}

fn ingest() -> Value {
    serde_json::from_str(include_str!("../../../features/tv.guide.ingest.json")).unwrap()
}

/// The schema of one call's request or answer, with the contract's shared definitions.
fn schema_of(c: &Value, call: &str, which: &str) -> Value {
    let one = c["calls"].as_array().unwrap().iter().find(|x| x["name"] == call).unwrap_or_else(|| panic!("no call {call}"));
    let mut s = one[which].clone();
    if let Some(d) = c.get("$defs") {
        s["$defs"] = d.clone();
    }
    s
}

fn valid(c: &Value, call: &str, which: &str, v: &Value) {
    let validator = jsonschema::validator_for(&schema_of(c, call, which)).unwrap();
    let errs: Vec<String> = validator.iter_errors(v).map(|e| format!("{} at {}", e, e.instance_path)).collect();
    assert!(errs.is_empty(), "{call} {which}: {errs:?}\n{v}");
}

#[tokio::test]
async fn a_tuner_is_added_and_its_channels_answer_the_contract() {
    let r = rig();
    let id = r.tuner().await;
    let all = r.m.all_channels();
    assert_eq!(all.len(), 3);
    let v = json!({ "channels": all });
    valid(&contract(), "channels", "response", &v);
    let c = &v["channels"][0];
    assert_eq!(c["sourceId"], id.to_string(), "the guide keys on the tuner");
    assert_eq!(c["tunerName"], "Playlist");
    assert_eq!(c["driver"], "iptv");
    assert!(c.get("guideShift").is_none(), "left out when 0");
    assert!(*r.host.changed.lock().unwrap() >= 1);
}

#[test]
fn clear_alternatives_answer_the_contract() {
    let mut a = ChannelView {
        id: 1,
        tuner_id: 1,
        tuner_name: "T".into(),
        driver: "network".into(),
        source_id: "1".into(),
        ..ChannelView::default()
    };
    a.security = "encrypted".into();
    a.number = "5.1".into();
    a.name = "A".into();
    a.enabled = true;
    a.clear_alternatives = vec![2, 3];
    let v = json!({ "channels": [a] });
    valid(&contract(), "channels", "response", &v);
    assert_eq!(v["channels"][0]["clearAlternatives"], json!([2, 3]));
    let mut bad = v.clone();
    bad["channels"][0]["clearAlternatives"] = json!([2, 2]);
    let validator = jsonschema::validator_for(&schema_of(&contract(), "channels", "response")).unwrap();
    assert!(!validator.is_valid(&bad), "repeats are refused");
    bad["channels"][0]["clearAlternatives"] = json!([0]);
    assert!(!validator.is_valid(&bad), "ids start at 1");
}

#[tokio::test]
async fn status_and_the_limit() {
    let r = rig();
    let id = r.tuner().await;
    let s = json!({ "sources": r.m.status() });
    valid(&contract(), "status", "response", &s);
    assert_eq!(s["sources"][0]["sourceId"], id.to_string());
    assert_eq!(s["sources"][0]["inUse"], 0);
    assert_eq!(s["sources"][0]["tuners"], 2, "the owner's default when nothing else says");
}

#[tokio::test]
async fn passwords_are_masked_and_a_masked_one_keeps_the_stored() {
    let r = rig();
    let o = BTreeMap::from([
        ("url".to_string(), "http://127.0.0.1:1".to_string()),
        ("username".to_string(), "u".to_string()),
        ("password".to_string(), "hunter2".to_string()),
    ]);
    let t = r.m.create("xtream", "P", o, true, 0).await.unwrap();
    assert!(!serde_json::to_string(&t).unwrap().contains("hunter2"));
    assert_eq!(t.options["password"], MASKED);
    let mut again = t.options.clone();
    again.insert("username".into(), "v".into());
    r.m.update(t.id, Some("Renamed"), Some(again), None, None).await.unwrap();
    let rec = r.m.tuner_rec(t.id).unwrap();
    assert_eq!(rec.options.get("password").map(String::as_str), Some("hunter2"));
    assert_eq!(rec.options.get("username").map(String::as_str), Some("v"));
    assert_eq!(r.m.tuner(t.id).unwrap().name, "Renamed");
}

#[tokio::test]
async fn refused_opens_say_why_without_addresses() {
    let r = rig();
    r.tuner().await;
    let ch = r.m.all_channels()[0].id;
    // Not found.
    assert_eq!(r.m.open(9999, 0, 0, &[]).await.unwrap_err(), Fail::NotFound);
    // The archive: a channel without one.
    assert_eq!(r.m.open(ch, 1, 0, &[]).await.unwrap_err(), Fail::NoArchive);
    // What a stream showed: encrypted is refused at once, as problem code "encrypted".
    r.m.note(ch, "a licence is needed", false);
    let e = r.m.open(ch, 0, 0, &[]).await.unwrap_err();
    assert!(matches!(e, Fail::Encrypted(_)));
    let p = e.problem();
    assert_eq!((p.status, p.code.as_str()), (403, "encrypted"));
    assert!(!p.detail.contains("192.0.2"), "{}", p.detail);
    let view = r.m.all_channels().into_iter().find(|c| c.id == ch).unwrap();
    assert_eq!(view.security, "encrypted");
    // A clear note wins afterwards.
    r.m.note(ch, "", true);
    let view = r.m.all_channels().into_iter().find(|c| c.id == ch).unwrap();
    assert_eq!(view.security, "clear");
    assert_eq!(Fail::Busy.problem().code, "busy");
    assert_eq!(Fail::Unreachable.problem().code, "unreachable");
}

#[test]
fn nothing_public_carries_an_address_or_a_path() {
    for s in [
        "connect to 192.0.2.7:8080 failed",
        "http://example.net/x.m3u8?token=abc failed",
        "no such file /Users/someone/list.m3u",
        "C:\\Users\\someone\\list.m3u missing",
        "[2001:db8::1]:80 refused",
    ] {
        let t = public_text(s);
        for bad in ["192.0.2", "example.net", "/Users", "someone", "token", "2001:db8"] {
            assert!(!t.contains(bad), "{s} -> {t}");
        }
    }
}

#[tokio::test]
async fn a_changed_channel_id_keeps_its_record_and_a_vanished_one_is_kept_hidden() {
    let r = rig();
    let id = r.tuner().await;
    let ch = r.m.all_channels().into_iter().find(|c| c.name == "Channel One").unwrap();
    r.m.set_enabled(&[ch.id], false);
    let mut list = r.m.channel_rows(id).unwrap().iter().map(|_| ()).count();
    assert_eq!(list, 3);
    // The playlist changes the first channel's address and drops the third.
    let p = r.m.tuner_rec(id).unwrap().options["playlist"].clone();
    std::fs::write(
        &p,
        PLAYLIST.replace("one.ts", "one-v2.ts").replace("#EXTINF:-1 tvg-chno=\"3\",Channel Three\nhttp://192.0.2.10/three.ts\n", ""),
    )
    .unwrap();
    r.m.refresh(id).await.unwrap();
    let rows = r.m.channel_rows(id).unwrap();
    list = rows.len();
    assert_eq!(list, 3, "the dropped channel stays for a week");
    let one = rows.iter().find(|c| c.view.name == "Channel One").unwrap();
    assert_eq!(one.view.id, ch.id, "the same record");
    assert!(!one.view.enabled, "what the owner chose stays");
    let three = rows.iter().find(|c| c.view.name == "Channel Three").unwrap();
    assert!(three.missing && !three.view.enabled);
}

#[tokio::test]
async fn data_survives_a_restart_and_goes_with_an_uninstall() {
    let r = rig();
    r.tuner().await;
    r.m.store.flush().unwrap();
    let again = Store::open(Some(r.dir.path().join("data"))).unwrap();
    let m2 = Manager::new(again, r.host.clone(), false);
    assert_eq!(m2.all_channels().len(), 3);
    m2.store.erase().unwrap();
    assert!(!r.dir.path().join("data").join("state.json").exists());
}

#[tokio::test]
async fn deleting_a_tuner_forgets_its_guide() {
    let r = rig();
    let guide = r.file("g.xml", "<tv></tv>");
    let p = r.file("l.m3u", PLAYLIST);
    let o = BTreeMap::from([("playlist".to_string(), p), ("guide".to_string(), "https://guide.invalid/x.xml".to_string())]);
    let t = r.m.create("iptv", "P", o, true, 0).await.unwrap();
    let _ = guide;
    r.m.delete(t.id).await.unwrap();
    assert!(r.m.all_channels().is_empty());
    assert_eq!(*r.host.forgotten.lock().unwrap(), vec![t.id.to_string()]);
}

/// A guide of several megabytes, with characters of more than one byte at every place a cut could fall.
fn big_guide() -> String {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><tv>");
    for i in 0..9000 {
        s.push_str(&format!("<programme channel=\"c{i}\" start=\"20260101000000 +0000\" stop=\"20260101010000 +0000\"><title>Caf\u{e9} \u{65e5}\u{672c} \u{1f4fa} {i}</title></programme>"));
    }
    s.push_str("</tv>");
    s
}

#[tokio::test]
async fn a_guide_goes_in_parts_that_rejoin_to_the_original_and_each_fits() {
    let r = rig();
    let text = big_guide();
    let path = r.file("guide.xml", &text);
    let g = r.m.add_guide("Mine", &path).unwrap();
    let n = r.m.fetch_guide(g.id).await.unwrap();
    assert_eq!(n, 7);
    let puts = r.host.puts.lock().unwrap().clone();
    assert!(puts.len() >= 2, "{}", puts.len());
    assert!(puts.iter().all(|p| p.0 == g.id.to_string() && p.3.chars().count() <= 1_048_576));
    assert!(puts.iter().enumerate().all(|(i, p)| p.1 == i as u32 && p.2 == (i + 1 == puts.len())));
    let joined: String = puts.iter().map(|p| p.3.as_str()).collect();
    assert_eq!(joined, text);
    let put = json!({"source": puts[0].0, "part": puts[0].1, "last": puts[0].2, "xmltv": puts[0].3});
    valid(&ingest(), "put", "request", &put);
}

#[tokio::test]
async fn a_gzipped_guide_is_read_too() {
    use std::io::Write;
    let r = rig();
    let text = big_guide();
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(text.as_bytes()).unwrap();
    let p = r.dir.path().join("guide.xml.gz");
    std::fs::write(&p, e.finish().unwrap()).unwrap();
    let g = r.m.add_guide("Zipped", &p.to_string_lossy()).unwrap();
    r.m.fetch_guide(g.id).await.unwrap();
    let joined: String = r.host.puts.lock().unwrap().iter().map(|p| p.3.as_str()).collect();
    assert_eq!(joined, text);
}

#[tokio::test]
async fn guide_places_are_checked_and_never_shown_in_full() {
    let r = rig();
    assert!(r.m.add_guide("x", "ftp://example.net/g.xml").is_err());
    assert!(r.m.add_guide("x", "/no/such/file.xml").is_err());
    assert_eq!(crate::guide::place_of("https://user:pw@example.net/path?token=1"), "https://example.net");
    assert_eq!(crate::guide::place_of("/home/me/g.xml"), "a file on this server");
}

#[tokio::test]
async fn channels_are_matched_to_the_guide_and_a_manual_match_is_remembered() {
    let r = rig();
    let id = r.tuner().await;
    *r.host.ids.lock().unwrap() = vec![
        GuideId {
            id: "one.example".into(),
            name: "Channel One".into(),
            aliases: String::new(),
            icon: String::new(),
            source: id.to_string(),
            until: "0".into(),
        },
        GuideId {
            id: "two.example".into(),
            name: "Channel Two".into(),
            aliases: "Two\tCH2".into(),
            icon: String::new(),
            source: id.to_string(),
            until: "0".into(),
        },
    ];
    let n = r.m.auto_match().await.unwrap();
    assert!(n >= 1, "{n}");
    let rows = r.m.channel_rows(id).unwrap();
    assert_eq!(rows.iter().find(|c| c.view.name == "Channel One").unwrap().view.epg_id, "one.example");
    let three = rows.iter().find(|c| c.view.name == "Channel Three").unwrap().view.id;
    r.m.set_match(three, "two.example").unwrap();
    r.m.auto_match().await.unwrap();
    let rows = r.m.channel_rows(id).unwrap();
    let t = rows.iter().find(|c| c.view.id == three).unwrap();
    assert_eq!((t.view.epg_id.as_str(), t.epg_how.as_str()), ("two.example", "manual"));
    let review = r.m.review(true, 50).await.unwrap();
    assert_eq!(review.total, 3);
    assert!(!r.m.guide_search("channel").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_source_that_cannot_be_read_says_what_kind_of_problem_it_is() {
    let r = rig();
    let o = BTreeMap::from([("playlist".to_string(), "/no/such/list.m3u".to_string())]);
    let (f, settings) = r.m.check("iptv", "x", &o).await.unwrap_err();
    let p = crate::check::check_problem("iptv", &f, settings);
    assert!(["settings", "unreadable", "unreachable"].contains(&p.kind.as_str()), "{p:?}");
    assert!(!p.message.contains("/no/such"), "{}", p.message);
    let ok = r.m.check("iptv", "x", &BTreeMap::from([("playlist".to_string(), r.file("p.m3u", PLAYLIST))])).await.unwrap();
    assert_eq!(ok.channels, 3);
}

#[tokio::test]
async fn the_demo_tuner_is_off_until_the_owner_allows_it() {
    let r = rig();
    assert!(r.m.drivers().await.iter().any(|d| d.id == "demo" && !d.available));
    let r = rig_with(Fake { demo: true, ..Fake::default() });
    assert!(r.m.drivers().await.iter().any(|d| d.id == "demo" && d.available));
    assert!(r.m.found().await.iter().any(|f| f.driver == "demo"));
}

#[tokio::test]
async fn the_screens_rows_draw_and_every_command_exists() {
    let r = rig();
    let id = r.tuner().await;
    let req = witty::module::SourceRequest { params: BTreeMap::from([("tuner".to_string(), json!(id))]), ..Default::default() };
    for s in [sources::TUNERS, sources::TUNER, sources::CHANNELS, sources::GUIDES, sources::HELP, sources::DRIVERS] {
        let rows = r.m.rows(s, &req).await;
        assert!(!rows.is_empty(), "{s}");
        assert!(rows.iter().all(|x| x.contains_key("id") && x.contains_key("title")), "{s}");
    }
    let screens: Value = serde_json::from_str(include_str!("../../../screens.json")).unwrap();
    let cmds = screens["commands"].as_array().unwrap().clone();
    let ops: Vec<&str> = cmds.iter().map(|c| c["op"].as_str().unwrap()).collect();
    let api: Value = serde_json::from_str(include_str!("../../../api.json")).unwrap();
    let api = serde_json::to_string(&api).unwrap();
    for c in &cmds {
        assert!(api.contains(&format!("\"operationId\":\"{}\"", c["call"].as_str().unwrap())), "{c}");
    }
    for op in [
        sources::CMD_ADD_FOUND,
        sources::CMD_ADD,
        sources::CMD_REMOVE,
        sources::CMD_REFRESH,
        sources::CMD_SCAN,
        sources::CMD_HEALTH,
        sources::CMD_CHANNEL,
        sources::CMD_GUIDE_ADD,
        sources::CMD_GUIDE_REMOVE,
        sources::CMD_GUIDE_REFRESH,
        sources::CMD_AUTOMATCH,
        sources::CMD_MATCH,
    ] {
        assert!(ops.contains(&op), "{op}");
    }
    // Every row action names a command in screens.json.
    for s in [sources::TUNERS, sources::TUNER, sources::CHANNELS, sources::GUIDES] {
        for row in r.m.rows(s, &req).await {
            if let Some(op) = row.get("action").and_then(|a| a["op"].as_str()) {
                assert!(ops.contains(&op), "{op}");
            }
        }
    }
}

#[tokio::test]
async fn duplicates_group_by_name_and_health() {
    let r = rig();
    r.tuner().await;
    let p = r.file("two.m3u", "#EXTM3U\n#EXTINF:-1 tvg-name=\"Channel Two\",Channel Two\nhttp://192.0.2.11/two.ts\n");
    r.m.create("iptv", "Second", BTreeMap::from([("playlist".to_string(), p)]), true, 0).await.unwrap();
    let d = r.m.duplicates();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].channels.len(), 2);
    assert_eq!(d[0].reason, "same name");
}

#[test]
fn the_package_ships_what_the_manifest_names() {
    let m: Value = serde_json::from_str(include_str!("../../../witty.json")).unwrap();
    assert_eq!(m["provides"][0]["name"], "tv.tuner");
    assert_eq!(m["provides"][0]["contract"], "features/tv.tuner.json");
    let c = contract();
    assert_eq!(c["name"], "tv.tuner");
    let calls: Vec<&str> = c["calls"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(calls, ["channels", "open", "release", "recheck", "note", "status"]);
}

#[tokio::test]
async fn a_scan_reports_progress_and_ends() {
    let r = rig();
    let id = r.tuner().await;
    r.m.start_scan(id, "").await.unwrap();
    for _ in 0..100 {
        if !r.m.scan_progress(id).running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let s = r.m.scan_progress(id);
    assert!(!s.running && s.error.is_empty(), "{s:?}");
    assert_eq!(s.percent, 100);
    assert_eq!(r.m.channel_rows(id).unwrap().len(), 3);
}

#[tokio::test]
async fn hiding_and_showing_channels_and_the_doctor() {
    let r = rig();
    let id = r.tuner().await;
    r.m.set_all_enabled(id, false).unwrap();
    assert!(r.m.all_channels().iter().all(|c| !c.enabled));
    let first = r.m.all_channels()[0].id;
    assert_eq!(r.m.set_enabled(&[first], true), 1);
    assert_eq!(r.m.all_channels().iter().filter(|c| c.enabled).count(), 1);
    assert!(r.m.doctor().ok, "nothing has been checked yet");
    // A check that failed every channel is what the doctor reports.
    r.m.health.lock().unwrap().insert(id, crate::health::HealthState { done: 3, total: 3, failing: 3, ..Default::default() });
    let d = r.m.doctor();
    assert!(!d.ok && d.fix.is_some() && !d.detail.unwrap().contains("192.0.2"));
}
