//! File names from other devices and from guest-room browsers are untrusted. Before a name is
//! shown, offered as a download, or used to create a file, it goes through
//! [`sanitize_file_name`], one set of rules shared by mesh files and guest rooms (guest-web
//! implements the same rules; shared vectors in `tests/vectors/guest-v1.json` keep them equal):
//!
//! 1. Characters that could escape a directory, break a terminal or be refused by Windows become
//!    `_`: control characters (Unicode `Cc`), `/ \ : < > " | ? *`.
//! 2. Invisible format characters (Unicode `Cf`: zero-width spaces and joiners, bidirectional
//!    marks, embeddings, overrides and isolates, the byte-order mark, ...) are removed, so a name
//!    cannot hide or reorder what it shows (`gpj\u{202E}.exe`).
//! 3. Leading dots and spaces are trimmed (never `.`, `..` or a hidden file), and so are trailing
//!    dots and spaces (Windows drops them silently).
//! 4. The result is cut to at most [`MAX_FILE_NAME`] bytes on a character boundary (and trimmed
//!    again).
//! 5. A Windows reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`-`COM9`, `LPT0`-`LPT9`,
//!    also with superscript digits, any case, with or without an extension) gets a `_` prefix.
//! 6. Nothing left means `file`.

/// Longest name [`sanitize_file_name`] returns (well under common 255-byte limits, leaving room
/// for a temporary-name prefix while writing).
pub const MAX_FILE_NAME: usize = 200;
/// Name used when nothing usable is left of a file name.
pub const FALLBACK_NAME: &str = "file";

/// Unicode general category `Cf` (format characters), as of Unicode 16.
const FORMAT_RANGES: &[(u32, u32)] = &[
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
];

/// Whether `c` is an invisible format character (removed from names).
pub fn is_format_char(c: char) -> bool {
    let c = u32::from(c);
    FORMAT_RANGES.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

/// Whether `c` becomes `_` in a name.
fn is_replaced(c: char) -> bool {
    c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
}

/// Spaces trimmed from the ends of a name (Unicode `White_Space` minus the control characters,
/// which are already replaced by then).
fn is_space(c: char) -> bool {
    matches!(
        c,
        ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

fn is_trimmed(c: char) -> bool {
    c == '.' || is_space(c)
}

/// Whether `name` is a Windows reserved device name, with or without an extension.
fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let stem = stem.trim_end_matches(is_space).to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        s => {
            let (prefix, digit) = (s.get(..3), s.get(3..));
            matches!(prefix, Some("COM" | "LPT"))
                && digit.is_some_and(|d| {
                    let mut chars = d.chars();
                    matches!(
                        (chars.next(), chars.next()),
                        (Some('0'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}'), None)
                    )
                })
        }
    }
}

fn cut(name: &str, max: usize) -> &str {
    let mut end = 0;
    for (i, c) in name.char_indices() {
        if i + c.len_utf8() > max {
            break;
        }
        end = i + c.len_utf8();
    }
    name.get(..end).unwrap_or_default()
}

/// A name that is safe to show and to create inside a directory on any common file system (see
/// the module docs for the rules).
pub fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| !is_format_char(c))
        .map(|c| if is_replaced(c) { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(is_trimmed);
    let out = cut(trimmed, MAX_FILE_NAME).trim_end_matches(is_trimmed);
    if out.is_empty() {
        return FALLBACK_NAME.to_owned();
    }
    if is_reserved(out) {
        let prefixed = format!("_{out}");
        return cut(&prefixed, MAX_FILE_NAME)
            .trim_end_matches(is_trimmed)
            .to_owned();
    }
    out.to_owned()
}

/// Name/expected pairs pinning every rule (shared with guest-web through the vectors file).
pub fn sanitize_vectors() -> Vec<[String; 2]> {
    let pairs: &[(&str, &str)] = &[
        ("report.pdf", "report.pdf"),
        ("../../etc/passwd", "_.._etc_passwd"),
        ("..", "file"),
        (".", "file"),
        ("", "file"),
        ("  .hidden  ", "hidden"),
        ("a\\b/c", "a_b_c"),
        ("x\0y\n\u{1b}[2J\u{7f}\u{85}", "x_y__[2J__"),
        ("C:\\Windows\\evil.dll", "C__Windows_evil.dll"),
        ("a<b>c\"d|e?f*g:h", "a_b_c_d_e_f_g_h"),
        ("gpj\u{202E}.exe", "gpj.exe"),
        (
            "in\u{200B}vis\u{200D}ible\u{FEFF}\u{2060}\u{00AD}.txt",
            "invisible.txt",
        ),
        ("\u{2066}isolate\u{2069}\u{E0041}.png", "isolate.png"),
        ("trailing. . ", "trailing"),
        ("name.\u{3000}", "name"),
        ("\u{00A0}lead.txt", "lead.txt"),
        ("CON", "_CON"),
        ("con.txt", "_con.txt"),
        ("Nul.tar.gz", "_Nul.tar.gz"),
        ("prn .log", "_prn .log"),
        ("aux", "_aux"),
        ("COM1", "_COM1"),
        ("lpt9.doc", "_lpt9.doc"),
        ("COM\u{00B9}.txt", "_COM\u{00B9}.txt"),
        ("COM10.txt", "COM10.txt"),
        ("CONSOLE.txt", "CONSOLE.txt"),
        ("my con.txt", "my con.txt"),
        (
            "<img src=x onerror=alert(1)>.png",
            "_img src=x onerror=alert(1)_.png",
        ),
    ];
    let mut out: Vec<[String; 2]> = pairs
        .iter()
        .map(|(a, b)| [(*a).to_owned(), (*b).to_owned()])
        .collect();
    out.push(["é".repeat(150), "é".repeat(100)]);
    out.push([
        format!("{}.{}", "a".repeat(MAX_FILE_NAME - 1), "txt"),
        "a".repeat(MAX_FILE_NAME - 1),
    ]);
    out.push([
        format!("con.{}", "x".repeat(MAX_FILE_NAME)),
        format!("_con.{}", "x".repeat(MAX_FILE_NAME - 5)),
    ]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_holds() {
        for [input, expected] in sanitize_vectors() {
            assert_eq!(sanitize_file_name(&input), expected, "{input:?}");
        }
    }

    #[test]
    fn results_are_always_safe_and_stable() {
        for [input, _] in sanitize_vectors() {
            let safe = sanitize_file_name(&input);
            assert!(!safe.is_empty() && safe.len() <= MAX_FILE_NAME, "{safe}");
            assert!(!safe.starts_with('.') && !safe.ends_with('.') && !safe.ends_with(' '));
            assert!(!safe.chars().any(|c| is_replaced(c) || is_format_char(c)));
            assert!(!is_reserved(&safe), "{safe}");
            assert_eq!(sanitize_file_name(&safe), safe, "idempotent");
        }
    }

    #[test]
    fn format_table_matches_known_members() {
        for c in [
            '\u{200B}',
            '\u{200E}',
            '\u{202E}',
            '\u{2064}',
            '\u{FEFF}',
            '\u{E007F}',
        ] {
            assert!(is_format_char(c), "{c:?}");
        }
        for c in ['a', ' ', '\u{200A}', '\u{2065}', '\u{FFFC}', 'é'] {
            assert!(!is_format_char(c), "{c:?}");
        }
    }
}
