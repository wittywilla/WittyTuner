// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What encrypted channels are and what someone can do about them. It comes from the module so that every
//! app says the same thing. It says only what was checked, and when; it names no product.

use serde::{Deserialize, Serialize};

/// One part of the help page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    /// Its heading.
    pub heading: String,
    /// Paragraphs.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub paragraphs: Vec<String>,
    /// A list.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub bullets: Vec<String>,
}

/// The page behind "Encrypted: can't be played here".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Help {
    /// Its title.
    pub title: String,
    /// Its parts.
    pub sections: Vec<Section>,
    /// When what it says was last checked.
    pub checked: String,
    /// A last word.
    pub note: String,
}

/// When the notes were last checked.
pub const CHECKED: &str = "2026-12-17";

fn s(heading: &str, paragraphs: &[&str], bullets: &[&str]) -> Section {
    Section {
        heading: heading.into(),
        paragraphs: paragraphs.iter().map(|x| (*x).into()).collect(),
        bullets: bullets.iter().map(|x| (*x).into()).collect(),
    }
}

/// The help page's content.
pub fn encrypted_help() -> Help {
    Help {
        title: "Encrypted channels".into(),
        sections: vec![
            s(
                "What it means",
                &[
                    "Some broadcasters encrypt their channels. The signal reaches your antenna or cable as usual, but only a device licensed for that encryption can turn it into a picture. Many ATSC 3.0 (NextGen TV) stations in the US do this, as do pay-TV channels and some internet streams.",
                    "When a channel says \u{201c}Encrypted: can't be played here\u{201d}, nothing is wrong with your antenna, tuner or setup. The channel is simply protected.",
                ],
                &[],
            ),
            s(
                "Why WittyMediaServer can't play it",
                &["WittyMediaServer isn't a device licensed to decrypt broadcasts, and it doesn't decrypt or bypass protection of any kind. It doesn't extract keys from a device, imitate a certified player, or capture protected (HDCP) HDMI. There is no setting or add-on that changes this."],
                &[],
            ),
            s(
                "What you can do",
                &[],
                &[
                    "Watch a clear version of the station. Many stations also air on ATSC 1.0 or another unencrypted source. If one of your tuners or playlists has the same station, the guide offers it beside the encrypted channel.",
                    "Use a licensed device or app that is certified for encrypted channels to watch that channel.",
                    "Bring in what a licensed device itself offers to home media servers. If a device documents a network tuner protocol, an HTTP or HLS stream, or a folder of exported files, add it here like any other source. If the stream can be played, it plays. If it is still encrypted when it reaches this server, it shows this same label.",
                ],
            ),
            s(
                "What to look for in a device",
                &[],
                &[
                    "An ATSC 3.0 tuner, if the station is on ATSC 3.0.",
                    "Certification for encrypted channels, stated by the maker. In the US this is the ATSC 3.0 Security Authority (A3SA) scheme.",
                    "For use with this server: a documented network stream or home-media-server export, stated by the maker, that works for the channels you want. Check that it covers encrypted channels specifically. Many devices only pass those to their own apps.",
                    "Any limits on recording. Broadcasters can restrict recording, and encrypted recordings may play only on the device that made them. This server honours any limit a device reports.",
                ],
            ),
        ],
        checked: CHECKED.into(),
        note: "This page says only what its makers' own documents say, and names no product. Check with a maker before buying: support changes.".into(),
    }
}
