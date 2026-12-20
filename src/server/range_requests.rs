//! HTTP Range header parsing (single byte range).
//!
//! Rules follow RFC 9110 §14:
//! - a missing, malformed or multi-range header is ignored (serve 200)
//! - a valid range that does not overlap the representation is unsatisfiable
//!   (serve 416 with `Content-Range: bytes */len`)
//! - `end` is clamped to the last byte of the representation

/// Result of evaluating a `Range` header against a representation length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeDecision {
    /// Serve the complete representation with `200 OK`.
    Full,
    /// Serve `start..=end` (inclusive) with `206 Partial Content`.
    Partial { start: u64, end: u64 },
    /// Serve `416 Range Not Satisfiable`.
    Unsatisfiable,
}

/// Evaluate a `Range` header for a representation of `file_len` bytes.
pub fn parse_range_header(header: Option<&str>, file_len: u64) -> RangeDecision {
    let Some(header) = header else {
        return RangeDecision::Full;
    };
    let header = header.trim();
    if header.is_empty() {
        return RangeDecision::Full;
    }
    let Some((unit, spec)) = header.split_once('=') else {
        return RangeDecision::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeDecision::Full;
    }
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') {
        // Multi-range requests are not supported; ignore the header.
        return RangeDecision::Full;
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return RangeDecision::Full;
    };
    let start_s = start_s.trim();
    let end_s = end_s.trim();

    if start_s.is_empty() {
        // Suffix range: last N bytes.
        if end_s.is_empty() {
            return RangeDecision::Full;
        }
        let Ok(suffix) = end_s.parse::<u64>() else {
            return RangeDecision::Full;
        };
        if suffix == 0 || file_len == 0 {
            return RangeDecision::Unsatisfiable;
        }
        let start = file_len.saturating_sub(suffix);
        return RangeDecision::Partial {
            start,
            end: file_len - 1,
        };
    }

    let Ok(start) = start_s.parse::<u64>() else {
        return RangeDecision::Full;
    };
    if file_len == 0 || start >= file_len {
        return RangeDecision::Unsatisfiable;
    }
    let end = if end_s.is_empty() {
        file_len - 1
    } else {
        let Ok(end) = end_s.parse::<u64>() else {
            return RangeDecision::Full;
        };
        if end < start {
            // Invalid spec: ignore the header.
            return RangeDecision::Full;
        }
        end.min(file_len - 1)
    };
    RangeDecision::Partial { start, end }
}

/// `Content-Range` value for a 206 response.
pub fn content_range(start: u64, end: u64, total: u64) -> String {
    format!("bytes {start}-{end}/{total}")
}

/// `Content-Range` value for a 416 response.
pub fn unsatisfiable_content_range(total: u64) -> String {
    format!("bytes */{total}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_or_malformed_headers_serve_full() {
        assert_eq!(parse_range_header(None, 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some(""), 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some("items=0-10"), 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some("bytes=abc-def"), 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some("bytes=10-5"), 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some("bytes=-"), 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some("bytes=0-10, 20-30"), 100), RangeDecision::Full);
        assert_eq!(parse_range_header(Some("bytes"), 100), RangeDecision::Full);
    }

    #[test]
    fn explicit_ranges() {
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 100),
            RangeDecision::Partial { start: 0, end: 0 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=10-19"), 100),
            RangeDecision::Partial { start: 10, end: 19 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=90-"), 100),
            RangeDecision::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=50-500"), 100),
            RangeDecision::Partial { start: 50, end: 99 }
        );
        assert_eq!(
            parse_range_header(Some(" BYTES=0-99 "), 100),
            RangeDecision::Partial { start: 0, end: 99 }
        );
    }

    #[test]
    fn suffix_ranges() {
        assert_eq!(
            parse_range_header(Some("bytes=-10"), 100),
            RangeDecision::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-500"), 100),
            RangeDecision::Partial { start: 0, end: 99 }
        );
        assert_eq!(parse_range_header(Some("bytes=-0"), 100), RangeDecision::Unsatisfiable);
    }

    #[test]
    fn unsatisfiable_ranges() {
        assert_eq!(parse_range_header(Some("bytes=100-"), 100), RangeDecision::Unsatisfiable);
        assert_eq!(parse_range_header(Some("bytes=200-300"), 100), RangeDecision::Unsatisfiable);
        assert_eq!(parse_range_header(Some("bytes=0-0"), 0), RangeDecision::Unsatisfiable);
        assert_eq!(parse_range_header(Some("bytes=-5"), 0), RangeDecision::Unsatisfiable);
        assert_eq!(parse_range_header(Some("bytes=0-"), 0), RangeDecision::Unsatisfiable);
    }

    #[test]
    fn content_range_formatting() {
        assert_eq!(content_range(0, 99, 100), "bytes 0-99/100");
        assert_eq!(unsatisfiable_content_range(100), "bytes */100");
    }
}
