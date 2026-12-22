// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The same flow as `tests_playing.rs`, but the report goes through the real `tv.tuner` `note` call: a
//! `witty-host` runs this module as its child process (this test binary, started with the test named
//! `child`), and the test calls the feature as the server would. The host checks each request and answer
//! against `features/tv.tuner.json` (400 `WM3002` for a request that does not fit, 502 `WM3006` for an answer
//! that does not), and the handler gets a real `Cx`. The guard that decides what a stream shows is the
//! host's; the test stands in for it with wittytuner-core's guard over the bytes.
//!
//! `open` is not called here: the host's way out to the network never reaches 127.0.0.1, so a fake stream
//! on this machine can't be opened through it (`tests_playing.rs` opens and plays through the manager).

use crate::{
    manager::Manager,
    store::Store,
    tests::Fake,
    tests_playing::{guard_over, ts_packets},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use witty::Problem;
use witty_host::{Options, WittyHost, people};

/// Not a test: the module, run as the host's child. Without the variable it does nothing.
#[tokio::test]
async fn child() {
    if std::env::var(witty::env::PROCESS).is_err() {
        return;
    }
    wittytuner_core::tls::install();
    let _ = crate::module().run().await;
}

/// A host with this module as its child, over a data folder that already has a playlist tuner with two
/// channels, which no licence line says anything about.
async fn start() -> (tempfile::TempDir, WittyHost) {
    let keep = tempfile::tempdir().unwrap();
    // Files are read from the module's own folder.
    std::fs::create_dir_all(keep.path().join("data/files")).unwrap();
    let playlist = keep.path().join("data/files/list.m3u");
    std::fs::write(
        &playlist,
        "#EXTM3U\n#EXTINF:-1 tvg-chno=\"1\",Long\nhttp://192.0.2.10/ok.ts\n#EXTINF:-1 tvg-chno=\"2\",Sneaky\nhttp://192.0.2.10/scrambled.ts\n",
    )
    .unwrap();
    {
        let store = Store::open(Some(keep.path().join("data"))).unwrap();
        let m = Manager::new(store, Arc::new(Fake::default()), false);
        let options = BTreeMap::from([("playlist".to_string(), playlist.to_string_lossy().into_owned())]);
        m.create("iptv", "Playlist", options, true, 0).await.unwrap();
        m.store.flush().unwrap();
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let checked = witty_manifest::check(&root, None);
    // A warning or an error means a server may refuse a part of the module; a note does not.
    let wrong: String = checked.found.iter().filter(|f| f.severity.to_string() != "info").map(ToString::to_string).collect();
    assert!(wrong.is_empty(), "{wrong}");
    let manifest =
        checked.manifest.unwrap_or_else(|| panic!("the manifest: {}", checked.found.iter().map(ToString::to_string).collect::<String>()));
    let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let child: Vec<String> = [&exe, "--exact", "tests_host::child", "--nocapture"].map(Into::into).into();
    let mut o = Options::new(&root, manifest, checked.routes, BTreeMap::from([("main".to_owned(), child)]));
    o.keep = Some(keep.path().to_owned());
    (keep, WittyHost::start(o).unwrap())
}

/// What a refused call came to: its status and code.
fn refused<T: std::fmt::Debug>(r: Result<T, Problem>) -> (u16, String) {
    let p = r.expect_err("it should have been refused");
    (p.status, p.code)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hosts_note_through_the_contract_marks_a_played_channel() {
    let (_keep, h) = start().await;
    let alex = people()[0].clone();
    let c = h.client(Some(&alex));
    let call = |name: &'static str, body: Value| {
        let c = c.clone();
        async move { c.call_feature("tv.tuner", name, &body).await }
    };
    let security = |list: &Value, name: &str| -> (i64, String) {
        let one = list["channels"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("no channel {name}"));
        (one["id"].as_i64().unwrap(), one["security"].as_str().unwrap().to_owned())
    };

    // A playlist with no licence lines doesn't say. (The answer is checked against the contract too.)
    let before = call("channels", json!({})).await.unwrap();
    let ((long, was), (sneaky, also)) = (security(&before, "Long"), security(&before, "Sneaky"));
    assert_eq!((was.as_str(), also.as_str()), ("unknown", "unknown"));

    // What does not fit the contract is refused before the module sees it, and changes nothing.
    for bad in [
        json!({"clear": true}),
        json!({"channel": "one", "clear": true}),
        json!({"channel": long, "clear": "yes"}),
        json!({"channel": long, "encrypted": 5}),
    ] {
        assert_eq!(refused(call("note", bad).await), (400, "WM3002".into()));
    }
    assert_eq!(security(&call("channels", json!({})).await.unwrap(), "Long").1, "unknown");

    // The host's guard looks at the bytes of a clear stream and is satisfied; the host says so.
    let (well, verified) = guard_over(ts_packets(false)).await;
    assert!(well && verified, "the guard calls the clear stream clear");
    assert_eq!(call("note", json!({"channel": long, "clear": verified})).await.unwrap(), json!({"ok": true}));
    let after = call("channels", json!({})).await.unwrap();
    assert_eq!(security(&after, "Long").1, "clear");
    assert_eq!(security(&after, "Sneaky").1, "unknown", "the other channel is untouched");

    // A scrambled stream is stopped by the guard, and the host says why.
    let (well, _) = guard_over(ts_packets(true)).await;
    assert!(!well, "the guard stops a scrambled stream");
    let said = call("note", json!({"channel": sneaky, "encrypted": "the signal itself is scrambled"})).await.unwrap();
    assert_eq!(said, json!({"ok": true}));
    let last = call("channels", json!({})).await.unwrap();
    assert_eq!((security(&last, "Sneaky").1.as_str(), security(&last, "Long").1.as_str()), ("encrypted", "clear"));
    h.stop().await;
}
