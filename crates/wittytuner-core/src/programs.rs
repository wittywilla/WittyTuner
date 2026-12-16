// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! How drivers start helper programs (FFmpeg, a custom command, device listers). The host decides how a
//! process is prepared (hiding console windows, a sandbox, the `programs` capability); drivers only ask.

use tokio::process::Command;

/// What a driver gets from its host to run programs.
pub trait Programs: Send + Sync {
    /// The path of FFmpeg, if there is one.
    fn ffmpeg(&self) -> Option<&str>;
    /// A process ready to be configured and spawned. The host hides console windows and so on here.
    /// The returned command must have `kill_on_drop(true)` set by the caller when it streams.
    fn command(&self, program: &str, args: &[String]) -> Command;
}

/// Runs programs straight from this machine, with the given FFmpeg (if any).
#[derive(Debug, Clone, Default)]
pub struct SystemPrograms {
    /// The FFmpeg to use.
    pub ffmpeg: Option<String>,
}

impl Programs for SystemPrograms {
    fn ffmpeg(&self) -> Option<&str> {
        self.ffmpeg.as_deref().filter(|s| !s.is_empty())
    }
    fn command(&self, program: &str, args: &[String]) -> Command {
        let mut c = Command::new(program);
        c.args(args);
        #[cfg(windows)]
        {
            // No console window flashing up for a helper.
            c.creation_flags(0x0800_0000);
        }
        c
    }
}
