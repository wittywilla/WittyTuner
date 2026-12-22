// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What the module asks of the server and of WittyTV. Every answer is plain words (never an address, a
//! path or a login), so what fails here can be shown to a person as it is.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use witty::{
    Problem,
    host::{EmitEvent, HostClient, TaskNew, TaskPatch, TaskPatchState},
};

/// One channel id of the guide, as `tv.guide.ingest` `ids` lists it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuideId {
    /// The XMLTV channel id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Other display names, tab-separated.
    pub aliases: String,
    /// Its icon.
    pub icon: String,
    /// The tuner module's source id the guide came from.
    pub source: String,
    /// Unix seconds of the last programme's end, as text.
    pub until: String,
}

/// What `tv.guide.ingest` `put` answers on the last part.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PutAnswer {
    /// Programmes kept.
    pub programmes: i64,
    /// Tuner channel id to guide id.
    pub matched: BTreeMap<String, String>,
}

/// What the owner set for the module.
#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    /// Streams at once for a tuner that says nothing of its own.
    pub streams_at_once: i64,
    /// Hours between reads of a guide source.
    pub guide_hours: i64,
    /// The demo tuner may be added.
    pub demo: bool,
    /// Hours between reads of a playlist's or tuner's channel list; 0 is off.
    pub refresh_hours: i64,
    /// Days between health passes over a provider's channels; 0 is off.
    pub health_days: i64,
    /// Passes in a row a channel must be dead before it is hidden; 0 never hides.
    pub dead_passes: i64,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { streams_at_once: 2, guide_hours: 12, demo: false, refresh_hours: 24, health_days: 3, dead_passes: 3 }
    }
}

/// The programs the host has for this module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tools {
    /// FFmpeg.
    pub ffmpeg: Option<String>,
    /// FFprobe.
    pub ffprobe: Option<String>,
}

/// The server, as the module needs it.
#[async_trait]
pub trait Host: Send + Sync {
    /// The guide's channel ids, from WittyTV.
    async fn guide_ids(&self) -> Result<Vec<GuideId>, String>;
    /// One part of a guide.
    async fn guide_put(&self, source: &str, part: u32, last: bool, xmltv: &str) -> Result<PutAnswer, String>;
    /// A source's guide goes.
    async fn guide_forget(&self, source: &str) -> Result<(), String>;
    /// Says the channels changed, for whoever listens.
    async fn channels_changed(&self);
    /// The programs.
    async fn tools(&self) -> Tools;
    /// The owner's settings.
    async fn prefs(&self) -> Prefs;
    /// Puts a piece of work on the server's Tasks page. `None` where there is no such page.
    async fn task_start(&self, _title: &str) -> Option<String> {
        None
    }
    /// Ends it, with a line saying how.
    async fn task_end(&self, _task: Option<String>, _ok: bool, _said: &str) {}
}

/// The words for a failed host call: its title, never anything the call carried.
fn words(p: &Problem) -> String {
    if p.detail.is_empty() { p.title.clone() } else { format!("{}: {}", p.title, p.detail) }
}

/// The host, from a running module.
pub struct CxHost(pub HostClient);

#[async_trait]
impl Host for CxHost {
    async fn guide_ids(&self) -> Result<Vec<GuideId>, String> {
        let v = self.0.call_feature("tv.guide.ingest", "ids", &json!({})).await.map_err(|p| words(&p))?;
        serde_json::from_value(v).map_err(|_| "the guide's list could not be read".to_string())
    }

    async fn guide_put(&self, source: &str, part: u32, last: bool, xmltv: &str) -> Result<PutAnswer, String> {
        let body = json!({"source": source, "part": part, "last": last, "xmltv": xmltv});
        let v = self.0.call_feature("tv.guide.ingest", "put", &body).await.map_err(|p| words(&p))?;
        Ok(serde_json::from_value(v).unwrap_or_default())
    }

    async fn guide_forget(&self, source: &str) -> Result<(), String> {
        self.0.call_feature("tv.guide.ingest", "forget", &json!({"source": source})).await.map(drop).map_err(|p| words(&p))
    }

