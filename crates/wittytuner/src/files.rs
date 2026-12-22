// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Which files a page may name. The module can't tell where a request came from, so a path typed into a form
//! is read only when it is in a folder that takes access to this machine to fill: the module's own `files`
//! folder, or a folder the machine's owner named in `WMS_TUNER_FILES`. Links are followed first, so a link
//! out of such a folder leads nowhere.

use crate::fail::Fail;
use std::path::{Path, PathBuf};

/// Said whether the file is missing or merely somewhere else, so a page can't ask what is on the machine.
pub const REFUSED: &str = "that file isn't in a folder this module may read: put it in the module's \"files\" folder on the server, \
     or name its folder in WMS_TUNER_FILES there. From elsewhere, give a web address";

/// Whether a setting names a file rather than an address.
pub fn is_path(place: &str) -> bool {
    !place.is_empty() && !place.contains("://")
}

/// The real path of a file (or folder, with `folder`) inside one of `allowed`. A relative name is looked for
/// in each of them.
pub fn resolve(allowed: &[PathBuf], place: &str, folder: bool) -> Result<PathBuf, Fail> {
    let refused = || Fail::bad(REFUSED);
    // A network share is another machine's file, and even looking at it would call that machine.
    if place.starts_with("\\\\") || place.starts_with("//") || place.contains('\0') {
        return Err(refused());
    }
    let p = Path::new(place);
    let tries: Vec<PathBuf> = if p.is_absolute() { vec![p.to_owned()] } else { allowed.iter().map(|a| a.join(p)).collect() };
    for t in tries {
        let Ok(real) = std::fs::canonicalize(&t) else { continue };
        let inside = allowed.iter().filter_map(|a| std::fs::canonicalize(a).ok()).any(|a| real.starts_with(a));
        let kind = std::fs::metadata(&real).is_ok_and(|m| if folder { m.is_dir() } else { m.is_file() });
        if inside && kind {
            return Ok(plain(real));
        }
    }
    Err(refused())
}

/// Windows spells a real path `\\?\C:\...`, which FFmpeg and people don't: the ordinary spelling of the same.
fn plain(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if s.as_bytes().get(1) == Some(&b':') => PathBuf::from(s),
        _ => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_inside_the_allowed_folders_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("files");
        std::fs::create_dir_all(ok.join("sub")).unwrap();
        std::fs::write(ok.join("list.m3u"), "#EXTM3U\n").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "x").unwrap();
        let allowed = [ok.clone()];
        assert!(resolve(&allowed, "list.m3u", false).is_ok());
        assert!(resolve(&allowed, &ok.join("list.m3u").to_string_lossy(), false).is_ok());
        assert!(resolve(&allowed, "sub", true).is_ok());
        for bad in ["../secret.txt", "/etc/passwd", "//host/share/list.m3u", "\\\\host\\share\\x", "sub", "nothing.m3u"] {
            assert!(resolve(&allowed, bad, false).is_err(), "{bad}");
        }
        assert!(resolve(&[], "list.m3u", false).is_err(), "no folder, no file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("secret.txt"), ok.join("link.m3u")).unwrap();
            assert!(resolve(&allowed, "link.m3u", false).is_err(), "a link out of the folder");
        }
    }
}
