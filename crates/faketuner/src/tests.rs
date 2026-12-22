// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

use super::*;
use bytes::Bytes;
use futures_util::StreamExt;
use std::collections::BTreeMap;
use witty_host::{Options, WittyHost, people};
use wittytuner_core::{
    mpegts::{Guard, is_scrambled},
    scanmux::scan_mux,
};

/// Not a test: the module, run as the host's child. Without the variable it does nothing.
#[tokio::test]
async fn child() {
    if std::env::var(witty::env::PROCESS).is_ok() {
        let _ = module().run().await;
    }
}

fn code(r: Result<Value, Problem>) -> (u16, String) {
    let p = r.expect_err("it should have been refused");
    (p.status, p.code)
}

fn served(scrambled: bool) -> wittytuner_core::ByteStream {
    Box::pin(futures_util::stream::iter([Ok(Bytes::from(stream(scrambled)))]))
}

#[test]
fn channels_open_the_way_their_numbers_say() {
    let mut t = Tuner::default();
    assert_eq!(code(open(&mut t, 5)), (503, "busy".into()));
    assert_eq!(code(open(&mut t, 6)), (403, "encrypted".into()));
    for id in [0, 8, 99, -1] {
        assert_eq!(code(open(&mut t, id)), (404, "not-found".into()), "{id}");
    }
    assert!(open(&mut t, 3).unwrap()["route"].as_str().unwrap().contains(".."), "a route nobody may follow");
    let seven = open(&mut t, 7).unwrap();
    assert_eq!(code(open(&mut t, 7)), (503, "busy".into()), "one at a time");
    t.slots.remove(seven["slot"].as_str().unwrap());
    assert!(open(&mut t, 7).is_ok(), "free again once it is let go");
    assert_eq!(body(&t, "nobody").unwrap_err().status, 404);
}

#[tokio::test]
async fn the_streams_are_what_they_say() {
    let found = scan_mux(served(false), std::time::Duration::from_secs(1)).await;
    assert!(found.len() == 1 && found[0].program == 1 && !found[0].radio && found[0].encrypted.is_empty(), "{found:?}");
    assert_eq!(stream(false).len(), PACKETS * PACKET_SIZE);

    for scrambled in [false, true] {
        let (mut g, _) = Guard::new(served(scrambled));
        let mut stopped = false;
        while let Some(b) = g.next().await {
            if let Err(e) = b {
                stopped = is_scrambled(&e);
                break;
            }
        }
        assert_eq!(stopped, scrambled);
    }
}

#[test]
fn it_keeps_the_real_contract() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../features/tv.tuner.json");
    assert_eq!(include_str!("../module/features/tv.tuner.json"), std::fs::read_to_string(root).unwrap());
}

/// A host runs it, and holds each answer to the contract.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_takes_its_answers() {
    let keep = tempfile::tempdir().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("module");
    let checked = witty_manifest::check(&root, None);
    // A warning or an error means a server may refuse a part of the module; a note does not.
    let wrong: String = checked.found.iter().filter(|f| f.severity.to_string() != "info").map(ToString::to_string).collect();
    assert!(wrong.is_empty(), "{wrong}");
    let manifest =
        checked.manifest.unwrap_or_else(|| panic!("the manifest: {}", checked.found.iter().map(ToString::to_string).collect::<String>()));
    let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let child: Vec<String> = [&exe, "--exact", "tests::child", "--nocapture"].map(Into::into).into();
    let mut o = Options::new(&root, manifest, checked.routes, BTreeMap::from([("main".to_owned(), child)]));
    o.keep = Some(keep.path().to_owned());
    let h = WittyHost::start(o).unwrap();
    let c = h.client(Some(&people()[0].clone()));

    let list = c.call_feature(FEATURE, "channels", &json!({})).await.unwrap();
    assert_eq!(list["channels"].as_array().unwrap().len(), 9);
    let four = c.call_feature(FEATURE, "open", &json!({ "channel": 4 })).await.unwrap();
    assert_eq!(four["recheck"], true);
    let again = c.call_feature(FEATURE, "recheck", &json!({ "slot": four["slot"] })).await.unwrap();
    assert!(!again["why"].as_str().unwrap().is_empty());
    for _ in 0..2 {
        // Letting go twice does no harm.
        assert_eq!(c.call_feature(FEATURE, "release", &json!({ "slot": four["slot"] })).await.unwrap(), json!({ "ok": true }));
    }
    assert_eq!(c.call_feature(FEATURE, "open", &json!({ "channel": 6 })).await.unwrap_err().code, "encrypted");
    h.stop().await;
}
