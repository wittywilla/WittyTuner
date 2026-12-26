// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The module's own routes (api.json): what the tuner pages and the setup call as the person looking.
//! Adding and changing tuners is for administrators; the stream route is host-only.

use crate::{
    fail::Fail,
    host::LiveHost,
    manager::{Manager, TunerView},
    store::Store,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use witty::{
    Cx, Problem,
    module::{CheckResult, JobRun, JobRunWhy, Uninstall},
    web::{Body, Json, Path, Query, Response, Router, StatusCode, delete, get, header, post, put},
};

static APP: OnceLock<Arc<Manager>> = OnceLock::new();
static HOST: OnceLock<Arc<LiveHost>> = OnceLock::new();

/// The module's state, made the first time something needs it.
pub fn app(cx: Option<&Cx>) -> Result<Arc<Manager>, Problem> {
    let live = HOST.get_or_init(Arc::default).clone();
    if let Some(cx) = cx {
        live.set(cx.host_as_module());
    }
    if let Some(a) = APP.get() {
        return Ok(a.clone());
    }
    let dir = witty::data().ok_or_else(|| Problem::new(503, "unavailable", "Its data isn't reachable", "the module has no data folder"))?;
    let store = Store::open(Some(dir)).map_err(|e| Problem::new(503, "unavailable", "Its data can't be opened", e.to_string()))?;
    let allow = std::env::var("WMS_TUNER_COMMANDS").is_ok_and(|v| v == "1");
    Ok(APP
        .get_or_init(|| {
            let a = Manager::new(store, live, allow);
            if let Some(more) = std::env::var_os("WMS_TUNER_FILES") {
                a.allow_folders(std::env::split_paths(&more));
            }
            let started = a.clone();
            tokio::spawn(async move { started.start_saved().await });
            a
        })
        .clone())
}

/// Whether anything is going on that nobody is waiting for.
pub fn busy() -> bool {
    APP.get().is_some_and(|a| a.busy())
}

/// Administrators only.
pub(crate) fn admin(cx: &Cx) -> Result<(), Problem> {
    match cx.person() {
        Some(p) if p.admin => Ok(()),
        Some(_) => Err(Problem::new(403, "forbidden", "Administrators only", "")),
        None => Err(Problem::new(401, "unauthorized", "Sign in first", "")),
    }
}

type Reply = Result<Json<Value>, Problem>;

fn ok<T: serde::Serialize>(v: &T) -> Reply {
    Ok(Json(serde_json::to_value(v).unwrap_or(Value::Null)))
}

fn done() -> Reply {
    Ok(Json(json!({"ok": true})))
}

async fn drivers(cx: Cx) -> Reply {
    ok(&app(Some(&cx))?.drivers().await)
}

async fn discover(cx: Cx) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.found().await)
}

async fn encrypted_help() -> Reply {
    ok(&crate::help::encrypted_help())
}

async fn tuners(cx: Cx) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.tuners())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TunerBody {
    driver: String,
    name: Option<String>,
    options: Option<BTreeMap<String, String>>,
    enabled: Option<bool>,
    max_streams: Option<i64>,
}

async fn add_tuner(cx: Cx, Json(b): Json<TunerBody>) -> Result<(StatusCode, Json<TunerView>), Problem> {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    let t = a
        .create(
            &b.driver,
            b.name.as_deref().unwrap_or(""),
            b.options.unwrap_or_default(),
            b.enabled.unwrap_or(true),
            b.max_streams.unwrap_or(0),
        )
        .await?;
    Ok((StatusCode::CREATED, Json(t)))
}

async fn add_tuner_of(cx: Cx, Path(driver): Path<String>, Json(b): Json<TunerBody>) -> Result<(StatusCode, Json<TunerView>), Problem> {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    let name = b.name.unwrap_or_default();
    // A form says what was wrong and what might help, as the check does, not only that it failed.
    match a.create(&driver, &name, b.options.unwrap_or_default(), b.enabled.unwrap_or(true), b.max_streams.unwrap_or(0)).await {
        Ok(t) => Ok((StatusCode::CREATED, Json(t))),
        Err(f @ Fail::Bad(_)) if !name.trim().is_empty() => {
            let p = crate::check::check_problem(&driver, &f, true);
            let base = f.problem();
            let mut problem = Problem::new(base.status, &base.code, &p.message, p.message.clone());
            if !p.hint.is_empty() {
                problem = problem.fix(p.hint);
            }
            Err(problem)
        }
        Err(f) => Err(f.into()),
    }
}

async fn enable_one(cx: Cx, Path(id): Path<i64>, Json(b): Json<Enable>) -> Reply {
    bulk(cx, Json(Enable { ids: vec![id], enabled: b.enabled })).await
}

async fn tuner(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.tuner(id)?)
}

