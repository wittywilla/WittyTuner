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
pub(crate) struct Fake {
    pub(crate) ids: Mutex<Vec<GuideId>>,
    pub(crate) puts: Mutex<Vec<(String, u32, bool, String)>>,
    pub(crate) forgotten: Mutex<Vec<String>>,
    /// No module keeps a guide.
    pub(crate) no_guide: Mutex<bool>,
    pub(crate) changed: Mutex<u32>,
    pub(crate) demo: bool,
    /// The owner turning the demo tuner on while the module runs.
    pub(crate) turned_on: std::sync::atomic::AtomicBool,
    /// The server not answering for the settings.
    pub(crate) deaf: std::sync::atomic::AtomicBool,
    pub(crate) tools: Tools,
}

#[async_trait]
impl Host for Fake {
    async fn guide_ids(&self) -> Result<Vec<GuideId>, String> {
        if *self.no_guide.lock().unwrap() {
            return Err("no module provides that feature".into());
        }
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
    async fn channels_changed(&self) {
        *self.changed.lock().unwrap() += 1;
    }
    async fn tools(&self) -> Tools {
        self.tools.clone()
    }
    async fn prefs(&self) -> Option<Prefs> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.deaf.load(Relaxed) {
            return None;
        }
        Some(Prefs { demo: self.demo || self.turned_on.load(Relaxed), ..Default::default() })
    }
}

pub(crate) const PLAYLIST: &str = "#EXTM3U\n\
#EXTINF:-1 tvg-id=\"one.example\" tvg-chno=\"1\" tvg-name=\"Channel One\" group-title=\"News\",Channel One\nhttp://192.0.2.10/one.ts\n\
#EXTINF:-1 tvg-chno=\"2\" tvg-name=\"Channel Two HD\" group-title=\"News\",Channel Two HD\nhttp://192.0.2.10/two.ts\n\
#EXTINF:-1 tvg-chno=\"3\",Channel Three\nhttp://192.0.2.10/three.ts\n";

pub(crate) struct Rig {
    pub(crate) m: Arc<Manager>,
    pub(crate) host: Arc<Fake>,
    pub(crate) dir: tempfile::TempDir,
}

pub(crate) fn rig_with(host: Fake) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(host);
    let store = Store::open(Some(dir.path().join("data"))).unwrap();
    let m = Manager::new(store, host.clone(), false);
    m.allow_folders([dir.path().to_owned()]);
    Rig { m, host, dir }
}

pub(crate) fn rig() -> Rig {
    rig_with(Fake::default())
}

impl Rig {
    pub(crate) fn file(&self, name: &str, text: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p.to_string_lossy().into_owned()
    }

    /// Sets what a check found for one channel, as the health workers would.
    fn store_health(&self, channel: i64, health: &str) {
        self.m.store.change(|_, ch, _| {
            for c in ch.values_mut().flatten().filter(|c| c.id == channel) {
                c.health = health.into();
            }
        });
    }

