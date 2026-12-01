//! CommonMark code-fence info-string parsing and formatting (`SPEC.md` §4.4).
//!
//! A fenced code block's info string carries an optional language identifier followed by
//! optional metadata, including Memberberry's plain-Markdown caption attribute:
//!
//! ````markdown
//! ```javascript caption="Logs a greeting"
//! console.log("hi");
//! ```
//! ````
//!
//! Keeping captions in the standard CommonMark info string preserves C2 (readable plain
//! Markdown in any text editor) and requires no ProseMirror/CRDT schema revision bump.

/// Parsed components of a fenced code block's info string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeInfo {
    /// Language token (for example `"javascript"` or `"rust"`), or empty when unspecified.
    pub language: String,
    /// Optional human-readable caption shown below the code block.
    pub caption: Option<String>,
    /// Any other info-string tokens preserved verbatim so foreign metadata is never dropped.
    pub extra: String,
}

/// Parses a code block's raw info string (`lang` attribute) into language, caption, and extra tokens.
///
/// # Examples
///
/// ```
/// use mb_core::code_info::{CodeInfo, parse};
///
/// assert_eq!(
///     parse(Some("js caption=\"Greets the user\"")),
///     CodeInfo {
///         language: "js".to_string(),
///         caption: Some("Greets the user".to_string()),
///         extra: String::new(),
///     }
/// );
/// ```
#[must_use]
pub fn parse(raw: Option<&str>) -> CodeInfo {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return CodeInfo::default();
    };

    let mut info = CodeInfo::default();
    let mut extras: Vec<&str> = Vec::new();
    let mut rest = trimmed;
    let mut at_first = true;

    while !rest.is_empty() {
        rest = rest.trim_start_matches(char::is_whitespace);
        if rest.is_empty() {
            break;
        }

        if info.caption.is_none()
            && let Some((parsed_caption, after)) = take_caption_attr(rest)
        {
            if !parsed_caption.is_empty() {
                info.caption = Some(parsed_caption);
            }
            rest = after;
            at_first = false;
            continue;
        }

        let (token, after) = take_token(rest);
        if at_first {
            info.language = token.to_string();
            at_first = false;
        } else {
            extras.push(token);
        }
        rest = after;
    }

    info.extra = extras.join(" ");
    info
}

/// Formats structured [`CodeInfo`] back into a canonical single-line CommonMark info string.
///
/// Returns `None` when language, caption, and extra tokens are all empty.
#[must_use]
pub fn format(info: &CodeInfo) -> Option<String> {
    let language = single_line_token(&info.language);
    let extra = single_line_text(&info.extra);
    let caption = info
        .caption
        .as_deref()
        .map(single_line_text)
        .filter(|value| !value.is_empty());

    let mut parts: Vec<String> = Vec::with_capacity(3);
    if !language.is_empty() {
        parts.push(language);
    }
    if !extra.is_empty() {
        parts.push(extra);
    }
    if let Some(caption) = caption {
        parts.push(format!("caption=\"{}\"", escape_quoted(&caption)));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Parses a `caption="..."` attribute at the start of `input`.
///
/// Returns `None` when `input` does not start with a properly closed, token-terminated
/// `caption="..."` attribute so malformed hand-written info strings stay literal in `extra`.
fn take_caption_attr(input: &str) -> Option<(String, &str)> {
    let body = input.strip_prefix("caption=\"")?;
    let mut out = String::new();
    let mut chars = body.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => match chars.peek().copied() {
                Some((_, escaped @ ('"' | '\\'))) => {
                    out.push(escaped);
                    let _ = chars.next();
                }
                _ => out.push('\\'),
            },
            '"' => {
                let after = body.get(idx + 1..)?;
                if after.is_empty() || after.starts_with(char::is_whitespace) {
                    return Some((out, after));
                }
                return None;
            }
            other => out.push(other),
        }
    }
    None
}

/// Reads one whitespace-delimited token, keeping double-quoted values like `title="a b"` intact.
fn take_token(input: &str) -> (&str, &str) {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch.is_whitespace() {
            return input.split_at(idx);
        }
    }
    (input, "")
}

fn single_line_token(input: &str) -> String {
    input
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '\r' | '\n'))
        .collect()
}