async fn change_tuner(cx: Cx, Path(id): Path<i64>, Json(b): Json<TunerBody>) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.update(id, b.name.as_deref(), b.options, b.enabled, b.max_streams).await?)
}

async fn remove_tuner(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    app(Some(&cx))?.delete(id).await?;
    done()
}

async fn check_source(cx: Cx, Json(b): Json<TunerBody>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    let opts = b.options.unwrap_or_default();
    match a.check(&b.driver, b.name.as_deref().unwrap_or(""), &opts).await {
        Ok(info) => ok(&json!({"ok": true, "info": info})),
        Err((f, settings)) => ok(&json!({"ok": false, "problem": crate::check::check_problem(&b.driver, &f, settings)})),
    }
}

async fn refresh(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    a.refresh(id).await?;
    ok(&a.tuner(id)?)
}

/// A JSON body that may be left out: no body is the default. (The SDK's `Json` insists on a JSON content type.)
async fn optional_json<T: serde::de::DeserializeOwned + Default>(body: Body) -> Result<T, Problem> {
    use futures_util::StreamExt;
    const MAX: usize = 64 * 1024;
    let mut bytes = Vec::new();
    let mut s = body.into_data_stream();
    while let Some(chunk) = s.next().await {
        let chunk = chunk.map_err(|e| Problem::mismatch(format!("the body couldn't be read: {e}")))?;
        if bytes.len() + chunk.len() > MAX {
            return Err(Problem::mismatch("the body is too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes).map_err(|e| Problem::mismatch(format!("the body isn't what this route takes: {e}")))
}

async fn start_scan(cx: Cx, Path(id): Path<i64>, body: Body) -> Reply {
    admin(&cx)?;
    let body: Value = optional_json(body).await?;
    let source = body.get("source").and_then(Value::as_str).map(str::to_owned).unwrap_or_default();
    let a = app(Some(&cx))?;
    a.start_scan(id, &source).await?;
    ok(&a.scan_progress(id))
}

async fn scan(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    a.tuner_rec(id)?;
    ok(&a.scan_progress(id))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ChannelQuery {
    channel: i64,
}

async fn test(cx: Cx, Path(id): Path<i64>, body: Body) -> Reply {
    admin(&cx)?;
    let body: ChannelQuery = optional_json(body).await?;
    let a = app(Some(&cx))?;
    let r = a.test_channel(id, body.channel).await?;
    crate::manager::lock(&a.tries).insert(id, r.clone());
    ok(&r)
}

async fn channels(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.channel_rows(id)?)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Enable {
    ids: Vec<i64>,
    enabled: bool,
}

async fn bulk(cx: Cx, Json(b): Json<Enable>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    let n = a.set_enabled(&b.ids, b.enabled);
    a.host.channels_changed().await;
    ok(&json!({"changed": n}))
}

async fn enable_all(cx: Cx, Path(id): Path<i64>, Json(b): Json<Enable>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    a.set_all_enabled(id, b.enabled)?;
    a.host.channels_changed().await;
    done()
}

async fn check_channel(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    // Asked by hand, a channel that was once seen to be encrypted is looked at afresh.
    a.forget_encrypted(id);
    let r = a.check_channel(id).await;
    match r {
        Ok(()) => ok(&json!({"ok": true})),
        Err(f) => ok(&json!({"ok": false, "message": f.words()})),
    }
}

async fn start_health(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.start_health(id)?)
}

async fn health(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    a.tuner_rec(id)?;
    let mut v = serde_json::to_value(a.health_of(id).unwrap_or_default()).unwrap_or_default();
    v["channels"] = json!(a.channel_states(id)?);
    ok(&v)
}

async fn stop_health(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    app(Some(&cx))?.stop_health(id);
    done()
}

async fn duplicates(cx: Cx) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.duplicates())
}

async fn add_found(cx: Cx, Path(key): Path<String>) -> Result<(StatusCode, Json<TunerView>), Problem> {
    admin(&cx)?;
    Ok((StatusCode::CREATED, Json(app(Some(&cx))?.add_found(&key).await?)))
}

async fn guides(cx: Cx) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.guides().await)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GuideBody {
    name: String,
    place: String,
}

async fn add_guide(cx: Cx, Json(b): Json<GuideBody>) -> Result<(StatusCode, Json<crate::guide::GuideView>), Problem> {
    admin(&cx)?;
    Ok((StatusCode::CREATED, Json(app(Some(&cx))?.add_guide(&b.name, &b.place)?)))
}

async fn remove_guide(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    app(Some(&cx))?.delete_guide(id).await?;
    done()
}

async fn refresh_guide(cx: Cx, Path(id): Path<i64>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    a.fetch_guide(id).await?;
    done()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Search {
    q: String,
    all: bool,
    limit: Option<usize>,
}

async fn review(cx: Cx, Query(q): Query<Search>) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.review(q.all, q.limit.unwrap_or(200).min(1000)).await?)
}