    async fn channels_changed(&self) {
        let e = EmitEvent { r#type: "channels-changed".into(), data: Value::Object(Default::default()) };
        if let Err(p) = self.0.emit_event(&e).await {
            tracing::debug!(topic = "tuner", "the channels changed, and nobody was told: {}", words(&p));
        }
    }

    async fn tools(&self) -> Tools {
        let Ok(t) = self.0.list_tools().await else { return Tools::default() };
        let find = |n: &str| t.tools.iter().find(|x| x.name == n).map(|x| x.path.clone());
        Tools { ffmpeg: find("ffmpeg"), ffprobe: find("ffprobe") }
    }

    async fn task_start(&self, title: &str) -> Option<String> {
        let t = TaskNew { title: title.into(), ..Default::default() };
        self.0.create_task(&t).await.ok().map(|t| t.id)
    }

    async fn task_end(&self, task: Option<String>, ok: bool, said: &str) {
        let Some(id) = task else { return };
        let p = TaskPatch {
            state: Some(if ok { TaskPatchState::Done } else { TaskPatchState::Failed }),
            result: Some(said.chars().take(200).collect()),
            ..Default::default()
        };
        if let Err(e) = self.0.patch_task(&id, &p).await {
            tracing::debug!(topic = "tuner", "a task couldn't be ended: {}", words(&e));
        }
    }

    async fn prefs(&self) -> Prefs {
        let mut p = Prefs::default();
        if let Ok(s) = self.0.get_settings().await {
            if let Some(n) = s.values.get("streamsAtOnce").and_then(Value::as_i64) {
                p.streams_at_once = n.clamp(1, 16);
            }
            if let Some(n) = s.values.get("guideRefreshHours").and_then(Value::as_i64) {
                p.guide_hours = n.clamp(1, 168);
            }
            if let Some(n) = s.values.get("channelRefreshHours").and_then(Value::as_i64) {
                p.refresh_hours = n.clamp(0, 168);
            }
            if let Some(n) = s.values.get("healthCheckDays").and_then(Value::as_i64) {
                p.health_days = n.clamp(0, 30);
            }
            if let Some(n) = s.values.get("hideDeadAfterPasses").and_then(Value::as_i64) {
                p.dead_passes = n.clamp(0, 20);
            }
            if let Some(b) = s.values.get("demoTuner").and_then(Value::as_bool) {
                p.demo = b;
            }
        }
        p
    }
}

/// The host, reached through the latest call's client: work that outlives a call (a scan, a guide read)
/// goes on using the module's own client of the call that last came in.
#[derive(Default)]
pub struct LiveHost(std::sync::RwLock<Option<HostClient>>);

impl LiveHost {
    /// Remembers the client of the call that just came in.
    pub fn set(&self, c: &HostClient) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(c.clone());
    }

    fn get(&self) -> Option<CxHost> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone().map(CxHost)
    }
}

const NO_HOST: &str = "the server isn't there right now";

#[async_trait]
impl Host for LiveHost {
    async fn guide_ids(&self) -> Result<Vec<GuideId>, String> {
        match self.get() {
            Some(h) => h.guide_ids().await,
            None => Err(NO_HOST.into()),
        }
    }
    async fn guide_put(&self, source: &str, part: u32, last: bool, xmltv: &str) -> Result<PutAnswer, String> {
        match self.get() {
            Some(h) => h.guide_put(source, part, last, xmltv).await,
            None => Err(NO_HOST.into()),
        }
    }
    async fn guide_forget(&self, source: &str) -> Result<(), String> {
        match self.get() {
            Some(h) => h.guide_forget(source).await,
            None => Err(NO_HOST.into()),
        }
    }
    async fn channels_changed(&self) {
        if let Some(h) = self.get() {
            h.channels_changed().await;
        }
    }
    async fn tools(&self) -> Tools {
        match self.get() {
            Some(h) => h.tools().await,
            None => Tools::default(),
        }
    }
    async fn task_start(&self, title: &str) -> Option<String> {
        match self.get() {
            Some(h) => h.task_start(title).await,
            None => None,
        }
    }
    async fn task_end(&self, task: Option<String>, ok: bool, said: &str) {
        if let Some(h) = self.get() {
            h.task_end(task, ok, said).await;
        }
    }
    async fn prefs(&self) -> Prefs {
        match self.get() {
            Some(h) => h.prefs().await,
            None => Prefs::default(),
        }
    }
}
