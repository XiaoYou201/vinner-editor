use std::ops::Range;
use std::time::Duration;

use similar::{Algorithm, ChangeTag, TextDiff};

/// Default maximum line length (in bytes) for intra-line word diffing.
/// Lines exceeding this cap skip word diffing to keep minified files responsive.
pub const DEFAULT_MAX_WORD_DIFF_BYTES: usize = 8 * 1024;

/// Intra-line word-level changed byte ranges for a paired old/new line.
///
/// All ranges are sorted, non-overlapping, non-empty, coalesced, and lie on valid
/// UTF-8 character boundaries of the respective input strings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WordDiffRanges {
    /// Changed byte ranges within `old_line`.
    pub old_ranges: Vec<Range<usize>>,
    /// Changed byte ranges within `new_line`.
    pub new_ranges: Vec<Range<usize>>,
}

/// Computes intra-line word-level changed byte ranges between two paired lines.
///
/// Uses code-aware tokenization (ASCII identifier/number runs, whitespace runs,
/// individual punctuation symbols, and individual non-ASCII/CJK characters) powered by
/// `similar`.
pub fn word_diff(old_line: &str, new_line: &str) -> WordDiffRanges {
    word_diff_with_max_bytes(old_line, new_line, DEFAULT_MAX_WORD_DIFF_BYTES)
}

/// Computes intra-line word-level changed byte ranges, skipping computation if either
/// line exceeds `max_bytes`.
pub fn word_diff_with_max_bytes(
    old_line: &str,
    new_line: &str,
    max_bytes: usize,
) -> WordDiffRanges {
    if old_line == new_line {
        return WordDiffRanges::default();
    }
    if old_line.len() > max_bytes || new_line.len() > max_bytes {
        return WordDiffRanges::default();
    }
    if old_line.is_empty() {
        return WordDiffRanges {
            old_ranges: Vec::new(),
            new_ranges: std::iter::once(0..new_line.len()).collect(),
        };
    }
    if new_line.is_empty() {
        return WordDiffRanges {
            old_ranges: std::iter::once(0..old_line.len()).collect(),
            new_ranges: Vec::new(),
        };
    }

    let old_tokens = tokenize_code_words(old_line);
    let new_tokens = tokenize_code_words(new_line);

    let old_slices: Vec<&str> = old_tokens.iter().map(|t| t.text).collect();
    let new_slices: Vec<&str> = new_tokens.iter().map(|t| t.text).collect();

    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .timeout(Duration::from_millis(25))
        .diff_slices(&old_slices, &new_slices);

    let mut old_ranges = Vec::new();
    let mut new_ranges = Vec::new();

    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {}
            ChangeTag::Delete => {
                if let Some(idx) = change.old_index() {
                    push_coalesced(&mut old_ranges, old_tokens[idx].range.clone());
                }
            }
            ChangeTag::Insert => {
                if let Some(idx) = change.new_index() {
                    push_coalesced(&mut new_ranges, new_tokens[idx].range.clone());
                }
            }
        }
    }

    WordDiffRanges {
        old_ranges,
        new_ranges,
    }
}

#[derive(Debug, Clone)]
struct WordToken<'a> {
    text: &'a str,
    range: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    AsciiIdent,
    Whitespace,
    Single,
}

fn classify_char(c: char) -> CharClass {
    if c.is_ascii_alphanumeric() || c == '_' {
        CharClass::AsciiIdent
    } else if c.is_whitespace() {
        CharClass::Whitespace
    } else {
        // Punctuation symbols and non-ASCII/CJK characters are tokenized individually
        // so edits inside `foo(bar)` or `"你好世界"` highlight cleanly.
        CharClass::Single
    }
}

fn tokenize_code_words(line: &str) -> Vec<WordToken<'_>> {
    let mut tokens = Vec::new();
    let mut chars = line.char_indices().peekable();

    while let Some((start, ch)) = chars.next() {
        let class = classify_char(ch);
        let mut end = start + ch.len_utf8();

        if class != CharClass::Single {
            while let Some(&(next_idx, next_ch)) = chars.peek() {
                if classify_char(next_ch) == class {
                    end = next_idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
        }

        tokens.push(WordToken {
            text: &line[start..end],
            range: start..end,
        });
    }

    tokens
}

fn push_coalesced(ranges: &mut Vec<Range<usize>>, range: Range<usize>) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end == range.start
    {
        last.end = range.end;
        return;
    }
    ranges.push(range);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_lines_produce_no_ranges() {
        let r = word_diff("fn main() {}", "fn main() {}");
        assert!(r.old_ranges.is_empty());
        assert!(r.new_ranges.is_empty());
    }

    #[test]
    fn code_identifier_change_inside_parens() {
        let old = "foo(bar, 123)";
        let new = "foo(baz, 123)";
        let r = word_diff(old, new);
        assert_eq!(r.old_ranges, vec![4..7]);
        assert_eq!(r.new_ranges, vec![4..7]);
        assert_eq!(&old[r.old_ranges[0].clone()], "bar");
        assert_eq!(&new[r.new_ranges[0].clone()], "baz");
    }

    #[test]
    fn multiple_changes_and_coalescing() {
        let old = "let mut x = 1;";
        let new = "let x = 2;";
        let r = word_diff(old, new);
        let old_parts: Vec<&str> = r.old_ranges.iter().map(|rg| &old[rg.clone()]).collect();
        let new_parts: Vec<&str> = r.new_ranges.iter().map(|rg| &new[rg.clone()]).collect();
        assert_eq!(old_parts, vec!["mut ", "1"]);
        assert_eq!(new_parts, vec!["2"]);
    }

    #[test]
    fn unicode_and_cjk_char_boundaries() {
        let old = "let msg = \"你好世界\";";
        let new = "let msg = \"你好Rust\";";
        let r = word_diff(old, new);
        let old_parts: Vec<&str> = r.old_ranges.iter().map(|rg| &old[rg.clone()]).collect();
        let new_parts: Vec<&str> = r.new_ranges.iter().map(|rg| &new[rg.clone()]).collect();
        assert_eq!(old_parts, vec!["世界"]);
        assert_eq!(new_parts, vec!["Rust"]);
    }

    #[test]
    fn skips_overly_long_lines() {
        let old = "a".repeat(200);
        let new = "b".repeat(200);
        let r = word_diff_with_max_bytes(&old, &new, 64);
        assert!(r.old_ranges.is_empty());
        assert!(r.new_ranges.is_empty());
    }
}
