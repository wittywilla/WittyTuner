// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The tuners: their settings and channels, the sources running now, scans and what a stream showed.
//! Opening channels is in `stream.rs`, checking them in `health.rs`, the guide in `guide.rs`.

use crate::{
    fail::{Fail, public_text},
    host::{Host, Prefs, Tools},
    store::{ChanRec, GuideRec, Store, TunerRec, now},
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, atomic::AtomicU64},
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;
use wittytuner_core::{
    Channel, ChannelView, Config, Driver, Env, Found, Programs, ScanOptions, Source, SystemPrograms, discover, discover_capture, drivers,
    helperenv::helper_env_for, new_source, secret_fields, tuner::Progress,
};

/// Stands in for a password when options go to a person.
pub const MASKED: &str = "••••••••";

/// How long a channel the source stopped listing is kept, hidden, before it goes.
const MISSING_KEEP: i64 = 7 * 24 * 3600;

/// The most channels one tuner keeps, which is what `tv.tuner` may list.
const MAX_CHANNELS: usize = 100_000;

/// How long one scan may take.
const SCAN_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// How long a search for tuners may take.
const SEARCH_LIMIT: Duration = Duration::from_secs(30);

/// Locks, ignoring a poisoned lock: nothing here is left half done by a panic.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a person sees of a tuner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunerView {
    /// Its id.
    pub id: i64,
    /// Its driver.
    pub driver: String,
    /// Its name.
    pub name: String,
    /// Its options, passwords masked.
    pub options: BTreeMap<String, String>,
    /// On.
    pub enabled: bool,
    /// Streams at once.
    pub max_streams: i64,
    /// When last scanned.
    pub last_scan: Option<i64>,
    /// Why it last failed.
    pub last_error: String,
    /// What it says it is.
    pub detail: String,
    /// How many channels.
    pub channels: usize,
    /// How many are known to be protected.
    pub encrypted: usize,
    /// How many are known to be clear.
    pub clear: usize,
    /// Streams in use now.
    pub in_use: usize,
}

/// A channel as the tuner pages show it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelRow {
    /// The contract's channel.
    #[serde(flatten)]
    pub view: ChannelView,
    /// The playlist's language.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub language: String,
    /// The playlist's country.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub country: String,
    /// The source stopped listing it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
    /// May be recorded.
    pub can_record: bool,
    /// The module hid it because it stayed dead.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_hidden: bool,
    /// How sure the guide match is.
    pub epg_score: i64,
    /// What the match went by.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub epg_how: String,
}

/// A scan under way, or the last one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanState {
    /// Going on now.
    pub running: bool,
    /// 0 to 100.
    pub percent: i64,
    /// Channels found so far.
    pub found: i64,
    /// What it is doing.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// Why it failed.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Channels it added.
    pub added: usize,
    /// Of the finished scan: clear.
    pub clear: usize,
    /// Encrypted.
    pub encrypted: usize,
    /// Unknown.
    pub unknown: usize,
}

/// What the module has learnt of the machine.
#[derive(Default, Clone)]
pub(crate) struct Cfg {
    pub tools: Tools,
    pub learnt: Option<Instant>,
    pub prefs: Prefs,
}

/// Holds a tuner's stream while it lives.
pub struct Held {
    pub(crate) inuse: Arc<Mutex<HashMap<i64, usize>>>,
    pub(crate) tuner: i64,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut m = lock(&self.inuse);
        if let Some(n) = m.get_mut(&self.tuner) {
            *n = n.saturating_sub(1);
        }
    }
}

/// The tuners and everything that runs for them.
pub struct Manager {
    /// What is kept.
    pub store: Store,
    /// Itself, for what hears of a stream after the call that opened it.
    pub(crate) me: std::sync::Weak<Manager>,
    /// The server.
    pub host: Arc<dyn Host>,
    pub(crate) cfg: Mutex<Cfg>,
    pub(crate) sources: Mutex<HashMap<i64, Arc<dyn Source>>>,
    pub(crate) inuse: Arc<Mutex<HashMap<i64, usize>>>,
    pub(crate) scans: Mutex<HashMap<i64, ScanState>>,
    pub(crate) scan_tasks: Mutex<HashMap<i64, JoinHandle<()>>>,
    pub(crate) health: Mutex<HashMap<i64, crate::health::HealthState>>,
    pub(crate) health_tasks: Mutex<HashMap<i64, JoinHandle<()>>>,
    pub(crate) slots: Arc<Mutex<HashMap<String, crate::stream::Slot>>>,
    /// The channels playing now, each opened once for all its viewers.
    pub(crate) ups: Arc<crate::share::Upstreams>,
    pub(crate) share: Mutex<crate::share::ShareLimits>,
    pub(crate) seq: AtomicU64,
    /// The streams started for people who watch here, without WittyTV.
    pub(crate) watching: Mutex<Vec<crate::watch::Kept>>,
    pub(crate) guide_cache: Mutex<Option<(Instant, Arc<crate::guide::GuideIndex>)>>,
    pub(crate) fetching: Mutex<HashSet<i64>>,
    /// What trying a channel found last, per tuner, for the setup's try step.
    pub(crate) tries: Mutex<HashMap<i64, crate::check::TestResult>>,
    pub(crate) found: Mutex<(Option<(Instant, bool)>, Vec<Found>)>,
    /// Whether the last search was stopped for taking too long.
    pub(crate) search_late: AtomicBool,
    /// The folders a page may name files in (`files.rs`).
    pub(crate) folders: Mutex<Vec<std::path::PathBuf>>,
    /// One search for tuners at a time: whoever asks meanwhile gets its answer.
    pub(crate) searching: tokio::sync::Mutex<()>,
    /// Allows the custom command driver (the machine's owner decides, with WMS_TUNER_COMMANDS=1).
    pub allow_commands: bool,
}