async fn search(cx: Cx, Query(q): Query<Search>) -> Reply {
    admin(&cx)?;
    ok(&app(Some(&cx))?.guide_search(&q.q).await?)
}

async fn guide_ids(cx: Cx) -> Reply {
    admin(&cx)?;
    let g = app(Some(&cx))?.guide_index().await?;
    ok(&g.list)
}

async fn automatch(cx: Cx) -> Reply {
    admin(&cx)?;
    ok(&json!({"changed": app(Some(&cx))?.auto_match().await?}))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Pick {
    epg: String,
}

async fn set_match(cx: Cx, Path(id): Path<i64>, Json(b): Json<Pick>) -> Reply {
    admin(&cx)?;
    let a = app(Some(&cx))?;
    a.set_match(id, &b.epg)?;
    a.host.channels_changed().await;
    done()
}

/// The stream of an opened channel: host-only, read once.
async fn stream(Path(slot): Path<String>) -> Result<Response, Problem> {
    let a = app(None)?;
    let body: Body = a.stream_body(&slot)?;
    let mut r = Response::new(body);
    r.headers_mut().insert(header::CONTENT_TYPE, "video/mp2t".parse().expect("a header value"));
    r.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().expect("a header value"));
    Ok(r)
}

/// The routes, as api.json names them.
pub fn router() -> Router {
    Router::new()
        .route("/help/encrypted", get(encrypted_help))
        .route("/drivers", get(drivers))
        .route("/discover", get(discover))
        .route("/found/{key}", post(add_found))
        .route("/tuners", get(tuners).post(add_tuner))
        .route("/tuners/check", post(check_source))
        .route("/tuners/new/{driver}", post(add_tuner_of))
        .route("/tuners/{id}", get(tuner).put(change_tuner).delete(remove_tuner))
        .route("/tuners/{id}/refresh", post(refresh))
        .route("/tuners/{id}/scan", get(scan).post(start_scan))
        .route("/tuners/{id}/test", post(test))
        .route("/tuners/{id}/channels", get(channels))
        .route("/tuners/{id}/channels/enabled", put(enable_all))
        .route("/tuners/{id}/health", get(health).post(start_health).delete(stop_health))
        .route("/channels/enabled", put(bulk))
        .route("/channels/{id}/enabled", put(enable_one))
        .route("/channels/{id}/check", post(check_channel))
        .route("/channels/{id}/guide", put(set_match))
        .route("/channels/{id}/live.m3u8", get(crate::watch::playlist))
        .route("/duplicates", get(duplicates))
        .route("/guides", get(guides).post(add_guide))
        .route("/guides/review", get(review))
        .route("/guides/ids", get(guide_ids))
        .route("/guides/search", get(search))
        .route("/guides/automatch", post(automatch))
        .route("/guides/{id}", delete(remove_guide))
        .route("/guides/{id}/refresh", post(refresh_guide))
        .route("/stream/{slot}", get(stream))
}

/// The guide-refresh job: reads the sources that are due, then lets the process rest.
pub async fn guide_job(cx: Cx, _run: JobRun) -> Result<(), Problem> {
    app(Some(&cx))?.refresh_due().await;
    Ok(())
}

/// The channels-refresh job: reads the channel lists that are stale, then lets the process rest.
pub async fn refresh_job(cx: Cx, run: JobRun) -> Result<(), Problem> {
    let a = app(Some(&cx))?;
    let p = a.learn().await.prefs;
    a.refresh_stale(p.refresh_hours, run.why == JobRunWhy::Hand).await;
    Ok(())
}

/// The channels-health job: a light pass over the providers' channels that are due.
pub async fn health_job(cx: Cx, run: JobRun) -> Result<(), Problem> {
    let a = app(Some(&cx))?;
    let p = a.learn().await.prefs;
    a.health_pass(p.health_days, p.dead_passes, run.why == JobRunWhy::Hand).await;
    Ok(())
}

/// The `channels` check of the administrator's diagnostics.
pub async fn doctor(cx: Cx) -> Result<CheckResult, Problem> {
    Ok(app(Some(&cx))?.doctor())
}

/// The module is going: every stream ends, and what the module kept is erased unless the owner keeps it.
pub async fn uninstall(cx: Cx, u: Uninstall) -> Result<(), Problem> {
    let a = app(Some(&cx))?;
    a.close().await;
    if u.remove_data {
        let _ = a.store.erase();
    }
    Ok(())
}

/// Writes what is kept, and takes no more until the process stops.
pub async fn quiesce(_cx: Cx) -> Result<(), Problem> {
    if let Some(a) = APP.get() {
        let _ = a.store.flush();
    }
    Ok(())
}
