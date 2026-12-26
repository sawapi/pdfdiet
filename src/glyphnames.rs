//! Names of glyphs, and the characters they stand for.
//!
//! The names are those of the Adobe Glyph List that the Latin encodings of PDF
//! and the Macintosh glyph order of TrueType's `post` table have.

use crate::type1::STANDARD_NAMES;

/// Glyphs 3 to 97 of the Macintosh order: the characters 0x20 to 0x7E.
#[rustfmt::skip]
const ASCII: [&str; 95] = [
    "space", "exclam", "quotedbl", "numbersign", "dollar", "percent", "ampersand", "quotesingle",
    "parenleft", "parenright", "asterisk", "plus", "comma", "hyphen", "period", "slash", "zero",
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "colon", "semicolon",
    "less", "equal", "greater", "question", "at", "A", "B", "C", "D", "E", "F", "G", "H", "I",
    "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
    "bracketleft", "backslash", "bracketright", "asciicircum", "underscore", "grave", "a", "b",
    "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u",
    "v", "w", "x", "y", "z", "braceleft", "bar", "braceright", "asciitilde",
];

/// Glyphs 98 to 257 of the Macintosh order. The first 128 are also the codes
/// 0x80 to 0xFF of the Macintosh character set.
#[rustfmt::skip]
const MAC: [(&str, u16); 160] = [
    ("Adieresis", 0x00C4), ("Aring", 0x00C5), ("Ccedilla", 0x00C7), ("Eacute", 0x00C9),
    ("Ntilde", 0x00D1), ("Odieresis", 0x00D6), ("Udieresis", 0x00DC), ("aacute", 0x00E1),
    ("agrave", 0x00E0), ("acircumflex", 0x00E2), ("adieresis", 0x00E4), ("atilde", 0x00E3),
    ("aring", 0x00E5), ("ccedilla", 0x00E7), ("eacute", 0x00E9), ("egrave", 0x00E8),
    ("ecircumflex", 0x00EA), ("edieresis", 0x00EB), ("iacute", 0x00ED), ("igrave", 0x00EC),
    ("icircumflex", 0x00EE), ("idieresis", 0x00EF), ("ntilde", 0x00F1), ("oacute", 0x00F3),
    ("ograve", 0x00F2), ("ocircumflex", 0x00F4), ("odieresis", 0x00F6), ("otilde", 0x00F5),
    ("uacute", 0x00FA), ("ugrave", 0x00F9), ("ucircumflex", 0x00FB), ("udieresis", 0x00FC),
    ("dagger", 0x2020), ("degree", 0x00B0), ("cent", 0x00A2), ("sterling", 0x00A3),
    ("section", 0x00A7), ("bullet", 0x2022), ("paragraph", 0x00B6), ("germandbls", 0x00DF),
    ("registered", 0x00AE), ("copyright", 0x00A9), ("trademark", 0x2122), ("acute", 0x00B4),
    ("dieresis", 0x00A8), ("notequal", 0x2260), ("AE", 0x00C6), ("Oslash", 0x00D8),
    ("infinity", 0x221E), ("plusminus", 0x00B1), ("lessequal", 0x2264), ("greaterequal", 0x2265),
    ("yen", 0x00A5), ("mu", 0x00B5), ("partialdiff", 0x2202), ("summation", 0x2211),
    ("product", 0x220F), ("pi", 0x03C0), ("integral", 0x222B), ("ordfeminine", 0x00AA),
    ("ordmasculine", 0x00BA), ("Omega", 0x2126), ("ae", 0x00E6), ("oslash", 0x00F8),
    ("questiondown", 0x00BF), ("exclamdown", 0x00A1), ("logicalnot", 0x00AC), ("radical", 0x221A),
    ("florin", 0x0192), ("approxequal", 0x2248), ("Delta", 0x2206), ("guillemotleft", 0x00AB),
    ("guillemotright", 0x00BB), ("ellipsis", 0x2026), ("nonbreakingspace", 0x00A0),
    ("Agrave", 0x00C0), ("Atilde", 0x00C3), ("Otilde", 0x00D5), ("OE", 0x0152), ("oe", 0x0153),
    ("endash", 0x2013), ("emdash", 0x2014), ("quotedblleft", 0x201C), ("quotedblright", 0x201D),
    ("quoteleft", 0x2018), ("quoteright", 0x2019), ("divide", 0x00F7), ("lozenge", 0x25CA),
    ("ydieresis", 0x00FF), ("Ydieresis", 0x0178), ("fraction", 0x2044), ("currency", 0x00A4),
    ("guilsinglleft", 0x2039), ("guilsinglright", 0x203A), ("fi", 0xFB01), ("fl", 0xFB02),
    ("daggerdbl", 0x2021), ("periodcentered", 0x00B7), ("quotesinglbase", 0x201A),
    ("quotedblbase", 0x201E), ("perthousand", 0x2030), ("Acircumflex", 0x00C2),
    ("Ecircumflex", 0x00CA), ("Aacute", 0x00C1), ("Edieresis", 0x00CB), ("Egrave", 0x00C8),
    ("Iacute", 0x00CD), ("Icircumflex", 0x00CE), ("Idieresis", 0x00CF), ("Igrave", 0x00CC),
    ("Oacute", 0x00D3), ("Ocircumflex", 0x00D4), ("apple", 0xF8FF), ("Ograve", 0x00D2),
    ("Uacute", 0x00DA), ("Ucircumflex", 0x00DB), ("Ugrave", 0x00D9), ("dotlessi", 0x0131),
    ("circumflex", 0x02C6), ("tilde", 0x02DC), ("macron", 0x00AF), ("breve", 0x02D8),
    ("dotaccent", 0x02D9), ("ring", 0x02DA), ("cedilla", 0x00B8), ("hungarumlaut", 0x02DD),
    ("ogonek", 0x02DB), ("caron", 0x02C7), ("Lslash", 0x0141), ("lslash", 0x0142),
    ("Scaron", 0x0160), ("scaron", 0x0161), ("Zcaron", 0x017D), ("zcaron", 0x017E),
    ("brokenbar", 0x00A6), ("Eth", 0x00D0), ("eth", 0x00F0), ("Yacute", 0x00DD),
    ("yacute", 0x00FD), ("Thorn", 0x00DE), ("thorn", 0x00FE), ("minus", 0x2212),
    ("multiply", 0x00D7), ("onesuperior", 0x00B9), ("twosuperior", 0x00B2),
    ("threesuperior", 0x00B3), ("onehalf", 0x00BD), ("onequarter", 0x00BC),
    ("threequarters", 0x00BE), ("franc", 0x20A3), ("Gbreve", 0x011E), ("gbreve", 0x011F),
    ("Idotaccent", 0x0130), ("Scedilla", 0x015E), ("scedilla", 0x015F), ("Cacute", 0x0106),
    ("cacute", 0x0107), ("Ccaron", 0x010C), ("ccaron", 0x010D), ("dcroat", 0x0111),
];

