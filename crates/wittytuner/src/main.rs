// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! WittyTuner, a module for WittyMediaServer (module API 7): the live TV tuners and playlists, and their
//! channels. WittyTV watches, records and shows them through `tv.tuner`, and takes the guide this module
//! reads through `tv.guide.ingest`. Idle costs nothing: no timer runs when nothing is tuned.

mod admin;
mod alternatives;
mod check;
mod commands;
mod fail;
mod feature;
mod files;
mod guide;
mod health;
mod help;
mod host;
mod manager;
mod routes;
mod schedule;
mod share;
mod sources;
mod store;
mod stream;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_beyond;
#[cfg(test)]
mod tests_host;
#[cfg(test)]
mod tests_live;
#[cfg(test)]
mod tests_playing;

/// The module: what `main` runs, and what the host test runs as its child.
fn module() -> witty::Module {
    let src = |name: &'static str| move |cx, req| sources::source(cx, name, req);
    let n = feature::NAME;
    let cmd = |name: &'static str| move |cx, req| commands::run(cx, name, req);
    let m = witty::Module::new()
        .routes(routes::router())
        .busy(routes::busy)
        .source(sources::TUNERS, src(sources::TUNERS))
        .source(sources::FOUND, src(sources::FOUND))
        .source(sources::DRIVERS, src(sources::DRIVERS))
        .source(sources::ADD, src(sources::ADD))
        .source(sources::EDIT, src(sources::EDIT))
        .source(sources::TUNER, src(sources::TUNER))
        .source(sources::CHANNELS, src(sources::CHANNELS))
        .source(sources::GUIDES, src(sources::GUIDES))
        .source(sources::REVIEW, src(sources::REVIEW))
        .source(sources::HELP, src(sources::HELP))
        .source(sources::OVERVIEW, src(sources::OVERVIEW))
        .source(sources::FILTERS, src(sources::FILTERS))
        .source(sources::FACET, src(sources::FACET))
        .source(sources::SETUP_TUNERS, src(sources::SETUP_TUNERS))
        .source(sources::SETUP_CHANNELS, src(sources::SETUP_CHANNELS))
        .source(sources::SETUP_TRY, src(sources::SETUP_TRY))
        .source(sources::SETUP_NAV, src(sources::SETUP_NAV))
        .source(sources::GUIDE_FORM, src(sources::GUIDE_FORM))
        .feature(n, "channels", feature::channels)
        .feature(n, "open", feature::open)
        .feature(n, "release", feature::release)
        .feature(n, "recheck", feature::recheck)
        .feature(n, "note", feature::note)
        .feature(n, "status", feature::status)
        .job("guide-refresh", routes::guide_job)
        .job("channels-refresh", routes::refresh_job)
        .job("channels-health", routes::health_job)
        .check("channels", routes::doctor)
        .quiesce(routes::quiesce)
        .uninstall(routes::uninstall);
    commands::NAMES.into_iter().fold(m, |m, name| m.command(name, cmd(name)))
}

// One thread is enough for work that is mostly waiting, and it keeps the module small.
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    wittytuner_core::tls::install();
    module().run().await
}
