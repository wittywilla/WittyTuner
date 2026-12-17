// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The server passes on to the service only what integration.json declares, so a path the web part asks for
//! that isn't there is a 404 in a running server and nowhere else: it type-checks, builds and passes every
//! other test. Every call the web part makes is checked here against the declared paths and methods.
//! (Port of webpaths_test.go. It looks for integration.json and web/app two levels above this crate, and
//! says so and passes when they aren't there.)
#![allow(missing_docs)]

use std::path::{Path, PathBuf};

use regex::Regex;

fn declared(http: &[(String, Vec<String>)], method: &str, path: &str) -> bool {
    let want: Vec<&str> = path.trim_matches('/').split('/').collect();
    http.iter().any(|(p, methods)| {
        let have: Vec<&str> = p.trim_matches('/').split('/').collect();
        have.len() == want.len()
            && methods.iter().any(|m| m == method)
            && have.iter().zip(&want).all(|(h, w)| {
                let wild = h.starts_with('{');
                // A part filled in by the page (${id}) needs a {name} there; a fixed part may be either, as
                // /tuners/check sits beside /tuners/{id}.
                wild || (*w != "{}" && w == h)
            })
    })
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n != "node_modules") {
                sources(&p, out);
            }
        } else if p.extension().is_some_and(|x| x == "ts" || x == "tsx") {
            out.push(p);
        }
    }
}

#[test]
fn web_part_asks_only_for_declared_paths() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let Ok(raw) = std::fs::read_to_string(root.join("integration.json")) else {
        eprintln!("no integration.json next to the workspace: nothing to check");
        return;
    };
    let integ: serde_json::Value = serde_json::from_str(&raw).expect("integration.json is JSON");
    let http: Vec<(String, Vec<String>)> = integ["http"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|h| {
                    (
                        h["path"].as_str().unwrap_or("").to_string(),
                        h["methods"]
                            .as_array()
                            .map(|m| m.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                            .unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut files = Vec::new();
    sources(&root.join("web/app"), &mut files);
    if files.is_empty() {
        eprintln!("no web/app next to the workspace: nothing to check");
        return;
    }
    let call = Regex::new(
        "api\\.(get|post|put|del|delete|patch)\\s*(?:<[^(]*?>)?\\(\\s*(?:T\\s*\\+\\s*['\"`]([^'\"`]*)['\"`]|`\\$\\{T\\}([^`]*)`)",
    )
    .unwrap();
    let hole = Regex::new(r"\$\{[^}]*\}").unwrap();
    let mut calls = 0;
    let mut missing = Vec::new();
    for f in &files {
        let src = std::fs::read_to_string(f).unwrap();
        for m in call.captures_iter(&src) {
            let method = match m[1].to_uppercase().as_str() {
                "DEL" => "DELETE".to_string(),
                x => x.to_string(),
            };
            let path = format!("{}{}", m.get(2).map_or("", |x| x.as_str()), m.get(3).map_or("", |x| x.as_str()));
            let path = hole.replace_all(path.split('?').next().unwrap_or(""), "{}").to_string();
            calls += 1;
            if !declared(&http, &method, &path) {
                missing.push(format!("{}: {method} {path} isn't in integration.json, so the server answers 404", f.display()));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
    // Fewer than this means the pattern above stopped seeing the calls, not that they went.
    assert!(calls >= 30, "only {calls} calls found in web/app; the pattern no longer matches how the web part calls the service");
}
