// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Who may watch a channel without WittyTV, and what they are shown.

use crate::{
    tests::rig,
    watch::{channel_of, key_of, may_watch},
};
use serde_json::json;
use witty::module::{Person, PersonChannelsOff};

fn person(change: impl FnOnce(&mut Person)) -> Person {
    let mut p = Person { id: "7".into(), name: "Alex".into(), ..Person::default() };
    change(&mut p);
    p
}

/// Only a clear "nobody keeps the guide" counts as WittyTV not being there.
#[test]
fn nobody_watches_here_where_wittytv_is_or_may_be() {
    let alex = person(|_| ());
    let admin = person(|p| p.admin = true);
    assert!(may_watch(Some(&alex), Err(404)).is_ok());
    for guide in [Ok(()), Err(403), Err(500), Err(502), Err(503), Err(0)] {
        assert_eq!(may_watch(Some(&alex), guide).unwrap_err().status, 403, "{guide:?}");
        assert_eq!(may_watch(Some(&admin), guide).unwrap_err().status, 403, "{guide:?}");
    }
    assert_eq!(may_watch(None, Err(404)).unwrap_err().status, 401);
}

#[test]
fn a_profile_with_any_limit_watches_nothing() {
    let limits: [fn(&mut Person); 3] =
        [|p| p.limited = true, |p| p.max_age = Some(18), |p| p.channels_off = vec![PersonChannelsOff::Tuner]];
    for limit in limits {
        let mut p = person(limit);
        assert_eq!(may_watch(Some(&p), Err(404)).unwrap_err().status, 403);
        // A limit on an administrator's own profile holds too.
        p.admin = true;
        assert_eq!(may_watch(Some(&p), Err(404)).unwrap_err().status, 403);
    }
}

#[test]
fn a_key_is_written_one_way() {
    assert_eq!(channel_of(&key_of(7)), Some(7));
    for bad in ["", "7", "channel/", "channel/0", "channel/-1", "channel/+7", "channel/07", "channel/7/", "channel/7?x=1", "tun-7"] {
        assert_eq!(channel_of(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn the_page_lists_what_can_be_watched_by_number() {
    let r = rig();
    let list = r.file(
        "watch.m3u",
        "#EXTM3U\n#EXTINF:-1 tvg-chno=\"10\",Ten\nhttp://192.0.2.10/10.ts\n#EXTINF:-1 tvg-chno=\"5.2\" group-title=\"News\",Five Two\nhttp://192.0.2.10/52.ts\n\
         #EXTINF:-1 tvg-chno=\"5.1\",Five One\nhttp://192.0.2.10/51.ts\n#EXTINF:-1 tvg-chno=\"6\",Hidden\nhttp://192.0.2.10/6.ts\n",
    );
    r.m.create("iptv", "Playlist", [("playlist".to_string(), list)].into(), true, 0).await.unwrap();
    let hidden = r.m.all_channels().into_iter().find(|c| c.name == "Hidden").unwrap().id;
    r.m.set_enabled(&[hidden], false);
    let rows = r.m.watch_rows("");
    let titles: Vec<_> = rows.iter().map(|x| x["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["5.1 Five One", "5.2 Five Two", "10 Ten"]);
    let first = r.m.watchable()[0].id;
    assert_eq!(rows[0]["action"], json!({"type": "play", "params": {"module": "wittytuner", "key": key_of(first)}}));
    assert_eq!(rows[1]["subtitle"], "News");
    assert_eq!(r.m.watch_rows("two").len(), 1);
}

#[test]
fn setup_is_in_settings_and_only_watching_is_in_the_menu() {
    let screens: serde_json::Value = serde_json::from_str(include_str!("../../../screens.json")).unwrap();
    let nav = screens["navigation"].as_array().unwrap();
    assert_eq!(nav.len(), 1);
    assert_eq!(nav[0]["page"], crate::watch::PAGE_WATCH);
    assert_eq!(nav[0]["when"], json!({"can": "liveTv", "not": {"module": "wittytv"}}));
    let m: serde_json::Value = serde_json::from_str(include_str!("../../../witty.json")).unwrap();
    let entry = &m["extends"]["menus"][0];
    assert_eq!(
        (entry["id"].as_str(), entry["admin"].as_bool(), entry["run"]["page"].as_str()),
        (Some("channels"), Some(true), Some("wittytuner"))
    );
}