/// Normalises a name for telling channels apart: letters and digits, lower case, without a closing "hd".
pub fn normalize_name(s: &str) -> String {
    let n: String = s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    n.strip_suffix("hd").map(str::to_owned).unwrap_or(n)
}

fn same_channel_key(name: &str, group: &str) -> String {
    format!("{}\0{}", normalize_name(name), group.trim().to_lowercase())
}

/// A guide address a tuner or a playlist may name: web only.
pub fn web_guide(place: &str) -> bool {
    let l = place.to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://")) && place.len() > 8 && !place[7..].starts_with('/')
}

/// The owner named this tuner's address, or its playlist is a file or on the home network.
pub fn may_lead_home(t: &TunerRec) -> bool {
    let opt = |k: &str| t.options.get(k).map(String::as_str).unwrap_or("");
    match t.driver.as_str() {
        "iptv" => wittytuner_core::helperenv::local_playlist(opt("playlist")),
        "xtream" => wittytuner_core::helperenv::local_playlist(opt("url")),
        _ => true,
    }
}

impl Manager {
    /// Makes a manager over what is kept and a server.
    pub fn new(store: Store, host: Arc<dyn Host>, allow_commands: bool) -> Arc<Self> {
        let own = store.folder().map(|d| d.join("files"));
        if let Some(d) = &own {
            // Made so the owner can see where files go. Without it, none are read.
            let _ = std::fs::create_dir_all(d);
        }
        Arc::new_cyclic(|me| Manager {
            search_late: AtomicBool::new(false),
            folders: Mutex::new(own.into_iter().collect()),
            searching: Default::default(),
            me: me.clone(),
            store,
            host,
            cfg: Mutex::default(),
            sources: Mutex::default(),
            inuse: Arc::default(),
            scans: Mutex::default(),
            scan_tasks: Mutex::default(),
            health: Mutex::default(),
            health_tasks: Mutex::default(),
            slots: Arc::default(),
            ups: Arc::default(),
            share: Mutex::default(),
            seq: AtomicU64::new(1),
            watching: Mutex::default(),
            guide_cache: Mutex::default(),
            fetching: Mutex::default(),
            tries: Mutex::default(),
            found: Mutex::default(),
            allow_commands,
        })
    }

    /// More folders files may be named in. Only whoever runs the machine chooses them.
    pub fn allow_folders(&self, more: impl IntoIterator<Item = std::path::PathBuf>) {
        lock(&self.folders).extend(more.into_iter().filter(|d| d.is_absolute()));
    }

    /// The real path of a file a setting names, refused unless it is in an allowed folder.
    pub(crate) fn file_at(&self, place: &str, folder: bool) -> Result<std::path::PathBuf, Fail> {
        let allowed = lock(&self.folders).clone();
        crate::files::resolve(&allowed, place, folder)
    }

    /// Makes the source of every tuner that is on, so the first to ask for a channel doesn't wait and the
    /// demo tuner is answering. It asks nothing of a device or a provider.
    pub async fn start_saved(&self) {
        let on: Vec<i64> = self.store.with(|s, _| s.tuners.iter().filter(|t| t.enabled).map(|t| t.id).collect());
        for id in on {
            if let Err(f) = self.source(id).await {
                tracing::info!(topic = "tuner", tuner = id, "a saved tuner didn't start: {}", f.words());
                self.set_error(id, &f.words());
            }
        }
    }

    /// Says whether anything is going on that nobody is waiting for, so the process isn't stopped for idleness.
    pub fn busy(&self) -> bool {
        !lock(&self.slots).is_empty()
            || !lock(&self.ups).is_empty()
            || lock(&self.scans).values().any(|s| s.running)
            || lock(&self.health).values().any(|h| h.running)
            || !lock(&self.fetching).is_empty()
    }

