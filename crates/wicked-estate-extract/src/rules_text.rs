//! Length-preserving text maskers shared by the heuristic rules extractors (DRL, Blaze, Rego, ODM).
//!
//! Regex/brace scanning over raw source is fooled by keywords and braces that live inside comments
//! or string literals (e.g. a `rule "x"` in a block comment, or a `}` inside a quoted value). These
//! helpers blank out those spans **while preserving byte length and newlines**, so match offsets
//! computed on the masked text map 1:1 back onto the original — callers find structural positions on
//! the masked copy and slice human-readable content from the original (or the comment-blanked) copy.

/// Replace the bytes of `//` line comments and `/* … */` block comments with spaces, leaving string
/// literals intact. For C-style rule languages (Drools DRL, FICO Blaze SRL).
pub(crate) fn blank_c_comments(text: &str) -> String {
    blank_comments(text, |b, i| b[i] == b'"' || b[i] == b'\'')
}

/// BAL and Blaze use English possessives as well as quoted values: `applicant's` is not a string opener.
pub(crate) fn blank_english_comments(text: &str) -> String {
    blank_comments(text, english_quote)
}

/// Comment spans let line-oriented readers distinguish a blank line inside a block comment
/// from a genuine blank line that ends a section.
pub(crate) fn blank_english_comments_with_ranges(
    text: &str,
) -> (String, Vec<std::ops::Range<usize>>) {
    let mut ranges = Vec::new();
    let content = blank_comments_with(text, english_quote, |span| ranges.push(span));
    (content, ranges)
}

fn english_quote(b: &[u8], i: usize) -> bool {
    matches!(b[i], b'"' | b'`')
        || (b[i] == b'\''
            && (i == 0
                || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] >= 0x80)))
}

fn blank_comments(text: &str, is_quote: fn(&[u8], usize) -> bool) -> String {
    blank_comments_with(text, is_quote, |_| {})
}