fn single_line_text(input: &str) -> String {
    let normalized = input.replace("\r\n", " ").replace(['\r', '\n'], " ");
    normalized.trim().to_string()
}

fn escape_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{CodeInfo, format, parse};
    use crate::{
        model::{Block, BlockKind, Document},
        parse as parse_markdown, to_markdown,
    };
    use proptest::prelude::*;

    #[test]
    fn parses_plain_language_and_empty_inputs() {
        assert_eq!(parse(None), CodeInfo::default());
        assert_eq!(parse(Some("")), CodeInfo::default());
        assert_eq!(parse(Some("   ")), CodeInfo::default());
        assert_eq!(
            parse(Some("typescript")),
            CodeInfo {
                language: "typescript".to_string(),
                caption: None,
                extra: String::new(),
            }
        );
    }

    #[test]
    fn parses_and_formats_caption_with_and_without_language() {
        let with_lang = parse(Some("javascript caption=\"Explains what the code does\""));
        assert_eq!(with_lang.language, "javascript");
        assert_eq!(
            with_lang.caption.as_deref(),
            Some("Explains what the code does")
        );
        assert_eq!(
            format(&with_lang).as_deref(),
            Some("javascript caption=\"Explains what the code does\"")
        );

        let caption_only = parse(Some("caption=\"No language here\""));
        assert_eq!(caption_only.language, "");
        assert_eq!(caption_only.caption.as_deref(), Some("No language here"));
        assert_eq!(
            format(&caption_only).as_deref(),
            Some("caption=\"No language here\"")
        );
    }

    #[test]
    fn preserves_quotes_backslashes_unicode_emoji_and_extra_metadata() {
        let info = CodeInfo {
            language: "rust".to_string(),
            caption: Some("Says \"hello\" \\ مرحبا 🫐".to_string()),
            extra: "linenos title=\"Main file\"".to_string(),
        };
        let encoded = format(&info).expect("non-empty info");
        assert_eq!(parse(Some(&encoded)), info);

        let doc = Document::new(vec![Block::new(BlockKind::CodeBlock {
            lang: Some(encoded),
            code: "fn main() {}".to_string(),
        })]);
        let md = to_markdown(&doc);
        let reparsed = parse_markdown(&md);
        assert_eq!(reparsed.blocks, doc.blocks);
        assert!(matches!(
            &reparsed.blocks[0].kind,
            BlockKind::CodeBlock { lang, .. } if parse(lang.as_deref()) == info
        ));
    }

    #[test]
    fn handles_malformed_or_empty_caption_gracefully() {
        assert_eq!(parse(Some("js caption=\"\"")).caption, None);
        let unclosed = parse(Some("js caption=\"unclosed"));
        assert_eq!(unclosed.language, "js");
        assert_eq!(unclosed.caption, None);
        assert_eq!(unclosed.extra, "caption=\"unclosed");

        let cleared = format(&CodeInfo {
            language: "python".to_string(),
            caption: Some("   \n ".to_string()),
            extra: String::new(),
        });
        assert_eq!(cleared.as_deref(), Some("python"));
    }

    proptest! {
        #[test]
        fn language_and_caption_round_trip_through_markdown(
            language in prop::option::of("[a-zA-Z0-9_+#.-]{1,16}"),
            caption in prop::option::of("[^\\r\\n]{0,60}"),
        ) {
            let trimmed_caption = caption
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let expected = CodeInfo {
                language: language.unwrap_or_default(),
                caption: trimmed_caption,
                extra: String::new(),
            };
            let lang = format(&expected);
            let doc = Document::new(vec![Block::new(BlockKind::CodeBlock {
                lang: lang.clone(),
                code: "x = 1".to_string(),
            })]);
            let md = to_markdown(&doc);
            let reparsed = parse_markdown(&md);
            prop_assert_eq!(&reparsed.blocks, &doc.blocks, "markdown was:\n{}", md);
            let BlockKind::CodeBlock { lang: parsed_lang, .. } = &reparsed.blocks[0].kind else {
                prop_assert!(false, "expected code block");
                unreachable!();
            };
            prop_assert_eq!(parse(parsed_lang.as_deref()), expected);
        }
    }
}
