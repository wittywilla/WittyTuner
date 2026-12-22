// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Reading HLS playlists for what matters here: whether a key protects the stream, and which playlists a
//! master names. Nothing here fetches anything.

/// One attribute of an HLS tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsAttr {
    /// In capitals.
    pub key: String,
    /// Without its quotes.
    pub value: String,
    /// It had quotes.
    pub quoted: bool,
}

/// Reads `KEY=value,KEY="value, with commas"`. A value can hold words that look like another attribute,
/// such as `IV="METHOD=NONE"`, so looking for those words in the line isn't enough.
pub fn parse_hls_attrs(mut s: &str) -> Vec<HlsAttr> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start_matches([' ', '\t', ',']);
        if s.is_empty() {
            break;
        }
        let i = s.find(['=', ',']).unwrap_or(s.len());
        let key = s[..i].trim().to_uppercase();
        if i == s.len() || s.as_bytes()[i] == b',' {
            out.push(HlsAttr { key, value: String::new(), quoted: false });
            s = &s[i..];
            continue;
        }
        let j = i + 1;
        let (value, rest);
        let quoted = s.as_bytes().get(j) == Some(&b'"');
        if quoted {
            match s[j + 1..].find('"') {
                None => {
                    value = &s[j + 1..];
                    rest = "";
                }
                Some(end) => {
                    value = &s[j + 1..j + 1 + end];
                    rest = &s[j + end + 2..];
                }
            }
        } else {
            let end = s[j..].find(',').map_or(s.len(), |k| j + k);
            value = &s[j..end];
            rest = &s[end..];
        }
        out.push(HlsAttr { key, value: value.to_string(), quoted });
        s = rest;
    }
    out
}

/// Says why a key line means a stream can't be played, or "". Only `METHOD=NONE`, said plainly and with
/// nothing else claiming otherwise, means no key.
pub fn hls_key_protection(line: &str) -> String {
    let rest = line.split_once(':').map_or("", |(_, r)| r);
    let (mut none, mut encrypted, mut drm) = (false, false, false);
    for a in parse_hls_attrs(rest) {
        match a.key.as_str() {
            "METHOD" => match a.value.to_uppercase().as_str() {
                "NONE" => none = true,
                "SAMPLE-AES" | "SAMPLE-AES-CTR" | "SAMPLE-AES-CENC" => {
                    encrypted = true;
                    drm = true;
                }
                _ => encrypted = true,
            },
            "KEYFORMAT" => drm = true,
            _ => {}
        }
    }
    if none && !encrypted {
        String::new()
    } else if drm {
        "its HLS playlist uses DRM".into()
    } else {
        "its HLS playlist is encrypted".into()
    }
}

/// A playlist's lines, trimmed, however long each is: a reader with a limit stops at the first one over it,
/// and what comes after would go unread. FFmpeg ends a line at a carriage return or a NUL as well, so what
/// follows one is a line here too.
pub fn playlist_lines(b: &[u8]) -> impl Iterator<Item = String> + '_ {
    let b = b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b);
    b.split(|c| matches!(c, b'\n' | b'\r' | 0)).map(|l| String::from_utf8_lossy(l).trim().to_owned())
}

/// Says why an HLS playlist cannot be played, or "".
pub fn hls_protection(b: &[u8]) -> String {
    playlist_lines(b)
        .filter(|l| l.starts_with("#EXT-X-KEY:") || l.starts_with("#EXT-X-SESSION-KEY:"))
        .map(|l| hls_key_protection(&l))
        .find(|why| !why.is_empty())
        .unwrap_or_default()
}

/// Finds a master playlist's streams, and what its audio and subtitle renditions point at: any of them
/// could be what FFmpeg reads.
pub fn hls_variants(b: &[u8]) -> Vec<String> {
    let mut next = false;
    let mut out = Vec::new();
    for l in playlist_lines(b) {
        if l.starts_with("#EXT-X-STREAM-INF") {
            next = true;
        } else if let Some(rest) = l.strip_prefix("#EXT-X-MEDIA:") {
            for a in parse_hls_attrs(rest) {
                if a.key == "URI" && !a.value.is_empty() {
                    out.push(a.value);
                }
            }
        } else if next && !l.is_empty() && !l.starts_with('#') {
            out.push(l);
            next = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // A key is a key however its line is written. Looking for the words METHOD=NONE anywhere in the line
    // let a keyed stream through as clear, and a long line stopped the reader before it got to one.
    #[test]
    fn hls_keys_that_look_like_none() {
        let long = format!("#{}\n", "x".repeat((1 << 20) + 10));
        let locked = [
            "#EXT-X-KEY:METHOD=AES-128,URI=\"k\",IV=\"METHOD=NONE\"\n".to_string(),
            "#EXT-X-KEY:URI=\"METHOD=NONE\",METHOD=AES-128\n".to_string(),
            "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key?method=none\"\n".to_string(),
            "#EXT-X-KEY:METHOD=NONE,METHOD=AES-128,URI=\"k\"\n".to_string(),
            "#EXT-X-KEY:URI=\"k\"\n".to_string(),
            "#EXT-X-KEY:\n".to_string(),
            "#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n".to_string(),
            "  #EXT-X-KEY:METHOD=AES-128,URI=\"k\"\r\n".to_string(),
            format!("{long}#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n"),
        ];
        for l in &locked {
            let why = hls_protection(format!("#EXTM3U\n{l}#EXTINF:6,\nseg.ts\n").as_bytes());
            assert!(!why.is_empty(), "{:.60?} passed as clear", l);
        }
        for l in ["#EXT-X-KEY:METHOD=NONE\n", "#EXT-X-KEY:METHOD=\"NONE\"\n", "#EXTINF:6,METHOD=AES-128\n", "#EXT-X-MAP:URI=\"init.mp4\"\n"]
        {
            let why = hls_protection(format!("#EXTM3U\n{l}").as_bytes());
            assert_eq!(why, "", "{l:?}");
        }
        let why = hls_protection(b"#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.example\",URI=\"k\"\n");
        assert!(why.contains("DRM"), "{why:?}");
    }

    // A long line can't hide a variant from being looked at either.
    #[test]
    fn hls_variants_past_a_long_line() {
        let src = format!("#EXTM3U\n#{}\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlocked.m3u8\n", "x".repeat((1 << 20) + 10));
        assert_eq!(hls_variants(src.as_bytes()), vec!["locked.m3u8".to_string()]);
    }

    #[test]
    fn media_renditions_are_variants_too() {
        let v = hls_variants(b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n");
        assert_eq!(v, vec!["a.m3u8".to_string(), "v.m3u8".to_string()]);
    }

    proptest! {
        // However it is written, an AES key the plain reader of a line would act on isn't clear.
        #[test]
        fn hls_reading_never_panics_and_never_clears_a_plain_key(a in "\\PC{0,120}", b in "\\PC{0,120}", inject in any::<bool>()) {
            let text = if inject { format!("{a}\n#EXT-X-KEY:METHOD=AES-128\n{b}") } else { format!("{a}{b}") };
            let why = hls_protection(text.as_bytes());
            let _ = hls_variants(text.as_bytes());
            let _ = parse_hls_attrs(&text);
            if text.contains("\n#EXT-X-KEY:METHOD=AES-128\n") {
                prop_assert!(!why.is_empty(), "{text:?}");
            }
        }
    }
}
