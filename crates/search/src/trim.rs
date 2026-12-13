//! UTF-8-safe line preview trimming around matched byte ranges.

use std::ops::Range;

use crate::LineMatch;

/// Strips trailing `\n` and an optional preceding `\r` from a matched line slice.
#[inline]
pub(crate) fn strip_line_ending(bytes: &[u8]) -> &[u8] {
    let without_lf = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

/// Trims `line` around its first match to at most `max_bytes` UTF-8 bytes,
/// keeping all endpoints on valid UTF-8 char boundaries and adjusting
/// `match_ranges` relative to the returned slice.
pub(crate) fn build_trimmed_line_match(
    line_number: u64,
    line: &str,
    ranges: Vec<Range<usize>>,
    max_bytes: Option<usize>,
) -> LineMatch {
    // Sanitize ranges defensively so every endpoint lies on a valid char boundary.
    let valid_ranges: Vec<Range<usize>> = ranges
        .into_iter()
        .filter(|r| {
            r.start <= r.end
                && r.end <= line.len()
                && line.is_char_boundary(r.start)
                && line.is_char_boundary(r.end)
        })
        .collect();

    let Some(cap) = max_bytes else {
        return LineMatch {
            line_number,
            line_text: line.to_owned(),
            match_ranges: valid_ranges,
            byte_offset: 0,
            trimmed_start: false,
            trimmed_end: false,
        };
    };

    if line.len() <= cap {
        return LineMatch {
            line_number,
            line_text: line.to_owned(),
            match_ranges: valid_ranges,
            byte_offset: 0,
            trimmed_start: false,
            trimmed_end: false,
        };
    }

    let first = valid_ranges.first().cloned().unwrap_or(0..0);
    if cap == 0 {
        return LineMatch {
            line_number,
            line_text: String::new(),
            match_ranges: Vec::new(),
            byte_offset: first.start,
            trimmed_start: first.start > 0,
            trimmed_end: first.start < line.len(),
        };
    }

    let match_len = first.end.saturating_sub(first.start);
    let (win_start, win_end) = if match_len >= cap {
        let start = first.start;
        let end = line.floor_char_boundary(start.saturating_add(cap).min(line.len()));
        (start, end)
    } else {
        // Reserve ~1/3 of remaining budget before the first match and ~2/3 after it.
        let spare = cap - match_len;
        let context_before = spare / 3;
        let mut raw_start = first.start.saturating_sub(context_before);
        if raw_start.saturating_add(cap) > line.len() {
            raw_start = line.len().saturating_sub(cap);
        }
        let start = line.ceil_char_boundary(raw_start).min(first.start);
        let end = line.floor_char_boundary(start.saturating_add(cap).min(line.len()));
        (start, end)
    };

    let snippet = &line[win_start..win_end];
    let adjusted_ranges = valid_ranges
        .into_iter()
        .filter_map(|r| {
            if r.start == r.end {
                if r.start >= win_start && r.start <= win_end {
                    let pos = r.start - win_start;
                    Some(pos..pos)
                } else {
                    None
                }
            } else if r.end > win_start && r.start < win_end {
                let s = r.start.max(win_start) - win_start;
                let e = r.end.min(win_end) - win_start;
                Some(s..e)
            } else {
                None
            }
        })
        .collect();

    LineMatch {
        line_number,
        line_text: snippet.to_owned(),
        match_ranges: adjusted_ranges,
        byte_offset: win_start,
        trimmed_start: win_start > 0,
        trimmed_end: win_end < line.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrimmed_line_preserves_ranges_and_zero_offset() {
        let line = "let 变量 = \"你好世界\";";
        let start = line.find("你好").unwrap();
        let end = start + "你好".len();
        let expected = start..end;

        let lm = build_trimmed_line_match(7, line, vec![expected.clone()], Some(256));
        assert_eq!(lm.line_number, 7);
        assert_eq!(lm.line_text, line);
        assert_eq!(lm.byte_offset, 0);
        assert!(!lm.trimmed_start);
        assert!(!lm.trimmed_end);
        assert_eq!(lm.match_ranges.as_slice(), std::slice::from_ref(&expected));
        assert_eq!(&lm.line_text[lm.match_ranges[0].clone()], "你好");
    }

    #[test]
    fn long_cjk_line_trims_cleanly_on_utf8_boundaries() {
        let prefix = "汉".repeat(50); // 150 bytes
        let suffix = "字".repeat(50); // 150 bytes
        let line = format!("{prefix}目标{suffix}");
        let start = prefix.len();
        let end = start + "目标".len();
        let expected = start..end;

        let lm = build_trimmed_line_match(3, &line, vec![expected.clone()], Some(40));
        assert!(lm.line_text.len() <= 40);
        assert!(lm.trimmed_start);
        assert!(lm.trimmed_end);
        assert_eq!(lm.match_ranges.len(), 1);
        assert_eq!(&lm.line_text[lm.match_ranges[0].clone()], "目标");

        // Reconstructed original-line byte range matches the exact original position.
        let orig: Vec<_> = lm.original_match_ranges().collect();
        assert_eq!(orig.as_slice(), std::slice::from_ref(&expected));
    }

    #[test]
    fn match_longer_than_cap_clamps_safely_on_char_boundary() {
        let line = "前缀_这是一个很长的匹配内容_后缀";
        let start = line.find("这是").unwrap();
        let end = start + "这是一个很长的匹配内容".len();
        let input_range = start..end;

        let lm = build_trimmed_line_match(1, line, vec![input_range], Some(10));
        assert!(lm.line_text.len() <= 10);
        assert_eq!(lm.byte_offset, start);
        assert!(lm.trimmed_start);
        assert!(lm.trimmed_end);
        let expected_clamped = 0..lm.line_text.len();
        assert_eq!(
            lm.match_ranges.as_slice(),
            std::slice::from_ref(&expected_clamped)
        );
        assert_eq!(&lm.line_text[lm.match_ranges[0].clone()], "这是一");
    }
}
