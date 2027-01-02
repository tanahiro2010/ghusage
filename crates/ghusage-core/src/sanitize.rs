//! Safety helpers for displaying and opening GitHub content.
//!
//! These helpers sanitize untrusted text and restrict URLs to GitHub hosts.

use std::iter::Peekable;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Removes terminal control sequences from untrusted text.
///
/// Newlines and tabs become spaces, and other control characters are removed
/// so the result cannot change the terminal state or reorder displayed text.
#[must_use]
pub fn sanitize_line(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    sanitize_chars(input.chars(), |c| out.push(c));
    out
}

// Modelled in `verification/lean`; keep both in step.
fn sanitize_chars(input: impl Iterator<Item = char>, mut emit: impl FnMut(char)) {
    let mut chars = input.peekable();
    let mut after_space = false;
    while let Some(c) = chars.next() {
        let kept = match c {
            '\u{1b}' => {
                skip_escape(&mut chars);
                continue;
            }
            // C1 control introducers (CSI, OSC, DCS, ...) used as single bytes.
            '\u{9b}' => {
                skip_csi(&mut chars);
                continue;
            }
            '\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => {
                skip_string(&mut chars);
                continue;
            }
            '\n' | '\r' | '\t' if after_space => continue,
            '\n' | '\r' | '\t' => ' ',
            c if is_unsafe_char(c) => continue,
            c => c,
        };
        after_space = kept == ' ';
        emit(kept);
    }
}

/// Like [`sanitize_line`] for one line of code or diff: tabs become four
/// spaces instead of one, so indentation keeps its shape, and a trailing
/// carriage return is dropped.
#[must_use]
pub fn sanitize_code_line(input: &str) -> String {
    let line = input.strip_suffix('\r').unwrap_or(input);
    if line.contains('\t') {
        sanitize_line(&line.replace('\t', "    "))
    } else {
        sanitize_line(line)
    }
}

fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        // Bidirectional overrides/isolates can visually reorder text.
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}')
        // Line/paragraph separators break single-line layout.
        || matches!(c, '\u{2028}' | '\u{2029}')
        || c == '\u{feff}'
}

fn skip_escape(chars: &mut Peekable<impl Iterator<Item = char>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_string(chars);
        }
        Some(_) => {
            // Two-character escape such as ESC c or ESC (B.
            let c = chars.next();
            if matches!(c, Some('(' | ')' | '*' | '+' | '#' | '%')) {
                chars.next();
            }
        }
        None => {}
    }
}

fn skip_csi(chars: &mut Peekable<impl Iterator<Item = char>>) {
    // Parameters and intermediates, then one final byte in 0x40..=0x7e.
    for c in chars.by_ref() {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            break;
        }
        if !(('\u{20}'..='\u{3f}').contains(&c)) {
            break;
        }
    }
}

fn skip_string(chars: &mut Peekable<impl Iterator<Item = char>>) {
    // Terminated by BEL, ST (ESC \) or C1 ST.
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' | '\u{9c}' => break,
            '\u{1b}' => {
                if chars.peek() == Some(&'\\') {
                    chars.next();
                }
                break;
            }
            _ => {}
        }
    }
}

/// Sanitizes and truncates to a display width, appending `…` when cut.
#[must_use]
pub fn truncate_width(input: &str, max_width: usize) -> String {
    let s = sanitize_line(input);
    if s.width() <= max_width {
        return s;
    }
    if max_width == 0 {
        return String::new();
    }
    // Measure whole grapheme clusters: a character followed by U+FE0F is
    // two columns wide although each character alone is narrower.
    let mut out = String::new();
    let mut w = 0;
    for g in s.graphemes(true) {
        let gw = g.width();
        if w + gw > max_width - 1 {
            break;
        }
        out.push_str(g);
        w += gw;
    }
    out.push('…');
    out
}

/// Display width of sanitized text.
#[must_use]
pub fn display_width(s: &str) -> usize {
    s.width()
}

