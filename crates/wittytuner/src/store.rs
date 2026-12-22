// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What the module keeps, in its data folder: JSON files written atomically (a temporary file, then a
//! rename), never a database. `state.json` holds the tuners, the guide sources, what was matched by hand
//! and the counters; `channels-<tuner>.json` holds one tuner's channels. Changes that matter (a tuner added
//! or removed) are written at once; the many small ones a health check makes are written together, a
//! moment later, by a flush that sleeps while nothing changes (no timer runs when nothing is tuned).

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use wittytuner_core::Channel;

/// How long changes wait to be written together.
const FLUSH_AFTER: Duration = Duration::from_secs(2);

/// Unix seconds now.
pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// One configured tuner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TunerRec {
    /// Its id: the guide's source id.
    pub id: i64,
    /// Its driver.
    pub driver: String,
    /// Its name.
    pub name: String,
    /// Driver options. Passwords are in here and never leave in an answer.
    pub options: BTreeMap<String, String>,
    /// Whether it is on.
    pub enabled: bool,
    /// Streams at once; 0 is the device's own limit.
    pub max_streams: i64,
    /// When it was last scanned.
    pub last_scan: Option<i64>,
    /// Words about why it last failed.
    pub last_error: String,
    /// When its channel list was last read (by hand or by the scheduled refresh).
    pub last_refresh: Option<i64>,
}

/// One channel of a tuner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChanRec {
    /// This module's id for it, from 1; WittyTV names the channel by it.
    pub id: i64,
    /// What the source says about it (its own id is `ch.id`).
    pub ch: Channel,
    /// In the guide.
    pub enabled: bool,
    /// Why a stream showed it encrypted.
    pub seen_encrypted: String,
    /// A stream showed it clear.
    pub seen_clear: bool,
    /// `ok`, `failing` or "".
    pub health: String,
    /// When that was found.
    pub health_at: i64,
    /// Words about it.
    pub health_msg: String,
    /// The source stopped listing it, since then (Unix seconds); 0 while it is listed.
    pub missing_since: i64,
    /// The guide id the source itself gave.
    pub epg_src: String,
    /// How sure the guide match is, 0 to 100.
    pub epg_score: i64,
    /// What it went by: source, manual, remembered or what an automatic match used.
    pub epg_how: String,
    /// Scheduled health passes in a row that found it dead.
    pub fails: u32,
    /// When a scheduled health pass last counted it (0: never).
    pub pass_at: i64,
    /// Hidden by the module because it stayed dead; it comes back by itself when it works again.
    pub auto_hidden: bool,
    /// An administrator showed it after the module hid it, so the module never hides it again.
    pub keep: bool,
}

impl ChanRec {
    /// An administrator shows or hides it. Showing what the module hid is an override that sticks: it is
    /// never hidden for being dead again. Hiding it is the administrator's own choice, so it is no longer the module's.
    pub fn set_shown(&mut self, on: bool) {
        if on && self.auto_hidden {
            self.keep = true;
            self.fails = 0;
        } else if !on {
            self.keep = false;
        }
        self.auto_hidden = false;
        self.enabled = on;
    }

    /// Why it is encrypted, as far as anything knows.
    pub fn encrypted(&self) -> String {
        if !self.ch.encrypted.is_empty() { self.ch.encrypted.clone() } else { self.seen_encrypted.clone() }
    }

    /// `encrypted`, `clear` or `unknown`.
    pub fn security(&self) -> &'static str {
        if !self.encrypted().is_empty() {
            "encrypted"
        } else if self.ch.checked || self.seen_clear {
            "clear"
        } else {
            "unknown"
        }
    }
}

/// A place guide data comes from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuideRec {
    /// Its id. A tuner's own guide has the tuner's id, so the guide's source is the tuner.
    pub id: i64,
    /// Its name.
    pub name: String,
    /// A web address, or a file on this machine.
    pub url: String,
    /// Headers it wants, which can hold a login.
    pub headers: Vec<(String, String)>,
    /// The tuner it belongs to.
    pub tuner_id: Option<i64>,
    /// When it was last read.
    pub last_fetch: Option<i64>,
    /// Why it last failed.
    pub last_error: String,
    /// How many programmes the guide kept the last time.
    pub programmes: i64,
}

/// Everything in `state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The next id for a tuner, a standalone guide source or a channel: one counter, so no two ever clash.
    pub next_id: i64,
    /// The tuners.
    pub tuners: Vec<TunerRec>,
    /// The guide sources.
    pub guides: Vec<GuideRec>,
    /// Matches made by hand, by the channel's name as its source gives it: guide id and when.
    pub memory: BTreeMap<String, (String, i64)>,
}

