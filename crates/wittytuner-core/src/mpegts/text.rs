// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

fn clean_text(chars: impl Iterator<Item = char>) -> String {
    let mut s: String = chars.filter(|&c| c >= ' ' || c == '\n').collect();
    let keep = s.trim_end_matches([' ', '\n']).len();
    s.truncate(keep);
    s
}

fn utf16_be(b: &[u8]) -> impl Iterator<Item = char> + '_ {
    char::decode_utf16(b.as_chunks::<2>().0.iter().map(|c| (u16::from(c[0]) << 8) | u16::from(c[1]))).map(|r| r.unwrap_or('\u{fffd}'))
}

/// Decodes a DVB text field (EN 300 468 annex A). UTF-8 and the Latin-1 family are read; the default
/// table is close enough to Latin-1 for names and titles. Other character tables come through with the
/// unknown characters dropped.
pub fn dvb_text(b: &[u8]) -> String {
    let Some(&c) = b.first() else { return String::new() };
    let b = match c {
        0x15 => return clean_text(String::from_utf8_lossy(&b[1..]).chars()),
        0x10 if b.len() >= 3 => &b[3..],
        0x11 => return clean_text(utf16_be(&b[1..])),
        c if c < 0x20 => &b[1..],
        _ => b,
    };
    clean_text(b.iter().filter_map(|&c| match c {
        0x8a => Some('\n'),
        0x80..=0x9f => None,
        c => Some(char::from(c)),
    }))
}

/// Reads ATSC's multiple_string_structure: the first string, in the modes that are plain text.
/// Huffman-compressed strings need tables this reader does not carry, and give an empty result.
pub fn multiple_string(b: &[u8]) -> String {
    if b.is_empty() || b[0] == 0 || 1 + 4 > b.len() {
        return String::new();
    }
    let segs = b[4] as usize;
    let mut i = 5;
    let mut out = String::new();
    let mut k = 0;
    while k < segs && i + 3 <= b.len() {
        let (comp, mode, n) = (b[i], b[i + 1], b[i + 2] as usize);
        i += 3;
        if i + n > b.len() {
            break;
        }
        let data = &b[i..i + n];
        i += n;
        k += 1;
        if comp != 0 {
            continue;
        }
        match mode {
            0x3f => out.extend(utf16_be(data)),
            0..=0x07 | 0x09..=0x10 | 0x20..=0x27 | 0x30..=0x33 => {
                out.extend(data.iter().map(|&c| char::from_u32((u32::from(mode) << 8) | u32::from(c)).unwrap_or('\u{fffd}')));
            }
            _ => {}
        }
    }
    clean_text(out.chars())
}