fn blank_comments_with(
    text: &str,
    is_quote: fn(&[u8], usize) -> bool,
    mut record: impl FnMut(std::ops::Range<usize>),
) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            let start = i;
            while i < b.len() && b[i] != b'\n' {
                out[i] = b' ';
                i += 1;
            }
            record(start..i);
        } else if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            let start = i;
            out[i] = b' ';
            out[i + 1] = b' ';
            i += 2;
            while i < b.len() && !(b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/') {
                if b[i] != b'\n' {
                    out[i] = b' ';
                }
                i += 1;
            }
            if i < b.len() {
                out[i] = b' ';
            }
            if i + 1 < b.len() {
                out[i + 1] = b' ';
            }
            i += 2;
            record(start..i.min(b.len()));
        } else if is_quote(b, i) {
            i = skip_string(b, i);
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Replace the bytes of `#` line comments with spaces, leaving string literals intact. For Rego.
pub(crate) fn blank_hash_comments(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            while i < b.len() && b[i] != b'\n' {
                out[i] = b' ';
                i += 1;
            }
        } else if b[i] == b'"' || b[i] == b'`' {
            i = skip_string(b, i);
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Replace the *contents* of `"…"`, `'…'`, and `` `…` `` string literals with spaces (keeping the
/// delimiters), so structural scanning (braces, keywords) ignores text inside strings.
pub(crate) fn mask_strings(text: &str) -> String {
    mask_strings_with(text, |b, i| matches!(b[i], b'"' | b'\'' | b'`'))
}

pub(crate) fn mask_english_strings(text: &str) -> String {
    mask_strings_with(text, english_quote)
}

fn mask_strings_with(text: &str, is_quote: fn(&[u8], usize) -> bool) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        if is_quote(b, i) {
            let end = skip_string(b, i);
            let content_end = if end <= b.len() { end - 1 } else { b.len() };
            // Blank whole byte spans, including escaped UTF-8, so an escape cannot
            // leave a partial code point and cause the fallback to expose string contents.
            for byte in &mut out[i + 1..content_end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).expect("masking whole string spans preserves UTF-8")
}

/// Index just past the closing quote of a string literal whose opening quote is at `i` (escapes
/// honored for non-raw quotes). Used by the comment maskers to skip over `//`/`#` inside strings.
fn skip_string(b: &[u8], mut i: usize) -> usize {
    let quote = b[i];
    let raw = quote == b'`';
    i += 1;
    while i < b.len() && b[i] != quote {
        if b[i] == b'\\' && !raw {
            i += 2;
        } else {
            i += 1;
        }
    }
    i + 1
}

/// Index of the `}` matching the `{` at `open` (depth-counted over `scan`, which should already have
/// strings/comments masked). Returns `scan.len()` if unbalanced, or if `open` is not a `{`.
pub(crate) fn match_brace_end(scan: &str, open: usize) -> usize {
    let b = scan.as_bytes();
    if b.get(open) != Some(&b'{') {
        return scan.len();
    }
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    scan.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_are_preserved() {
        let s = "rule \"a } then\" /* end */ x // y\n# z";
        assert_eq!(blank_c_comments(s).len(), s.len());
        assert_eq!(blank_hash_comments(s).len(), s.len());
        assert_eq!(mask_strings(s).len(), s.len());
    }

    #[test]
    fn c_comments_blanked_strings_kept() {
        let s = "a /* rule \"x\" */ b // rule y\nc";
        let out = blank_c_comments(s);
        assert!(
            !out.contains("rule"),
            "commented `rule` keywords blanked: {out:?}"
        );
        assert!(out.starts_with("a "));
        assert!(out.trim_end().ends_with("c"));
    }

    #[test]
    fn comment_ranges_distinguish_blank_lines_from_section_boundaries() {
        let s = "/* explanation\n\n*/\n\nmessage = '/* literal */';\n";
        let (content, spans) = blank_english_comments_with_ranges(s);
        let inside = s.find("\n\n").unwrap() + 1;
        let outside = s.find("*/\n\n").unwrap() + 3;
        assert!(spans.iter().any(|span| span.contains(&inside)));
        assert!(!spans.iter().any(|span| span.contains(&outside)));
        assert_eq!(spans.len(), 1, "quoted delimiters are not comments");
        assert_eq!(content.len(), s.len());
        assert!(content.contains("/* literal */"));
    }

    #[test]
    fn hash_comments_blanked() {
        let s = "allow if {\n  input.x == 1  # deny here\n}";
        let out = blank_hash_comments(s);
        assert!(!out.contains("deny"), "commented text blanked: {out:?}");
        assert!(out.contains("input.x == 1"));
    }

    #[test]
    fn bal_possessives_do_not_hide_comments_or_later_strings() {
        let s = "the applicant's score is 720 // rule \"Ghost\"\nset the decision to \"approved\";";
        let text = blank_english_comments(s);
        let scan = mask_english_strings(&text);
        assert_eq!(text.len(), s.len());
        assert_eq!(scan.len(), s.len());
        assert_eq!(scan.find('\n'), s.find('\n'));
        assert!(text.contains("applicant's"));
        assert!(text.contains("approved"));
        assert!(!text.contains("Ghost"));
        assert!(scan.contains("applicant's"));
        assert!(!scan.contains("approved"));
    }

    #[test]
    fn bal_multiline_strings_hide_fake_rule_headers() {
        let s = "'message\nrule \"Ghost\"\nconditions\n'\nrule \"Live\"\n";
        let text = blank_english_comments(s);
        let scan = mask_english_strings(&text);
        assert_eq!(text, s);
        assert_eq!(scan.len(), s.len());
        assert_eq!(scan.matches('\n').count(), s.matches('\n').count());
        assert_eq!(scan.matches("rule").count(), 1);
        assert!(!scan.contains("conditions"));
    }

    #[test]
    fn masked_strings_hide_braces_and_keywords() {
        let s = r#"if note = "has } and then here" then act"#;
        let m = mask_strings(s);
        // The `}` and `then` inside the literal are gone; the trailing real `then` survives.
        let first_quote = m.find('"').unwrap();
        let masked_region = &m[first_quote..];
        assert!(!masked_region.contains('}'));
        assert!(
            m.matches("then").count() == 1,
            "only the real `then` remains: {m:?}"
        );
    }

    #[test]
    fn escaped_unicode_stays_masked_for_all_rule_dialects() {
        let s = "'\\é\nrule \"Ghost\" { }\n'\nrule \"Live\" { }";
        for scan in [mask_strings(s), mask_english_strings(s)] {
            assert_eq!(scan.len(), s.len());
            assert_eq!(scan.matches('\n').count(), s.matches('\n').count());
            assert!(!scan.contains("Ghost"));
            assert_eq!(scan.matches("rule").count(), 1);
            assert_eq!(scan.matches('{').count(), 1);
        }
    }

    #[test]
    fn match_brace_end_respects_masking() {
        let s = r#"{ a "}" b }"#;
        let scan = mask_strings(s);
        let end = match_brace_end(&scan, 0);
        assert_eq!(&s[end..end + 1], "}");
        assert_eq!(
            end,
            s.len() - 1,
            "matched the real closing brace, not the one in the string"
        );
    }
}
