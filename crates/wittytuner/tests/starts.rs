// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The module as built starts on the SDK's test host, answers one call and stops.
//! `scripts/starts.sh` runs this.

use axum::http::Request;
use std::{collections::BTreeMap, path::Path, time::Duration};
use witty_host::{Options, WittyHost, people};

const CALL: &str = "/help/encrypted";

#[tokio::test(flavor = "multi_thread")]
async fn starts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let checked = witty_manifest::check(&root, None);
    let found: String = checked.found.iter().map(ToString::to_string).collect();
    let manifest = checked.manifest.unwrap_or_else(|| panic!("witty.json: {found}"));
    // Every process is this one program; only `main` is started here.
    let exe = env!("CARGO_BIN_EXE_wittytuner").to_owned();
    let commands: BTreeMap<_, _> = manifest.processes.keys().map(|n| (n.clone(), vec![exe.clone()])).collect();
    let data = tempfile::tempdir().expect("a data folder");
    let mut o = Options::new(&root, manifest, checked.routes, commands);
    o.keep = Some(data.path().to_owned());
    let h = WittyHost::start(o).expect("the test host");
    let done = tokio::time::timeout(Duration::from_secs(40), async {
        h.processes()["main"].acquire().await.map(drop).map_err(|e| format!("it didn't start: {e}"))?;
        println!("started: it said it is ready");
        let admin = people().into_iter().find(|p| p.admin).expect("an administrator");
        let r = Request::get(CALL).body(Default::default()).expect("a request");
        let a = h.request(Some(&admin), r).await.map_err(|e| format!("GET {CALL}: {e}"))?;
        let status = a.status();
        let body = axum::body::to_bytes(a.into_body(), 1 << 20).await.map_err(|e| format!("GET {CALL}: {e}"))?;
        Ok::<_, String>((status, String::from_utf8_lossy(&body).chars().take(100).collect::<String>()))
    })
    .await;
    let log: Vec<String> = h.record().since(0).iter().filter_map(|e| e.data["text"].as_str().map(str::to_owned)).collect();
    h.stop().await;
    match done {
        Ok(Ok((status, body))) if status.is_success() => println!("answered: GET {CALL} {status} {body}"),
        other => panic!("{other:?}\n{}", log.join("\n")),
    }
}