    pub(crate) async fn tuner(&self) -> i64 {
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
    let errs: Vec<String> = validator.iter_errors(v).map(|e| format!("{} at {}", e, e.instance_path())).collect();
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
    // The host's guide ids changed under the module here, so what it remembered of them goes, as after a fetch.
    r.m.drop_cache();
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
async fn with_no_tuner_there_is_nothing_but_ways_to_add_one() {
    let r = rig();
    for s in [sources::OVERVIEW, sources::TUNERS, sources::GUIDES, sources::REVIEW, sources::SETUP_TUNERS] {
        assert!(rows_of(&r, s, &req(&[])).await.is_empty(), "{s}");
    }
    assert!(!rows_of(&r, sources::DRIVERS, &req(&[])).await.is_empty());
    // Those sections are left out altogether, not shown with words about being empty.
    let screens: Value = serde_json::from_str(include_str!("../../../screens.json")).unwrap();
    let page = screens["pages"].as_array().unwrap().iter().find(|p| p["id"] == "wittytuner").unwrap();
    for id in ["overview", "tuners", "guides", "review"] {
        let s = page["sections"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap();
        assert_eq!(s["props"]["empty"], "hide", "{id}");
    }
}

#[tokio::test]
async fn turning_the_demo_tuner_on_counts_at_once() {
    use std::sync::atomic::Ordering::Relaxed;
    let r = rig();
    // A page was drawn before the setting changed.
    assert!(r.m.drivers().await.iter().any(|d| d.id == "demo" && !d.available));
    assert!(r.m.found().await.iter().all(|f| f.driver != "demo"));
    r.host.turned_on.store(true, Relaxed);
    assert!(r.m.found().await.iter().any(|f| f.driver == "demo"));
    let t = r.m.create("demo", "Demo", BTreeMap::new(), true, 0).await.unwrap();
    assert_eq!(t.last_error, "");
    assert!(t.channels > 0);
    // Saving its settings lets go of the device and takes it up again.
    r.m.update(t.id, Some("Demo 2"), None, None, None).await.unwrap();
    r.m.refresh(t.id).await.unwrap();
    assert_eq!(r.m.tuner(t.id).unwrap().last_error, "");
    // A server that doesn't answer is not taken to have turned it off.
    r.host.deaf.store(true, Relaxed);
    assert!(r.m.drivers().await.iter().any(|d| d.id == "demo" && d.available));
    r.m.close().await;
}

#[tokio::test]
async fn the_usual_kinds_of_tuner_come_first() {
    let r = rig();
    let rows = rows_of(&r, sources::DRIVERS, &req(&[])).await;
    assert_eq!(
        rows.iter().take(3).map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["driver-network", "driver-iptv", "driver-xtream"]
    );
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
    // Every command is a uiCommand: no `call`, no route, and a handler registered under its name.
    for c in &cmds {
        assert!(c.get("call").is_none() && c.get("path").is_none() && c.get("method").is_none(), "{c}");
        let name = c["op"].as_str().unwrap().strip_prefix("wittytuner:").expect("the module's prefix");
        assert!(crate::commands::NAMES.contains(&name), "{name}");
    }
    assert_eq!(cmds.len(), crate::commands::NAMES.len());
    for op in [
        sources::CMD_ADD_FOUND,
        sources::CMD_ADD_CAPTURE,
        sources::CMD_ADD,
        sources::CMD_UPDATE,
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

/// The form that changes a tuner starts at what is set, says of a password only that there is one, and hides what
/// a dish connection doesn't need.
#[test]
fn a_tuners_form_shows_what_is_set() {
    use wittytuner_core::{Driver, drivers};
    let env = wittytuner_core::Env::default();
    let of = |id: &str| -> Driver { drivers(&env).into_iter().find(|d| d.id == id).unwrap() };
    let form = |id: &str, now: &[(&str, &str)]| {
        let now = now.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        serde_json::to_value(sources::form(&of(id), "Dish", &now)).unwrap()
    };
    let control =
        |rows: &Value, key: &str| rows.as_array().unwrap().iter().find(|r| r["id"] == format!("f-{key}")).unwrap()["control"].clone();
    let rows = form("dvb", &[("dishSwitch", "switch4"), ("dishInputs", "1 19.2E\n2 13E")]);
    assert_eq!(rows[0]["route"], "/page/wittytuner-dish");
    let c = control(&rows, "dishSwitch");
    assert_eq!(c["value"], "switch4");
    assert_eq!(c["options"][2], json!({"value": "switch4", "label": "Switch with up to 4 inputs (DiSEqC 1.0)"}));
    let c = control(&rows, "dishInputs");
    assert_eq!((&c["value"], &c["multiline"]), (&json!("1 19.2E\n2 13E"), &json!(true)));
    assert_eq!(c["showIf"], json!({"name": "options.dishSwitch", "equals": "none", "not": true}));
    assert_eq!(control(&form("dvb", &[]), "dishSwitch")["value"], "none");
    let rows = form("xtream", &[("password", MASKED)]);
    let c = control(&rows, "password");
    assert_eq!((&c["type"], &c["hasValue"]), (&json!("secret"), &json!(true)));
    assert!(!rows.to_string().contains(MASKED));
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

const MIXED: &str = "#EXTM3U\n\
#EXTINF:-1 tvg-chno=\"1\" tvg-country=\"US\" tvg-language=\"en\" group-title=\"News\",Alpha News\nhttp://192.0.2.20/a.ts\n\
#EXTINF:-1 tvg-chno=\"2\" tvg-country=\"US\" tvg-language=\"es\" group-title=\"News\",Beta Noticias\nhttp://192.0.2.20/b.ts\n\
#EXTINF:-1 tvg-chno=\"3\" tvg-country=\"DE\" tvg-language=\"de\" group-title=\"Sport\",Gamma Sport\nhttp://192.0.2.20/c.ts\n\
#EXTINF:-1 tvg-chno=\"4\" group-title=\"Sport\",Delta Sport\nhttp://192.0.2.20/d.ts\n";

async fn mixed(r: &Rig) -> i64 {
    let p = r.file("mixed.m3u", MIXED);
    r.m.create("iptv", "Mixed", BTreeMap::from([("playlist".to_string(), p)]), true, 0).await.unwrap().id
}

fn req(params: &[(&str, Value)]) -> witty::module::SourceRequest {
    witty::module::SourceRequest { params: params.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect(), ..Default::default() }
}

async fn rows_of(r: &Rig, source: &str, rq: &witty::module::SourceRequest) -> Vec<Value> {
    rows_of2(&r.m, source, rq).await
}

async fn rows_of2(m: &Manager, source: &str, rq: &witty::module::SourceRequest) -> Vec<Value> {
    m.rows(source, rq).await.into_iter().map(|r| json!(r)).collect()
}

fn titles(rows: &[Value]) -> Vec<String> {
    rows.iter().map(|r| r["title"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn a_filter_reads_back_what_it_wrote() {
    use crate::admin::Filter;
    let f = Filter { group: "Sport & Music".into(), country: "US".into(), language: String::new() };
    assert_eq!(Filter::parse(&f.encode()), f);
    assert_eq!(f.encode(), "group=Sport%20%26%20Music&country=US");
    assert!(Filter::parse("").is_empty() && Filter::parse("nonsense&=&x=1").is_empty());
    assert_eq!(Filter::parse("group=%E2%82%AC").group, "\u{20ac}");
    assert_eq!(Filter::parse("group=100%").group, "100%", "a stray percent is kept, never a panic");
}

#[tokio::test]
async fn channels_are_filtered_by_group_country_and_language_on_the_server() {
    let r = rig();
    let id = mixed(&r).await;
    let ask = |extra: &[(&str, Value)]| {
        let mut p = vec![("tuner", json!(id))];
        p.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
        let rq = req(&p);
        let m = r.m.clone();
        async move { titles(&rows_of2(&m, sources::CHANNELS, &rq).await) }
    };
    assert_eq!(ask(&[]).await.len(), 4);
    assert_eq!(ask(&[("group", json!("news"))]).await.len(), 2, "case is not told apart");
    assert_eq!(ask(&[("country", json!("US"))]).await.len(), 2);
    assert_eq!(ask(&[("language", json!("de"))]).await, ["3 Gamma Sport"]);
    assert_eq!(ask(&[("group", json!("News")), ("language", json!("es"))]).await, ["2 Beta Noticias"]);
    assert_eq!(ask(&[("filter", json!("group=Sport&country=DE"))]).await, ["3 Gamma Sport"]);
    assert_eq!(ask(&[("group", json!("Sport")), ("q", json!("delta"))]).await, ["4 Delta Sport"], "beside the name search");
    assert!(ask(&[("group", json!("News")), ("country", json!("DE"))]).await.is_empty());
}

#[tokio::test]
async fn filter_rows_offer_only_what_the_channels_have_and_lead_back_to_the_tuner() {
    let r = rig();
    let id = mixed(&r).await;
    let rows = rows_of(&r, sources::FILTERS, &req(&[("tuner", json!(id))])).await;
    assert_eq!(titles(&rows), ["Group", "Country", "Language"]);
    assert_eq!(rows[0]["subtitle"], "2 choices");
    assert!(rows[0]["route"].as_str().unwrap().starts_with("/page/wittytuner-filter?item="));
    // The group choices count what the other filters let through, and lead to the tuner page narrowed.
    let g = rows_of(&r, sources::FACET, &req(&[("tuner", json!(id)), ("facet", json!("Group")), ("filter", json!("country=US"))])).await;
    assert_eq!(titles(&g), ["Any group", "News"], "Sport has no US channel, so it isn't offered");
    assert_eq!(g[1]["subtitle"], "2 channels");
    let route = g[1]["route"].as_str().unwrap();
    assert!(route.starts_with("/page/wittytuner-tuner?item=") && route.contains("&of=group%3DNews%26country%3DUS"), "{route}");
    // Chosen is marked, and clearing the filter is offered.
    let g = rows_of(&r, sources::FACET, &req(&[("tuner", json!(id)), ("facet", json!("group")), ("filter", json!("group=News"))])).await;
    assert_eq!(g[0]["trailing"], Value::Null);
    assert_eq!(g[1]["trailing"], "Chosen");
    let rows = rows_of(&r, sources::FILTERS, &req(&[("tuner", json!(id)), ("filter", json!("group=News"))])).await;
    assert_eq!(rows[0]["trailing"], "News");
    assert_eq!(rows.last().unwrap()["title"], "Show every channel again");
    assert_eq!(rows.last().unwrap()["subtitle"], "2 of 4 match now");
    // Nothing to choose from: no filters at all. A facet that isn't one gives nothing.
    let none = r.tuner().await;
    let rows = rows_of(&r, sources::FILTERS, &req(&[("tuner", json!(none))])).await;
    assert_eq!(titles(&rows), ["Group"]);
    assert!(rows_of(&r, sources::FACET, &req(&[("tuner", json!(id)), ("facet", json!("nonsense"))])).await.is_empty());
}

#[tokio::test]
async fn the_overview_counts_tuners_channels_health_and_the_guide() {
    let r = rig();
    assert_eq!(r.m.overview().await, crate::admin::Overview::default());
    let id = mixed(&r).await;
    let rows = r.m.channel_rows(id).unwrap();
    r.m.set_enabled(&[rows[3].view.id], false);
    r.store_health(rows[0].view.id, "ok");
    r.store_health(rows[1].view.id, "failing");
    let o = r.m.overview().await;
    assert_eq!((o.tuners, o.tuners_on, o.tuners_failing), (1, 1, 0));
    assert_eq!((o.channels, o.shown), (4, 3));
    assert_eq!((o.healthy, o.failing, o.unchecked), (1, 1, 1));
    assert_eq!((o.guide_sources, o.matched), (0, 0));
    let rows = rows_of(&r, sources::OVERVIEW, &req(&[])).await;
    assert_eq!(titles(&rows), ["1 tuner or playlist", "4 channels", "1 working, 1 failing", "0 guide sources"]);
    assert_eq!(rows[1]["subtitle"], "3 shown, 1 hidden, 0 encrypted (can't be played here)");
    assert_eq!(rows[2]["trailing"], "Failing");
    assert_eq!(rows[3]["subtitle"], "No guide source yet");
}

#[tokio::test]
async fn a_search_never_offers_a_capture_device_and_the_kinds_are_behind_one_step() {
    let r = rig();
    let found = r.m.discover().await;
    assert!(found.iter().all(|f| !wittytuner_core::CAPTURE_DRIVERS.contains(&f.driver.as_str())));
    let rows = rows_of(&r, sources::DRIVERS, &req(&[])).await;
    assert!(rows.iter().all(|x| !wittytuner_core::CAPTURE_DRIVERS.iter().any(|d| x["id"] == format!("driver-{d}"))));
    // The kinds a flow of the setup lists open the setup's own step, or the capture step.
    let rows = rows_of(&r, sources::DRIVERS, &req(&[("flow", json!("setup"))])).await;
    assert!(rows.iter().all(|x| {
        let to = x["route"].as_str().unwrap();
        to.starts_with("/page/wittytuner-setup-details?item=") || to == "/page/wittytuner-capture?item=setup"
    }));
}

#[tokio::test]
async fn the_setup_wizard_steps_from_the_kind_to_the_end() {
    // Finish marks the step done and Skip puts it off, both for this module's own step.
    let screens: Value = serde_json::from_str(include_str!("../../../screens.json")).unwrap();
    let button = |page: &str, id: &str| {
        let pages = screens["pages"].as_array().unwrap();
        let page = pages.iter().find(|p| p["id"] == page).unwrap();
        page["sections"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap()["props"].clone()
    };
    for (page, id, op) in [("wittytuner-setup", "skip", "setup.skip"), ("wittytuner-setup-done", "finish", "setup.done")] {
        let props = button(page, id);
        assert_eq!((&props["op"], &props["params"]), (&json!(op), &json!({"module": "wittytuner", "step": "tv"})), "{id}");
    }
    let r = rig();
    let id = r.tuner().await;
    let t = req(&[("tuner", json!(id))]);
    // Step 1 offers the tuner added so far and leads on to the channels.
    let mine = rows_of(&r, sources::SETUP_TUNERS, &req(&[])).await;
    assert_eq!(mine.len(), 1);
    assert!(mine[0]["route"].as_str().unwrap().starts_with("/page/wittytuner-setup-channels?item="));
    // Step 3: counts, then show or hide all as a command on the tuner.
    let rows = rows_of(&r, sources::SETUP_CHANNELS, &t).await;
    assert_eq!(rows[0]["subtitle"], "3 shown, 0 hidden, 0 encrypted (can't be played here)");
    let all: Vec<&Value> = rows.iter().filter(|x| x["action"]["op"] == sources::CMD_SHOW_ALL).collect();
    assert_eq!(all.len(), 2);
    assert_eq!(all[1]["action"]["params"]["enabled"], false);
    assert!(all[1]["action"]["confirm"].as_str().is_some(), "hiding everything asks first");
    // Step 4: nothing tried yet, then what the try found, whichever way it went.
    let rows = rows_of(&r, sources::SETUP_TRY, &t).await;
    assert!(rows.iter().any(|x| x["action"]["op"] == sources::CMD_TEST) && rows.iter().all(|x| x["id"] != "result"));
    crate::manager::lock(&r.m.tries).insert(
        id,
        crate::check::TestResult {
            ok: true,
            channel: Some(crate::check::TestChannel { id: 1, number: "1".into(), name: "Channel One".into() }),
            seconds: 1.5,
            video: "H.264, 1920x1080".into(),
            audio: "AAC, 2 channels".into(),
            clear: true,
            ..Default::default()
        },
    );
    let rows = rows_of(&r, sources::SETUP_TRY, &t).await;
    let res = rows.iter().find(|x| x["id"] == "result").unwrap();
    assert_eq!(res["title"], "It played: 1 Channel One");
    assert_eq!(res["subtitle"], "H.264, 1920x1080, AAC, 2 channels, first of the stream after 1.5 seconds, not encrypted");
    crate::manager::lock(&r.m.tries).insert(
        id,
        crate::check::TestResult {
            problem: Some(crate::check::Problem {
                kind: "encrypted".into(),
                message: "Encrypted".into(),
                hint: "Find a clear one".into(),
                help_url: "/page/wittytuner-encrypted".into(),
            }),
            ..Default::default()
        },
    );
    let rows = rows_of(&r, sources::SETUP_TRY, &t).await;
    let res = rows.iter().find(|x| x["id"] == "result").unwrap();
    assert_eq!(
        (res["title"].as_str(), res["subtitle"].as_str(), res["route"].as_str()),
        (Some("Encrypted"), Some("Find a clear one"), Some("/page/wittytuner-encrypted"))
    );
    // Every step has a Next to the following page and a Back to the one before.
    let route = |step: &str, id_: &str| {
        let m = r.m.clone();
        let rq = req(&[("tuner", json!(id)), ("step", json!(step))]);
        let id_ = id_.to_owned();
        async move {
            rows_of2(&m, sources::SETUP_NAV, &rq)
                .await
                .into_iter()
                .find(|x| x["id"] == id_.as_str())
                .map(|x| x["route"].as_str().unwrap().to_owned())
        }
    };
    let go = |p: &str| format!("/page/{p}?item={id}&name=Playlist");
    assert_eq!(route("channels", "next").await, Some(go("wittytuner-setup-try")));
    assert_eq!(route("channels", "back").await.as_deref(), Some("/page/wittytuner-setup"));
    assert_eq!(route("try", "next").await, Some(go("wittytuner-setup-guide")));
    assert_eq!(route("try", "back").await, Some(go("wittytuner-setup-channels")));
    assert_eq!(route("guide", "next").await, Some(go("wittytuner-setup-done")));
    assert_eq!(route("done", "next").await, None);
    assert_eq!(route("done", "watch").await.as_deref(), Some("/tv"), "the last step ends at the guide");
    assert_eq!(route("guide", "watch").await, None);
    assert_eq!(route("done", "back").await, Some(go("wittytuner-setup-guide")));
    // The guide step's form.
    let rows = rows_of(&r, sources::GUIDE_FORM, &req(&[])).await;
    assert_eq!(rows.iter().map(|x| x["control"]["name"].as_str().unwrap()).collect::<Vec<_>>(), ["name", "place"]);
}

/// Without WittyTV there is no guide to go to, and the last step says nothing of one.
#[tokio::test]
async fn the_last_step_names_no_guide_without_wittytv() {
    let r = rig();
    *r.host.no_guide.lock().unwrap() = true;
    let id = r.tuner().await;
    let rows = rows_of(&r, sources::SETUP_NAV, &req(&[("tuner", json!(id)), ("step", json!("done"))])).await;
    assert_eq!(rows.iter().map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(), ["back"]);
}

/// The icons the SDUI 9 catalogue has (schemas/sdui/9/catalogue/icons.json).
#[rustfmt::skip]
const ICONS: &[&str] = &[
    "album", "artist", "audiobook", "book", "calendar", "chart", "check", "clock", "close", "collection", "comic", "devices", "disc", "download",
    "expand", "filter", "fire", "folder", "game", "globe", "grid", "guide", "heart", "history", "home", "info", "kids", "library",
    "list", "live", "mic", "more", "movie", "music", "photo", "play", "plug", "plus", "podcast", "radio", "record", "search",
    "settings", "share", "show", "shuffle", "sort", "sparkles", "star", "tv", "user", "users", "video", "warning",
];

#[tokio::test]
async fn the_pages_sources_commands_and_routes_agree_and_every_icon_exists() {
    let r = rig();
    let id = mixed(&r).await;
    let screens: Value = serde_json::from_str(include_str!("../../../screens.json")).unwrap();
    let pages: Vec<&str> = screens["pages"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    let declared: Vec<&str> = screens["sources"].as_array().unwrap().iter().map(|s| s["type"].as_str().unwrap()).collect();
    let ops: Vec<&str> = screens["commands"].as_array().unwrap().iter().map(|c| c["op"].as_str().unwrap()).collect();
    // Every source a page uses is declared, and its params are ones the source declares.
    fn walk<'a>(sections: &'a [Value], out: &mut Vec<&'a Value>) {
        for s in sections {
            out.push(s);
            if let Some(c) = s["children"].as_array() {
                walk(c, out);
            }
        }
    }
    let mut seen = Vec::new();
    for p in screens["pages"].as_array().unwrap() {
        let mut all = Vec::new();
        walk(p["sections"].as_array().unwrap(), &mut all);
        for s in all {
            if let Some(op) = s["props"]["op"].as_str() {
                assert!(ops.contains(&op) || ["setup.skip", "setup.done"].contains(&op), "{op} on {}", p["id"]);
            }
            if let Some(to) = s["props"]["to"].as_str() {
                assert!(pages.contains(&to.trim_start_matches("/page/")), "{to}");
            }
            let Some(src) = s["source"].as_object() else { continue };
            let t = src["type"].as_str().unwrap();
            assert!(declared.contains(&t), "{t} is not declared");
            let decl = screens["sources"].as_array().unwrap().iter().find(|d| d["type"] == t).unwrap();
            let names: Vec<&str> =
                decl["params"].as_array().map(|a| a.iter().map(|x| x["name"].as_str().unwrap()).collect()).unwrap_or_default();
            for k in src.keys().filter(|k| *k != "type") {
                assert!(names.contains(&k.as_str()), "{t} has no param {k}");
            }
            seen.push(t.to_owned());
        }
    }
    for d in &declared {
        assert!(seen.iter().any(|s| s == d), "{d} is declared but no page uses it");
    }
    // Every row of every source: an icon from the catalogue, routes to pages, commands that exist.
    let t = req(&[("tuner", json!(id)), ("facet", json!("group")), ("step", json!("channels"))]);
    for s in &declared {
        for row in rows_of(&r, s, &t).await {
            assert!(row.get("id").is_some() && row.get("title").is_some(), "{s}");
            if let Some(i) = row.get("icon").and_then(Value::as_str) {
                assert!(ICONS.contains(&i), "{s} uses the icon {i}");
            }
            if let Some(op) = row.get("action").and_then(|a| a["op"].as_str()) {
                assert!(ops.contains(&op), "{op}");
            }
            if let Some(route) = row.get("route").and_then(Value::as_str) {
                let page = route.trim_start_matches("/page/").split('?').next().unwrap();
                assert!(pages.contains(&page), "{s} routes to {page}");
            }
        }
    }
    // The setup is a chain of pages, each a step of the manifest's setup page.
    let manifest: Value = serde_json::from_str(include_str!("../../../witty.json")).unwrap();
    assert_eq!(manifest["extends"]["setup"][0]["run"]["page"], "wittytuner-setup");
    for p in [
        "wittytuner-setup",
        "wittytuner-setup-details",
        "wittytuner-setup-channels",
        "wittytuner-setup-try",
        "wittytuner-setup-guide",
        "wittytuner-setup-done",
        "wittytuner-filter",
    ] {
        assert!(pages.contains(&p), "{p}");
    }
}

/// `open` hands back only the stream's route under this module, no ticket, never a full address and never the
/// module's place in the host: the route is host-only, so the host reads it with its own say-so. Slots can't be guessed.
#[test]
fn an_open_answer_is_only_a_route_and_slots_cant_be_guessed() {
    let a = crate::stream::slot_id(1);
    let b = crate::stream::slot_id(2);
    assert!(a.starts_with("s1-") && b.starts_with("s2-"), "{a} {b}");
    assert_ne!(a[3..], b[3..], "each slot gets its own random part");
    assert_eq!(a.len(), "s1-".len() + 16);
    let ans = crate::stream::OpenAnswer {
        slot: a.clone(),
        channel: 7,
        route: format!("/stream/{a}"),
        verified: true,
        recheck: false,
        home: true,
    };
    let v = serde_json::to_value(&ans).unwrap();
    valid(&contract(), "open", "response", &v);
    assert!(v.get("ticket").is_none(), "the host reads the route itself: no ticket");
    assert!(v.get("url").is_none() && v.get("path").is_none(), "no full address any more");
    let p = v["route"].as_str().unwrap();
    assert!(p.starts_with("/stream/") && !p.contains('?') && !p.contains("/api/"), "{p}");
    let validator = jsonschema::validator_for(&schema_of(&contract(), "open", "response")).unwrap();
    let with_query = format!("/stream/{a}?token=1");
    for (field, bad) in [
        ("route", json!(format!("/{}", "x".repeat(600)))),
        ("route", json!("stream/s1")),
        ("route", json!(with_query)),
        ("route", json!(format!("/stream/{a}#top"))),
    ] {
        let mut w = v.clone();
        w[field] = bad.clone();
        assert!(!validator.is_valid(&w), "{field} = {bad} is refused");
    }
    let mut w = v.clone();
    w.as_object_mut().unwrap().remove("route");
    assert!(!validator.is_valid(&w), "the route is required");
}

/// Only the host reads the stream: apps and tickets get nothing from it.
#[test]
fn the_stream_route_is_host_only() {
    let api: Value = serde_json::from_str(include_str!("../../../api.json")).unwrap();
    let op = &api["paths"]["/stream/{slot}"]["get"];
    assert_eq!(op["x-witty-auth"], "host");
    assert!(!op.to_string().to_lowercase().contains("ticket"), "no ticket anywhere on the operation");
}

#[test]
fn a_command_answers_with_an_answer_never_nothing() {
    use crate::commands::{errors as answer_of_errors, options as options_of, refresh as answer_of_refresh};
    assert_eq!(serde_json::to_value(answer_of_refresh("")).unwrap(), json!({"refresh": true}));
    assert_eq!(serde_json::to_value(answer_of_refresh("Saved")).unwrap(), json!({"refresh": true, "message": "Saved", "tone": "success"}));
    assert_eq!(serde_json::to_value(answer_of_errors("place", "Not found")).unwrap(), json!({"errors": {"place": "Not found"}}));
    let q = witty::module::CommandRequest {
        params: BTreeMap::from([("options".to_string(), json!({"host": "10.0.0.2"})), ("options.port".to_string(), json!(80))]),
        ..Default::default()
    };
    assert_eq!(options_of(&q), BTreeMap::from([("host".to_string(), "10.0.0.2".to_string()), ("port".to_string(), "80".to_string())]));
}

#[tokio::test]
async fn a_page_cannot_name_a_file_outside_the_allowed_folders() {
    let r = rig();
    let elsewhere = tempfile::tempdir().unwrap();
    let list = elsewhere.path().join("list.m3u");
    std::fs::write(&list, PLAYLIST).unwrap();
    let list = list.to_string_lossy().into_owned();
    let options = BTreeMap::from([("playlist".to_string(), list.clone())]);
    let refused = r.m.create("iptv", "Outside", options, true, 0).await.unwrap_err();
    assert_eq!(refused.words(), Fail::bad(crate::files::REFUSED).words());
    assert!(r.m.add_guide("Outside", &list).is_err());
    assert!(r.m.tuners().is_empty(), "nothing was kept");
    // The module's own folder is one of the allowed ones, by a bare name too.
    std::fs::write(r.dir.path().join("data/files/mine.m3u"), PLAYLIST).unwrap();
    let options = BTreeMap::from([("playlist".to_string(), "mine.m3u".to_string())]);
    assert!(r.m.create("iptv", "Mine", options, true, 0).await.is_ok());
}

#[tokio::test]
async fn an_archive_longer_than_a_day_is_refused_and_a_check_lists_each_channel() {
    let r = rig();
    let list = r.file("archive.m3u", "#EXTM3U\n#EXTINF:-1 catchup=\"shift\" catchup-days=\"5\",Kept\nhttp://192.0.2.10/kept.ts\n");
    let options = BTreeMap::from([("playlist".to_string(), list)]);
    let tuner = r.m.create("iptv", "Archive", options, true, 0).await.unwrap().id;
    let id = r.m.channel_rows(tuner).unwrap()[0].view.id;
    let start = crate::store::now() - 3 * 86400;
    let refused = r.m.open(id, start, start + 2 * 86400, &[]).await.unwrap_err();
    assert_eq!(refused.words(), Fail::NoArchive.words());
    let states = r.m.channel_states(tuner).unwrap();
    assert!(states.len() == 1 && states[0].state == "not started", "{states:?}");
}