    /// Ends everything that runs, and every stream.
    pub async fn close(&self) {
        for (_, t) in lock(&self.scan_tasks).drain() {
            t.abort();
        }
        for (_, t) in lock(&self.health_tasks).drain() {
            t.abort();
        }
        lock(&self.slots).clear();
        let open: Vec<_> = lock(&self.ups).values().cloned().collect();
        for u in open {
            u.close();
        }
        let sources: Vec<_> = lock(&self.sources).drain().map(|(_, s)| s).collect();
        for s in sources {
            let _ = s.close().await;
        }
        let _ = self.store.flush();
    }

    /// Learns what the machine has and what its owner set. The programs are looked for at most every ten
    /// minutes. The settings are asked for every time, so that a change counts at once; when the server doesn't
    /// answer, the last answer stands.
    pub(crate) async fn learn(&self) -> Cfg {
        let fresh = lock(&self.cfg).learnt.is_some_and(|t| t.elapsed() < Duration::from_secs(600));
        let tools = match fresh {
            true => None,
            false => Some(self.host.tools().await),
        };
        let prefs = self.host.prefs().await;
        let mut c = lock(&self.cfg);
        if let Some(tools) = tools {
            c.tools = tools;
            c.learnt = Some(Instant::now());
        }
        if let Some(prefs) = prefs {
            c.prefs = prefs;
        }
        c.clone()
    }

    /// The environment a tuner's driver gets: clients held to where its settings say it may reach.
    pub(crate) fn env(&self, driver: &str, options: &BTreeMap<String, String>, cfg: &Cfg) -> Env {
        let o: HashMap<String, String> = options.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut env = helper_env_for(driver, &o);
        env.programs = Arc::new(SystemPrograms { ffmpeg: cfg.tools.ffmpeg.clone() }) as Arc<dyn Programs>;
        env.allow_commands = self.allow_commands;
        env
    }

    /// The kinds of tuner, as this machine can use them.
    pub async fn drivers(&self) -> Vec<Driver> {
        let cfg = self.learn().await;
        let mut list = drivers(&self.env("", &BTreeMap::new(), &cfg));
        if !cfg.prefs.demo {
            for d in &mut list {
                if d.id == "demo" {
                    d.available = false;
                    d.note = "Pretend channels for trying live TV. Turn it on in the module's settings.".into();
                }
            }
        }
        list
    }

    /// Makes a source from a driver and settings, which is also what checks them.
    pub(crate) async fn make_source(&self, driver: &str, name: &str, options: &BTreeMap<String, String>) -> Result<Arc<dyn Source>, Fail> {
        let cfg = self.learn().await;
        if driver == "demo" && !cfg.prefs.demo {
            return Err(Fail::bad("the demo tuner is off: turn it on in the module's settings"));
        }
        let env = self.env(driver, options, &cfg);
        let mut options = options.clone();
        for (of, key, folder) in [("iptv", "playlist", false), ("demo", "clips", true)] {
            if of == driver
                && let Some(v) = options.get_mut(key)
                && crate::files::is_path(v.trim())
            {
                *v = self.file_at(v.trim(), folder)?.to_string_lossy().into_owned();
            }
        }
        if driver == "demo" {
            wittytuner_core::demo::set_demo_programs(env.programs.clone());
        }
        let c = Config { name: name.into(), options: options.iter().map(|(k, v)| (k.clone(), v.clone())).collect() };
        new_source(driver, c, env).map(Arc::from).map_err(|e| Fail::bad(public_text(&e.to_string())))
    }

    /// The running source of a tuner, made when first asked for.
    pub(crate) async fn source(&self, id: i64) -> Result<(Arc<dyn Source>, TunerRec), Fail> {
        let t = self.tuner_rec(id)?;
        if let Some(s) = lock(&self.sources).get(&id) {
            return Ok((s.clone(), t));
        }
        let s = self.make_source(&t.driver, &t.name, &t.options).await?;
        // Two asking at once make one: the first kept is the one everybody uses.
        let kept = lock(&self.sources).entry(id).or_insert_with(|| s.clone()).clone();
        if !Arc::ptr_eq(&kept, &s) {
            let _ = s.close().await;
        }
        let s = kept;
        Ok((s, t))
    }

    pub(crate) async fn forget_source(&self, id: i64) {
        let s = lock(&self.sources).remove(&id);
        if let Some(s) = s {
            let _ = s.close().await;
        }
    }

    /// One tuner's record.
    pub fn tuner_rec(&self, id: i64) -> Result<TunerRec, Fail> {
        self.store.with(|s, _| s.tuners.iter().find(|t| t.id == id).cloned()).ok_or(Fail::NotFound)
    }

    fn view(&self, t: &TunerRec, chans: &[ChanRec]) -> TunerView {
        let encrypted = chans.iter().filter(|c| !c.encrypted().is_empty()).count();
        let clear = chans.iter().filter(|c| c.security() == "clear").count();
        let detail = lock(&self.sources).get(&t.id).map(|s| s.info().detail).unwrap_or_default();
        TunerView {
            id: t.id,
            driver: t.driver.clone(),
            name: t.name.clone(),
            options: mask(&t.driver, &t.options),
            enabled: t.enabled,
            max_streams: t.max_streams,
            last_scan: t.last_scan,
            last_error: t.last_error.clone(),
            detail: public_text(&detail),
            channels: chans.len(),
            encrypted,
            clear,
            in_use: lock(&self.inuse).get(&t.id).copied().unwrap_or(0),
        }
    }