/// The name of a glyph of the Macintosh order.
pub(crate) fn mac_name(glyph: usize) -> Option<&'static str> {
    match glyph {
        0 => Some(".notdef"),
        3..=97 => Some(ASCII[glyph - 3]),
        _ => MAC.get(glyph.checked_sub(98)?).map(|&(name, _)| name),
    }
}

/// The character of a glyph name; None if it is not beyond doubt.
pub(crate) fn unicode(name: &[u8]) -> Option<u16> {
    let hex = name
        .strip_prefix(b"uni")
        .or_else(|| name.strip_prefix(b"u"))
        .filter(|h| h.len() == 4 && h.iter().all(u8::is_ascii_hexdigit));
    if let Some(hex) = hex {
        return u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok();
    }
    if name == b"Euro" {
        return Some(0x20AC);
    }
    if let Some(i) = ASCII.iter().position(|n| n.as_bytes() == name) {
        return Some(0x20 + i as u16);
    }
    let found = MAC.iter().find(|(n, _)| n.as_bytes() == name);
    found.map(|&(_, unicode)| unicode)
}

/// The character of a code in the Macintosh character set.
pub(crate) fn mac_roman(code: u8) -> Option<u16> {
    match code {
        0x20..=0x7E => Some(code as u16),
        0x80.. => Some(MAC[code as usize - 0x80].1),
        _ => None,
    }
}

/// The code of a character in the Macintosh character set.
pub(crate) fn mac_code(unicode: u16) -> Option<u8> {
    (0..=255).find(|&code| mac_roman(code) == Some(unicode))
}

/// The character of a code in StandardEncoding.
pub(crate) fn standard(code: u8) -> Option<u16> {
    // The names in the order of their codes, which have gaps.
    const RUNS: [(u8, u8); 14] = [
        (0x20, 0x7E),
        (0xA1, 0xAF),
        (0xB1, 0xB4),
        (0xB6, 0xBD),
        (0xBF, 0xBF),
        (0xC1, 0xC8),
        (0xCA, 0xCB),
        (0xCD, 0xD0),
        (0xE1, 0xE1),
        (0xE3, 0xE3),
        (0xE8, 0xEB),
        (0xF1, 0xF1),
        (0xF5, 0xF5),
        (0xF8, 0xFB),
    ];
    let mut before = 0;
    for (first, last) in RUNS {
        if (first..=last).contains(&code) {
            return unicode(STANDARD_NAMES[before + (code - first) as usize].as_bytes());
        }
        before += (last - first) as usize + 1;
    }
    None
}

/// WinAnsiEncoding (CP1252). Codes above 0x20 that are not in use stand for a
/// bullet.
pub(crate) fn win_ansi(code: u8) -> Option<u16> {
    const FROM_0X80: [u16; 32] = [
        0x20AC, 0x2022, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, // 0x80
        0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x2022, 0x017D, 0x2022, // 0x88
        0x2022, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, // 0x90
        0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x2022, 0x017E, 0x0178, // 0x98
    ];
    match code {
        0..=0x1F => None,
        0x7F => Some(0x2022),
        0x80..=0x9F => Some(FROM_0X80[code as usize - 0x80]),
        _ => Some(code as u16),
    }
}