#[derive(Default)]
struct Inner {
    state: State,
    channels: HashMap<i64, Vec<ChanRec>>,
    dirty_state: bool,
    dirty: HashSet<i64>,
    scheduled: bool,
}

/// The module's data.
#[derive(Clone)]
pub struct Store {
    dir: Option<PathBuf>,
    inner: Arc<Mutex<Inner>>,
}

/// Writes a file whole or not at all, readable by this user only.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create(true).truncate(true);
    // Set as the file is made: a module may not change it afterwards.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut how, 0o600);
    how.open(&tmp)?.write_all(bytes)?;
    std::fs::rename(&tmp, path)
}

impl Store {
    /// The folder what is kept lives in.
    pub fn folder(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Opens the data in `dir` (or nowhere, for a test that keeps it in memory).
    pub fn open(dir: Option<PathBuf>) -> std::io::Result<Self> {
        let mut inner = Inner::default();
        if let Some(d) = &dir {
            std::fs::create_dir_all(d)?;
            if let Ok(b) = std::fs::read(d.join("state.json")) {
                inner.state = serde_json::from_slice(&b).unwrap_or_default();
            }
            let ids: Vec<i64> = inner.state.tuners.iter().map(|t| t.id).collect();
            for id in ids {
                if let Ok(b) = std::fs::read(d.join(format!("channels-{id}.json"))) {
                    inner.channels.insert(id, serde_json::from_slice(&b).unwrap_or_default());
                }
            }
        }
        if inner.state.next_id < 1 {
            inner.state.next_id = 1;
        }
        let max = inner.state.tuners.iter().map(|t| t.id).chain(inner.channels.values().flatten().map(|c| c.id)).max().unwrap_or(0);
        inner.state.next_id = inner.state.next_id.max(max + 1);
        Ok(Store { dir, inner: Arc::new(Mutex::new(inner)) })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the state.
    pub fn with<R>(&self, f: impl FnOnce(&State, &HashMap<i64, Vec<ChanRec>>) -> R) -> R {
        let g = self.lock();
        f(&g.state, &g.channels)
    }

    /// Changes the state, to be written soon.
    pub fn change<R>(&self, f: impl FnOnce(&mut State, &mut HashMap<i64, Vec<ChanRec>>, &mut HashSet<i64>) -> R) -> R {
        let mut g = self.lock();
        let g = &mut *g;
        let r = f(&mut g.state, &mut g.channels, &mut g.dirty);
        g.dirty_state = true;
        r
    }

    /// Takes the next id.
    pub fn next_id(&self) -> i64 {
        let mut g = self.lock();
        let id = g.state.next_id;
        g.state.next_id += 1;
        g.dirty_state = true;
        id
    }

    /// Writes what changed now.
    pub fn flush(&self) -> std::io::Result<()> {
        #[allow(clippy::type_complexity)]
        let (state, chans): (Option<Vec<u8>>, Vec<(i64, Vec<u8>)>) = {
            let mut g = self.lock();
            g.scheduled = false;
            let state = if g.dirty_state { serde_json::to_vec(&g.state).ok() } else { None };
            g.dirty_state = false;
            let ids: Vec<i64> = g.dirty.drain().collect();
            let chans =
                ids.into_iter().filter_map(|id| g.channels.get(&id).and_then(|c| serde_json::to_vec(c).ok()).map(|b| (id, b))).collect();
            (state, chans)
        };
        let Some(d) = &self.dir else { return Ok(()) };
        if let Some(b) = state {
            write_atomic(&d.join("state.json"), &b)?;
        }
        for (id, b) in chans {
            write_atomic(&d.join(format!("channels-{id}.json")), &b)?;
        }
        Ok(())
    }

    /// Writes soon: after a short wait, once however many changes come. Needs a running runtime; with
    /// none (a test), writes now.
    pub fn flush_soon(&self) {
        {
            let mut g = self.lock();
            if g.scheduled {
                return;
            }
            g.scheduled = true;
        }
        let me = self.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(async move {
                    tokio::time::sleep(FLUSH_AFTER).await;
                    if let Err(e) = me.flush() {
                        tracing::warn!(topic = "tuner", "could not write the module's data: {e}");
                    }
                });
            }
            Err(_) => {
                let _ = self.flush();
            }
        }
    }

    /// Removes a tuner's channel file.
    pub fn remove_channels_file(&self, tuner: i64) {
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_file(d.join(format!("channels-{tuner}.json")));
        }
    }

    /// Deletes everything kept (an uninstall that doesn't keep the data).
    pub fn erase(&self) -> std::io::Result<()> {
        let mut g = self.lock();
        *g = Inner::default();
        g.state.next_id = 1;
        if let Some(d) = &self.dir {
            for e in std::fs::read_dir(d)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n == "state.json" || n.starts_with("channels-") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Ok(())
    }
}