/// Validates a URL before opening it in a browser: only `https` URLs on
/// GitHub hosts are allowed.
///
/// # Errors
///
/// Returns an error when the URL contains control characters, uses a scheme
/// other than HTTPS, or names a host that is not in `allowed_hosts`.
pub fn validate_github_url(url: &str, allowed_hosts: &[&str]) -> Result<String, UrlError> {
    let trimmed = url.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(UrlError::InvalidCharacters);
    }
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or(UrlError::SchemeNotAllowed)?;
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    if authority.contains('@') {
        return Err(UrlError::HostNotAllowed);
    }
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return Err(UrlError::HostNotAllowed);
    }
    Ok(trimmed.to_string())
}

/// Rejection reasons returned by GitHub URL validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    /// The URL does not use HTTPS.
    #[error("only https URLs can be opened")]
    SchemeNotAllowed,
    /// The URL host is not in the allowed host list.
    #[error("URL host is not a GitHub host")]
    HostNotAllowed,
    /// The URL contains whitespace or control characters.
    #[error("URL contains invalid characters")]
    InvalidCharacters,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi_osc_and_controls() {
        assert_eq!(sanitize_line("a\u{1b}[31mred\u{1b}[0m"), "ared");
        assert_eq!(sanitize_line("x\u{1b}]0;evil title\u{7}y"), "xy");
        assert_eq!(
            sanitize_line("x\u{1b}]8;;http://e\u{1b}\\link\u{1b}]8;;\u{1b}\\"),
            "xlink"
        );
        assert_eq!(sanitize_line("a\u{9b}2Jb"), "ab");
        assert_eq!(sanitize_line("bell\u{7}\u{8}\u{0}"), "bell");
        assert_eq!(sanitize_line("line1\nline2\r\n"), "line1 line2 ");
        assert_eq!(sanitize_line("abc\u{202e}fed"), "abcfed");
        assert_eq!(sanitize_line("\u{1b}c"), "");
    }

    #[test]
    fn code_lines_keep_indentation_and_lose_escapes() {
        assert_eq!(sanitize_code_line("+\tif x {\r"), "+    if x {");
        assert_eq!(sanitize_code_line("-  a\u{1b}[2Jb\u{7}"), "-  ab");
        assert_eq!(sanitize_code_line(" \u{202e}x"), " x");
    }

    #[test]
    fn keeps_unicode_text() {
        assert_eq!(sanitize_line("修正: パーサー 🚀"), "修正: パーサー 🚀");
    }

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate_width("日本語テキスト", 7), "日本語…");
        assert_eq!(truncate_width("abc", 3), "abc");
        assert_eq!(truncate_width("abcdef", 4), "abc…");
    }

    #[test]
    fn truncated_emoji_presentation_sequence_fits_the_width() {
        let out = truncate_width("a\u{2764}\u{fe0f}bcd", 3);
        assert!(
            display_width(&out) <= 3,
            "{out:?} is {} wide",
            display_width(&out)
        );
        assert_eq!(
            truncate_width("a\u{2764}\u{fe0f}bcd", 4),
            "a\u{2764}\u{fe0f}…"
        );
    }

    /// Text mixing wide characters, emoji sequences (U+FE0F, ZWJ, skin tones,
    /// flags, keycaps), combining marks and control characters.
    fn mixed_text() -> impl proptest::strategy::Strategy<Value = String> {
        use proptest::prelude::*;
        let chars: Vec<char> =
            "aZ 1日\t\u{1b}\u{2764}\u{fe0f}\u{fe0e}\u{1f680}\u{1f468}\u{200d}\u{1f3fb}\
             \u{1f1ef}\u{1f1f5}\u{20e3}\u{301}\u{200b}\u{644}\u{627}"
                .chars()
                .collect();
        prop::collection::vec(prop::sample::select(chars), 0..24)
            .prop_map(|v| v.into_iter().collect())
    }

    proptest::proptest! {
        #[test]
        fn truncated_text_fits_its_width(s in mixed_text(), max_width in 0usize..12) {
            let out = truncate_width(&s, max_width);
            proptest::prop_assert!(
                display_width(&out) <= max_width,
                "{:?} is {} wide", out, display_width(&out)
            );
            let clean = sanitize_line(&s);
            if display_width(&clean) <= max_width {
                proptest::prop_assert_eq!(out, clean);
            } else if max_width > 0 {
                let kept = out.strip_suffix('…').expect("cut text ends with an ellipsis");
                proptest::prop_assert!(clean.starts_with(kept));
            }
        }
    }

    #[test]
    fn url_validation() {
        let hosts = ["github.com"];
        assert!(validate_github_url("https://github.com/o/r/pull/1", &hosts).is_ok());
        assert_eq!(
            validate_github_url("http://github.com/o/r", &hosts),
            Err(UrlError::SchemeNotAllowed)
        );
        assert_eq!(
            validate_github_url("javascript:alert(1)", &hosts),
            Err(UrlError::SchemeNotAllowed)
        );
        assert_eq!(
            validate_github_url("file:///etc/passwd", &hosts),
            Err(UrlError::SchemeNotAllowed)
        );
        assert_eq!(
            validate_github_url("https://evil.com/github.com", &hosts),
            Err(UrlError::HostNotAllowed)
        );
        assert_eq!(
            validate_github_url("https://github.com@evil.com/", &hosts),
            Err(UrlError::HostNotAllowed)
        );
        assert_eq!(
            validate_github_url("https://github.com/a b", &hosts),
            Err(UrlError::InvalidCharacters)
        );
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const MAX: usize = 4;

    // Plain indexing: a slice iterator's pointer arithmetic is too costly.
    struct Chars {
        buf: [char; MAX],
        next: usize,
        len: usize,
    }

    impl Iterator for Chars {
        type Item = char;

        fn next(&mut self) -> Option<char> {
            if self.next >= self.len {
                return None;
            }
            self.next += 1;
            Some(self.buf[self.next - 1])
        }
    }

    // A fixed buffer: symbolic UTF-8 encoding into a `String` is too costly.
    fn run(buf: [char; MAX], len: usize) -> ([char; MAX], usize) {
        let input = Chars { buf, next: 0, len };
        let mut out = ['\0'; MAX];
        let mut len = 0;
        sanitize_chars(input, |c| {
            out[len] = c;
            len += 1;
        });
        (out, len)
    }

    fn any_len() -> usize {
        let len: usize = kani::any();
        kani::assume(len <= MAX);
        len
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn sanitized_text_has_no_unsafe_char() {
        let input: [char; MAX] = kani::any();
        let len = any_len();
        let (out, n) = run(input, len);

        let i: usize = kani::any();
        kani::assume(i < n);
        let c = out[i];
        assert!(!is_unsafe_char(c));
        assert!(c != '\u{1b}' && c != '\n' && c != '\r' && c != '\t');
        assert!(!('\u{80}'..='\u{9f}').contains(&c));

        kani::cover!(n == MAX);
        kani::cover!(n < len);
        kani::cover!(c == ' ' && input[0] == '\n');
        kani::cover!(len == MAX && input[0] == '\u{1b}' && input[1] == '[' && n > 0);
        kani::cover!(len == MAX && input[0] == '\u{9d}' && input[1] == '\u{1b}' && n > 0);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn sanitizing_twice_changes_nothing() {
        let input: [char; MAX] = kani::any();
        let len = any_len();
        let (once, n) = run(input, len);
        let (twice, m) = run(once, n);

        assert!(m == n);
        let i: usize = kani::any();
        kani::assume(i < n);
        assert!(twice[i] == once[i]);

        kani::cover!(n > 0 && n < len);
    }
}