/// `unicode` and the characters that have the same glyph name or, in older
/// fonts and viewers, stand in for it.
pub(crate) fn alike(unicode: u16) -> impl Iterator<Item = u16> {
    const ALIKE: [&[u16]; 8] = [
        &[0x002D, 0x00AD, 0x2010],
        &[0x00A4, 0x20AC], // code 0xDB of the Macintosh changed its meaning
        &[0x00AF, 0x02C9],
        &[0x00B5, 0x03BC],
        &[0x00B7, 0x2219],
        &[0x2044, 0x2215],
        &[0x2126, 0x03A9],
        &[0x2206, 0x0394],
    ];
    // (A space is not drawn as a no-break space, but the other way round.)
    let set = match unicode {
        0x00A0 => Some(&[0x0020_u16][..]),
        _ => ALIKE.iter().copied().find(|set| set.contains(&unicode)),
    };
    let others = set.into_iter().flat_map(|set| set.iter().copied());
    std::iter::once(unicode).chain(others.filter(move |&u| u != unicode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings() {
        // ISO 32000, Annex D: name, codes in StandardEncoding,
        // MacRomanEncoding and WinAnsiEncoding.
        for (name, std, mac, win) in [
            ("A", 0o101, 0o101, 0o101),
            ("AE", 0o341, 0o256, 0o306),
            ("bullet", 0o267, 0o245, 0o225),
            ("caron", 0o317, 0o377, 0),
            ("dagger", 0o262, 0o240, 0o206),
            ("emdash", 0o320, 0o321, 0o227),
            ("eacute", 0, 0o216, 0o351),
            ("Euro", 0, 0, 0o200),
            ("fi", 0o256, 0o336, 0),
            ("germandbls", 0o373, 0o247, 0o337),
            ("grave", 0o301, 0o140, 0o140),
            ("guilsinglright", 0o255, 0o335, 0o233),
            ("hyphen", 0o055, 0o055, 0o055),
            ("oe", 0o372, 0o317, 0o234),
            ("ogonek", 0o316, 0o376, 0),
            ("perthousand", 0o275, 0o344, 0o211),
            ("questiondown", 0o277, 0o300, 0o277),
            ("quoteleft", 0o140, 0o324, 0o221),
            ("quoteright", 0o047, 0o325, 0o222),
            ("quotesingle", 0o251, 0o047, 0o047),
            ("ydieresis", 0, 0o330, 0o377),
            ("Zcaron", 0, 0, 0o216),
            ("zcaron", 0, 0, 0o236),
        ] {
            let u = unicode(name.as_bytes());
            assert!(u.is_some(), "{name}");
            for (code, read) in [
                (std, standard(std)),
                (mac, mac_roman(mac)),
                (win, win_ansi(win)),
            ] {
                assert!(code == 0 || read == u, "{name} {code:o}");
            }
            if mac != 0 {
                assert_eq!(mac_code(u.unwrap()), Some(mac), "{name}");
            }
        }
        let in_use = |read: fn(u8) -> Option<u16>| (0..=255).filter(|&c| read(c).is_some()).count();
        assert_eq!(in_use(standard), 149);
        assert_eq!(in_use(mac_roman), 95 + 128);
        assert_eq!(win_ansi(0x81), Some(0x2022));
        assert_eq!(win_ansi(0x1F), None);
    }

    #[test]
    fn names() {
        assert_eq!(unicode(b"uni20AC"), Some(0x20AC));
        assert_eq!(unicode(b"u20AC"), Some(0x20AC));
        for name in ["gobbledygook", "uni20AC0", "u+123", "", ".notdef", "a.sc"] {
            assert_eq!(unicode(name.as_bytes()), None, "{name}");
        }
        // OpenType specification, `post`: the Macintosh order.
        for (glyph, name) in [
            (0, ".notdef"),
            (3, "space"),
            (36, "A"),
            (97, "asciitilde"),
            (98, "Adieresis"),
            (172, "nonbreakingspace"),
            (225, "caron"),
            (226, "Lslash"),
            (257, "dcroat"),
        ] {
            assert_eq!(mac_name(glyph), Some(name));
        }
        assert_eq!(mac_name(1), None);
        assert_eq!(mac_name(258), None);
        assert_eq!(alike(0xAD).collect::<Vec<_>>(), [0xAD, 0x2D, 0x2010]);
        assert_eq!(alike(0xA0).collect::<Vec<_>>(), [0xA0, 0x20]);
        assert_eq!(alike(0x20).collect::<Vec<_>>(), [0x20]);
        assert_eq!(alike(0x41).collect::<Vec<_>>(), [0x41]);
    }
}
