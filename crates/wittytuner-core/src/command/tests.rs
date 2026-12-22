// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Ports of TestCustomCommand and TestSplitCommand (tuner_test.go). The Go test ran its own test binary as
//! the "tuner"; here a small shell script (or a batch file on Windows) writes the packets.

#[cfg(unix)]
use futures_util::StreamExt;

use super::*;
#[cfg(unix)]
use crate::error::is_encrypted;
use crate::tuner::{drivers as all_drivers, new_source};

/// A file of 3000 packets of PID 0x100, clear or scrambled, as the Go test's own binary printed them.
#[cfg(unix)]
fn packets_file(dir: &std::path::Path, scrambled: bool) -> String {
    let mut pkt = [0x47u8; 188];
    (pkt[1], pkt[2], pkt[3]) = (0x01, 0x00, if scrambled { 0x90 } else { 0x10 });
    let path = dir.join(if scrambled { "scrambled.ts" } else { "clear.ts" });
    std::fs::write(&path, pkt.repeat(3000)).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn split_command_cases() {
    let got = split_command(r#"prog "a b" 'c d' e"#).unwrap();
    assert_eq!(got.join("|"), "prog|a b|c d|e");
    assert!(split_command(r#"prog "open"#).is_err(), "open quote");
    assert_eq!(split_command("").unwrap(), Vec::<String>::new());
    assert_eq!(split_command(r#"a "" b"#).unwrap(), vec!["a", "", "b"]);
}

#[tokio::test]
async fn custom_command_is_off_by_default() {
    let opts =
        [("command".to_string(), "prog --tuner={number}".to_string()), ("channels".to_string(), "5, News, news\n7, Other".to_string())];
    let cfg = || Config { options: opts.clone().into(), ..Default::default() };
    assert!(new_source("command", cfg(), Env::default()).is_err(), "custom commands must be off by default");
    for d in all_drivers(&Env::default()) {
        if d.id == "command" {
            assert!(!d.available && d.note.contains("WMS_TUNER_COMMANDS"), "{d:?}");
        }
    }
    let env = Env { allow_commands: true, ..Env::default() };
    let s = new_source("command", cfg(), env).unwrap();
    let ch = s.channels().await.unwrap();
    assert!(ch.len() == 2 && ch[0].id == "news" && ch[1].id == "7", "{ch:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn custom_command_streams_and_is_guarded() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env { allow_commands: true, ..Env::default() };
    for (scrambled, label) in [(false, "clear"), (true, "scrambled")] {
        let file = packets_file(dir.path(), scrambled);
        let opts = [("command".to_string(), format!("cat {file:?}")), ("channels".to_string(), "5, News, news\n7, Other".to_string())];
        let s = new_source("command", Config { options: opts.into(), ..Default::default() }, env.clone()).unwrap();
        let ch = s.channels().await.unwrap();
        let mut st = s.open(&ch[0]).await.unwrap();
        let r = st.reader.as_mut().unwrap();
        let (mut total, mut err) = (0usize, None);
        while let Some(b) = r.next().await {
            match b {
                Ok(b) => total += b.len(),
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        if scrambled {
            let e = err.unwrap_or_else(|| panic!("{label}: a scrambled stream must be refused"));
            assert!(crate::mpegts::is_scrambled(&e), "{label}: {e}");
            assert!(is_encrypted(&Error::Scrambled));
        } else {
            assert!(err.is_none() && total == 3000 * 188, "{label}: {err:?}, {total} bytes");
        }
    }
}