    /// Every tuner, by name.
    pub fn tuners(&self) -> Vec<TunerView> {
        let mut v = self
            .store
            .with(|s, ch| s.tuners.iter().map(|t| self.view(t, ch.get(&t.id).map_or(&[][..], |c| c.as_slice()))).collect::<Vec<_>>());
        v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        v
    }

    /// One tuner.
    pub fn tuner(&self, id: i64) -> Result<TunerView, Fail> {
        self.store
            .with(|s, ch| s.tuners.iter().find(|t| t.id == id).map(|t| self.view(t, ch.get(&id).map_or(&[][..], |c| c.as_slice()))))
            .ok_or(Fail::NotFound)
    }

    /// Adds a tuner, checking its settings, and reads its channels. Channels that can't be read yet are no
    /// error: the device may be off, and the tuner is kept with the reason.
    pub async fn create(
        self: &Arc<Self>,
        driver: &str,
        name: &str,
        mut options: BTreeMap<String, String>,
        enabled: bool,
        max_streams: i64,
    ) -> Result<TunerView, Fail> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Fail::bad("give the tuner a name"));
        }
        if name.chars().count() > 100 {
            return Err(Fail::bad("the name is too long"));
        }
        if driver == "demo" {
            let mut o: HashMap<String, String> = options.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            wittytuner_core::demo::choose_demo_port(&mut o);
            options = o.into_iter().collect();
        }
        let s = self.make_source(driver, name, &options).await?;
        let _ = s.close().await;
        let id = self.store.next_id();
        let rec = TunerRec {
            id,
            driver: driver.into(),
            name: name.into(),
            options,
            enabled,
            max_streams: max_streams.max(0),
            ..Default::default()
        };
        self.store.change(|st, _, _| st.tuners.push(rec));
        let _ = self.store.flush();
        tracing::info!(topic = "tuner", tuner = id, driver, "tuner added");
        if let Err(e) = self.refresh(id).await {
            tracing::info!(topic = "tuner", tuner = id, "tuner added, channels not read yet: {}", e.words());
        }
        self.tuner(id)
    }

    /// Changes a tuner's settings. A masked password keeps the stored one.
    pub async fn update(
        &self,
        id: i64,
        name: Option<&str>,
        options: Option<BTreeMap<String, String>>,
        enabled: Option<bool>,
        max_streams: Option<i64>,
    ) -> Result<TunerView, Fail> {
        let cur = self.tuner_rec(id)?;
        let name = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&cur.name).to_string();
        if name.chars().count() > 100 {
            return Err(Fail::bad("the name is too long"));
        }
        let mut options = options.unwrap_or_else(|| cur.options.clone());
        for k in secret_fields(&cur.driver) {
            if options.get(&k).is_some_and(|v| v == MASKED) {
                match cur.options.get(&k) {
                    Some(v) => options.insert(k, v.clone()),
                    None => options.remove(&k),
                };
            }
        }
        self.make_source(&cur.driver, &name, &options).await?;
        self.store.change(|st, _, _| {
            if let Some(t) = st.tuners.iter_mut().find(|t| t.id == id) {
                t.name = name.clone();
                t.options = options;
                t.enabled = enabled.unwrap_or(t.enabled);
                t.max_streams = max_streams.unwrap_or(t.max_streams).max(0);
            }
        });
        let _ = self.store.flush();
        self.forget_source(id).await;
        self.drop_cache();
        self.host.channels_changed().await;
        self.tuner(id)
    }

    /// Removes a tuner, its channels and its own guide.
    pub async fn delete(&self, id: i64) -> Result<(), Fail> {
        self.tuner_rec(id)?;
        if let Some(t) = lock(&self.scan_tasks).remove(&id) {
            t.abort();
        }
        if let Some(t) = lock(&self.health_tasks).remove(&id) {
            t.abort();
        }
        self.store.change(|st, ch, _| {
            st.tuners.retain(|t| t.id != id);
            ch.remove(&id);
            st.guides.retain(|g| g.tuner_id != Some(id));
        });
        self.store.remove_channels_file(id);
        let _ = self.store.flush();
        lock(&self.slots).retain(|_, s| s.tuner != id);
        let open: Vec<_> = lock(&self.ups).values().filter(|u| u.tuner == id).cloned().collect();
        for u in open {
            u.close();
        }
        self.forget_source(id).await;
        if let Err(e) = self.host.guide_forget(&id.to_string()).await {
            tracing::warn!(topic = "tuner", "the guide of a removed tuner stayed: {e}");
        }
        self.drop_cache();
        self.host.channels_changed().await;
        tracing::info!(topic = "tuner", tuner = id, "tuner removed");
        Ok(())
    }

    pub(crate) fn set_error(&self, id: i64, msg: &str) {
        self.store.change(|st, _, _| {
            if let Some(t) = st.tuners.iter_mut().find(|t| t.id == id) {
                t.last_error = msg.into();
            }
        });
        self.store.flush_soon();
    }

    /// Reads a tuner's channels again, without scanning.
    pub async fn refresh(self: &Arc<Self>, id: i64) -> Result<(), Fail> {
        let (s, _t) = self.source(id).await.inspect_err(|e| self.set_error(id, &e.words()))?;
        let list = match s.channels().await {
            Ok(l) => l,
            Err(e) => {
                let f = Fail::of(&e);
                tracing::warn!(topic = "tuner", tuner = id, "could not read a tuner's channels: {}", f.words());
                self.set_error(id, &f.words());
                return Err(f);
            }
        };
        let added = self.save_channels(id, list);
        tracing::info!(topic = "tuner", tuner = id, new = added, "tuner channels read");
        self.set_error(id, "");
        self.store.change(|st, _, _| {
            if let Some(t) = st.tuners.iter_mut().find(|t| t.id == id) {
                t.last_refresh = Some(now());
            }
        });
        self.ensure_guide(id, &*s);
        self.match_new().await;
        self.host.channels_changed().await;
        Ok(())
    }

    /// Matches channels to a guide that is there already; with none, there is nothing to do.
    async fn match_new(&self) {
        if let Err(e) = self.auto_match().await {
            tracing::debug!(topic = "guide", "channels could not be matched to the guide: {}", e.words());
        }
    }

    /// Offers a source's own guide address as a guide source.
    pub(crate) fn ensure_guide(&self, id: i64, s: &dyn Source) {
        let info = s.info();
        if !web_guide(&info.guide_url) {
            return;
        }
        let headers = s.guide_headers();
        let new = self.store.with(|st, _| st.guides.iter().find(|g| g.tuner_id == Some(id)).is_none_or(|g| g.url != info.guide_url));
        self.store.change(|st, _, _| {
            let name = format!("From {}", info.name);
            match st.guides.iter_mut().find(|g| g.tuner_id == Some(id)) {
                Some(g) => {
                    g.url = info.guide_url.clone();
                    g.headers = headers;
                    g.name = name;
                }
                None => {
                    st.guides.push(GuideRec { id, name, url: info.guide_url.clone(), headers, tuner_id: Some(id), ..Default::default() })
                }
            }
        });
        let _ = self.store.flush();
        // Read now, not at the next round of the guide job.
        if new && let Some(me) = self.me.upgrade() {
            tokio::spawn(async move {
                if let Err(e) = me.fetch_guide(id).await {
                    tracing::warn!(topic = "guide", source = id, "guide read failed: {}", e.words());
                }
            });
        }
    }

    /// Merges a channel list: what the source says is replaced, what was found out about a channel stays.
    /// A channel whose id changed (a playlist address with a login token in it) keeps its record when its
    /// name and group still say which it is; one the source dropped is kept, hidden, for a week.
    /// It says how many are new.
    pub fn save_channels(&self, tuner: i64, mut list: Vec<Channel>) -> usize {
        list.truncate(MAX_CHANNELS);
        let t = now();
        let mut added = 0;
        self.store.change(|st, chans, dirty| {
            let have = chans.entry(tuner).or_default();
            let mut by_key: HashMap<String, usize> = have.iter().enumerate().map(|(i, c)| (c.ch.id.clone(), i)).collect();
            let keep: HashSet<&str> = list.iter().filter(|c| !c.id.is_empty()).map(|c| c.id.as_str()).collect();
            // A new id takes over a record whose id has gone when, on both sides, only one channel has that name in that group.
            let mut new_by_name: HashMap<String, Vec<&Channel>> = HashMap::new();
            let mut seen = HashSet::new();
            for c in list.iter().filter(|c| !c.id.is_empty()) {
                if seen.insert(c.id.as_str()) && !by_key.contains_key(&c.id) {
                    new_by_name.entry(same_channel_key(&c.name, &c.group)).or_default().push(c);
                }
            }
            let mut gone_by_name: HashMap<String, Vec<usize>> = HashMap::new();
            for (i, c) in have.iter().enumerate() {
                if !keep.contains(c.ch.id.as_str()) {
                    gone_by_name.entry(same_channel_key(&c.ch.name, &c.ch.group)).or_default().push(i);
                }
            }
            for (k, news) in &new_by_name {
                if let ([n], Some([g])) = (news.as_slice(), gone_by_name.get(k).map(Vec::as_slice)) {
                    by_key.remove(&have[*g].ch.id);
                    have[*g].ch.id = n.id.clone();
                    by_key.insert(n.id.clone(), *g);
                }
            }
            let mut seen = HashSet::new();
            for c in list.iter().filter(|c| !c.id.is_empty()) {
                if !seen.insert(c.id.as_str()) {
                    continue;
                }
                match by_key.get(&c.id) {
                    Some(&i) => {
                        let r = &mut have[i];
                        // A match made by hand stays whatever the source says; an automatic one while the source says the same.
                        let matched_by_us =
                            r.epg_how == "manual" || (c.epg_id == r.epg_src && !matches!(r.epg_how.as_str(), "" | "source"));
                        let epg = if matched_by_us { r.ch.epg_id.clone() } else { c.epg_id.clone() };
                        if !matched_by_us {
                            r.epg_score = 0;
                            r.epg_how.clear();
                        }
                        r.epg_src = c.epg_id.clone();
                        r.ch = c.clone();
                        r.ch.epg_id = epg;
                        r.missing_since = 0;
                    }
                    None => {
                        added += 1;
                        let id = st.next_id;
                        st.next_id += 1;
                        have.push(ChanRec { id, ch: c.clone(), enabled: true, epg_src: c.epg_id.clone(), ..Default::default() });
                    }
                }
            }
            for r in have.iter_mut() {
                if !keep.contains(r.ch.id.as_str()) && r.missing_since == 0 {
                    r.missing_since = t;
                }
            }
            have.retain(|r| r.missing_since == 0 || t - r.missing_since <= MISSING_KEEP || keep.contains(r.ch.id.as_str()));
            dirty.insert(tuner);
        });
        let _ = self.store.flush();
        self.drop_cache();
        added
    }

    /// A tuner's channels as the pages show them, by number.
    pub fn channel_rows(&self, tuner: i64) -> Result<Vec<ChannelRow>, Fail> {
        let mut rows = self.store.with(|s, ch| {
            let t = s.tuners.iter().find(|t| t.id == tuner)?;
            Some(ch.get(&tuner).map(|l| l.iter().map(|c| self.row(t, c)).collect::<Vec<_>>()).unwrap_or_default())
        });
        let rows = rows.as_mut().ok_or(Fail::NotFound)?;
        sort_channels(rows);
        Ok(std::mem::take(rows))
    }

    pub(crate) fn row(&self, t: &TunerRec, c: &ChanRec) -> ChannelRow {
        let mut ch = c.ch.clone();
        if !c.seen_encrypted.is_empty() && ch.encrypted.is_empty() {
            ch.encrypted = c.seen_encrypted.clone();
        }
        let mut view = ChannelView::from_channel(c.id, t.id, &t.name, &t.driver, c.enabled && t.enabled && c.missing_since == 0, &ch);
        if c.seen_clear && ch.encrypted.is_empty() {
            view.security = "clear".into();
        }
        view.health = c.health.clone();
        view.health_msg = crate::fail::public_text(&c.health_msg);
        view.epg_id = c.ch.epg_id.clone();
        let can_record = c.ch.no_record.is_empty() && c.encrypted().is_empty();
        ChannelRow {
            language: c.ch.language.clone(),
            country: c.ch.country.clone(),
            missing: c.missing_since != 0,
            auto_hidden: c.auto_hidden,
            can_record,
            epg_score: if c.ch.epg_id.is_empty() {
                0
            } else if c.epg_how.is_empty() {
                100
            } else {
                c.epg_score
            },
            epg_how: if c.ch.epg_id.is_empty() {
                String::new()
            } else if c.epg_how.is_empty() {
                "source".into()
            } else {
                c.epg_how.clone()
            },
            view,
        }
    }

    /// Every channel of every tuner, for `tv.tuner` `channels`.
    pub fn all_channels(&self) -> Vec<ChannelView> {
        let mut all: Vec<ChannelView> = self
            .store
            .with(|s, ch| s.tuners.iter().flat_map(|t| ch.get(&t.id).into_iter().flatten().map(|c| self.row(t, c).view)).collect());
        crate::alternatives::fill(&mut all);
        all
    }

    /// Shows or hides channels.
    pub fn set_enabled(&self, ids: &[i64], on: bool) -> usize {
        let set: HashSet<i64> = ids.iter().copied().collect();
        let n = self.store.change(|_, ch, dirty| {
            let mut n = 0;
            for (t, list) in ch.iter_mut() {
                for c in list.iter_mut().filter(|c| set.contains(&c.id)) {
                    c.set_shown(on);
                    n += 1;
                    dirty.insert(*t);
                }
            }
            n
        });
        self.store.flush_soon();
        n
    }

    /// Shows or hides every channel of a tuner.
    pub fn set_all_enabled(&self, tuner: i64, on: bool) -> Result<(), Fail> {
        self.tuner_rec(tuner)?;
        self.store.change(|_, ch, dirty| {
            for c in ch.entry(tuner).or_default() {
                c.set_shown(on);
            }
            dirty.insert(tuner);
        });
        self.store.flush_soon();
        Ok(())
    }

    /// Finds one channel and its tuner.
    pub(crate) fn find(&self, channel: i64) -> Result<(TunerRec, ChanRec), Fail> {
        self.store
            .with(|s, ch| {
                s.tuners.iter().find_map(|t| ch.get(&t.id).and_then(|l| l.iter().find(|c| c.id == channel)).map(|c| (t.clone(), c.clone())))
            })
            .ok_or(Fail::NotFound)
    }

    /// Forgets that a stream was once seen to be encrypted, so the channel is tried again: a broadcaster may
    /// have stopped protecting it, or it may have been protected for one programme. What the source itself
    /// marks as protected stays, and the guard looks at the new stream as at any other.
    pub fn forget_encrypted(&self, channel: i64) {
        self.store.change(|_, ch, dirty| {
            for (t, list) in ch.iter_mut() {
                if let Some(c) = list.iter_mut().find(|c| c.id == channel && !c.seen_encrypted.is_empty()) {
                    c.seen_encrypted.clear();
                    dirty.insert(*t);
                }
            }
        });
        self.store.flush_soon();
    }

    /// Whether it is only what a stream showed that keeps a channel from being played.
    pub(crate) fn only_seen_encrypted(&self, channel: i64) -> bool {
        self.find(channel).is_ok_and(|(_, c)| c.ch.encrypted.is_empty() && !c.seen_encrypted.is_empty())
    }

    /// Keeps what a stream showed: why it is encrypted, or "" for clear.
    pub fn note_stream(&self, channel: i64, why: &str) {
        let why = wittytuner_core::clip(why, 300);
        let hit = self.store.change(|_, ch, dirty| {
            for (t, list) in ch.iter_mut() {
                if let Some(c) = list.iter_mut().find(|c| c.id == channel) {
                    if why.is_empty() {
                        c.seen_clear = true;
                        c.seen_encrypted.clear();
                    } else {
                        c.seen_encrypted = why.clone();
                        c.seen_clear = false;
                    }
                    dirty.insert(*t);
                    return true;
                }
            }
            false
        });
        if hit {
            self.store.flush_soon();
            if !why.is_empty() {
                tracing::info!(topic = "tuner", channel, "channel marked as encrypted");
            }
        }
    }

    pub(crate) fn drop_cache(&self) {
        *lock(&self.guide_cache) = None;
    }

    // ---- scanning ----

    /// Begins a scan in the background.
    pub async fn start_scan(self: &Arc<Self>, id: i64, source: &str) -> Result<(), Fail> {
        let (s, _t) = self.source(id).await?;
        {
            let scans = lock(&self.scans);
            if scans.get(&id).is_some_and(|x| x.running) {
                return Err(Fail::bad("that tuner is already scanning"));
            }
        }
        self.free_idle(id);
        if lock(&self.inuse).get(&id).copied().unwrap_or(0) > 0 {
            return Err(Fail::bad("that tuner is in use: stop watching or recording first"));
        }
        *lock(&self.inuse).entry(id).or_default() += 1;
        let held = Held { inuse: self.inuse.clone(), tuner: id };
        lock(&self.scans).insert(id, ScanState { running: true, ..Default::default() });
        tracing::info!(topic = "tuner", tuner = id, "channel scan started");
        let task = self.host.task_start("Finding channels on a tuner").await;
        let me = self.clone();
        let source = source.to_string();
        let h = tokio::spawn(async move {
            let _held = held;
            let progress = {
                let me = me.clone();
                move |p: Progress| {
                    if let Some(st) = lock(&me.scans).get_mut(&id) {
                        st.percent = p.percent;
                        st.found = p.found;
                        st.message = p.message;
                    }
                }
            };
            let res = tokio::time::timeout(SCAN_LIMIT, s.scan(ScanOptions { source }, &progress))
                .await
                .unwrap_or_else(|_| Err(wittytuner_core::error::Error::msg("the scan took too long and was stopped")));
            let mut added = 0;
            let mut err = String::new();
            match res {
                Ok(list) => {
                    added = me.save_channels(id, list);
                    me.set_error(id, "");
                    me.ensure_guide(id, &*s);
                    me.match_new().await;
                }
                Err(e) => {
                    err = Fail::of(&e).words();
                    me.set_error(id, &err);
                }
            }
            me.store.change(|st, _, _| {
                if let Some(t) = st.tuners.iter_mut().find(|t| t.id == id) {
                    t.last_scan = Some(now());
                }
            });
            let (mut clear, mut enc, mut unk) = (0, 0, 0);
            for c in me.channel_rows(id).unwrap_or_default() {
                match c.view.security.as_str() {
                    "clear" => clear += 1,
                    "encrypted" => enc += 1,
                    _ => unk += 1,
                }
            }
            if let Some(st) = lock(&me.scans).get_mut(&id) {
                st.running = false;
                st.added = added;
                st.clear = clear;
                st.encrypted = enc;
                st.unknown = unk;
                if err.is_empty() {
                    st.percent = 100;
                    st.message.clear();
                } else {
                    st.error = err.clone();
                }
            }
            let _ = me.store.flush();
            let said = if err.is_empty() { format!("{added} new channels") } else { err.clone() };
            me.host.task_end(task, err.is_empty(), &said).await;
            if err.is_empty() {
                tracing::info!(topic = "tuner", tuner = id, added, "channel scan finished");
                me.host.channels_changed().await;
            } else {
                tracing::warn!(topic = "tuner", tuner = id, "channel scan failed: {err}");
            }
        });
        lock(&self.scan_tasks).insert(id, h);
        Ok(())
    }

    /// How a scan is going.
    pub fn scan_progress(&self, id: i64) -> ScanState {
        lock(&self.scans).get(&id).cloned().unwrap_or_default()
    }

    // ---- finding tuners ----

    /// Looks for tuners, and leaves out those already added.
    pub async fn discover(&self) -> Vec<Found> {
        let cfg = self.learn().await;
        let env = self.env("", &BTreeMap::new(), &cfg);
        let answer = tokio::time::timeout(SEARCH_LIMIT, discover(&env)).await;
        self.search_late.store(answer.is_err(), Ordering::Relaxed);
        let mut found = answer.unwrap_or_default();
        let have = self.store.with(|s, _| s.tuners.clone());
        if cfg.prefs.demo && !have.iter().any(|t| t.driver == "demo") && !found.iter().any(|f| f.driver == "demo") {
            found.push(Found {
                driver: "demo".into(),
                name: "Demo tuner (built in)".into(),
                detail: "Pretend channels and a guide made on this server, to try live TV without a tuner or the internet".into(),
                options: HashMap::from([("port".to_string(), wittytuner_core::demo::DEMO_DEFAULT_PORT.to_string())]),
            });
        }
        found
            .into_iter()
            .filter(|f| !have.iter().any(|t| t.driver == f.driver && f.options.iter().all(|(k, v)| t.options.get(k) == Some(v))))
            .collect()
    }

    /// What a search found, kept for half a minute so a page that is open doesn't search again at every draw.
    pub async fn found(&self) -> Vec<Found> {
        let _one = self.searching.lock().await;
        let demo = self.learn().await.prefs.demo;
        {
            let f = lock(&self.found);
            if f.0.is_some_and(|(t, with_demo)| with_demo == demo && t.elapsed() < Duration::from_secs(30)) {
                return f.1.clone();
            }
        }
        let list = self.discover().await;
        *lock(&self.found) = (Some((Instant::now(), demo)), list.clone());
        list
    }

    /// This machine's capture devices not yet added. Asked only when the capture step is open.
    pub async fn capture_devices(&self) -> Vec<Found> {
        let cfg = self.learn().await;
        let env = self.env("", &BTreeMap::new(), &cfg);
        let found = tokio::time::timeout(SEARCH_LIMIT, discover_capture(&env)).await.unwrap_or_default();
        let have = self.store.with(|s, _| s.tuners.clone());
        found
            .into_iter()
            .filter(|f| !have.iter().any(|t| t.driver == f.driver && f.options.iter().all(|(k, v)| t.options.get(k) == Some(v))))
            .collect()
    }

    /// Adds a capture device picked in its own step, by its key.
    pub async fn add_capture(self: &Arc<Self>, key: &str) -> Result<TunerView, Fail> {
        let pick = self
            .capture_devices()
            .await
            .into_iter()
            .find(|f| found_key(f) == key)
            .ok_or_else(|| Fail::bad("That device isn't there any more."))?;
        self.create(&pick.driver, &pick.name, pick.options.into_iter().collect(), true, 0).await
    }

    /// Adds a tuner a search found, by its key.
    pub async fn add_found(self: &Arc<Self>, key: &str) -> Result<TunerView, Fail> {
        let pick = self
            .found()
            .await
            .into_iter()
            .find(|f| found_key(f) == key)
            .ok_or_else(|| Fail::bad("That tuner isn't answering any more. Search again."))?;
        let t = self.create(&pick.driver, &pick.name, pick.options.into_iter().collect(), true, 0).await?;
        lock(&self.found).0 = None;
        Ok(t)
    }
}

/// Names a tuner a search found, so a row can add it without carrying its settings.
pub fn found_key(f: &Found) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |s: &str| {
        for b in s.bytes().chain([0]) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    feed(&f.driver);
    feed(&f.name);
    let mut o: Vec<_> = f.options.iter().collect();
    o.sort();
    for (k, v) in o {
        feed(k);
        feed(v);
    }
    format!("{h:016x}")
}

/// Options with passwords masked.
pub fn mask(driver: &str, o: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let secret = secret_fields(driver);
    o.iter().map(|(k, v)| (k.clone(), if secret.contains(k) && !v.is_empty() { MASKED.to_string() } else { v.clone() })).collect()
}

/// Channels by number (numbers first, then names).
pub fn sort_channels(rows: &mut [ChannelRow]) {
    rows.sort_by(|a, b| {
        let (x, y) = (a.view.number.parse::<f64>().ok(), b.view.number.parse::<f64>().ok());
        match (x, y) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            _ => a.view.number.cmp(&b.view.number),
        }
    });
}
