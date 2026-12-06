use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// What git diff range ProofDiff inspects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DiffTarget {
    /// Working tree changes relative to `HEAD` (plus untracked non-ignored files).
    WorkingTree,
    /// Staged index changes (`git diff --cached`), reading source bytes from the git index.
    Staged,
    /// Merge-base diff against a base ref (`<base>...HEAD`), ideal for Pull Requests / CI.
    BaseRef { base: String },
}

/// Git file modification status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Added,
    Modified,
    Renamed,
    Copied,
    Deleted,
    Untracked,
}

/// 1-based inclusive line span `[start, end]` in the post-diff file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LineSpan {
    pub start: usize,
    pub end: usize,
}

impl LineSpan {
    pub const fn new(start: usize, end: usize) -> Option<Self> {
        if start == 0 || start > end {
            None
        } else {
            Some(Self { start, end })
        }
    }
}

/// A single unified diff hunk parsed from `git diff --unified=0`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedHunk {
    /// Deterministic 0-based hunk index within the file.
    pub hunk_id: usize,
    pub old_start: usize,
    pub old_count: usize,
    /// Post-diff added/modified line span (`None` for pure deletions where `new_count == 0`).
    pub new_span: Option<LineSpan>,
    /// Raw deleted lines (without leading `-`), retained for M1 removed-assertion smell detection.
    pub deleted_lines: Vec<String>,
}

/// A single changed file extracted from git diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Relative path inside the repository (post-rename).
    pub path: PathBuf,
    /// Original path if renamed/copied.
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    pub hunks: Vec<ChangedHunk>,
    pub is_binary: bool,
}

/// Half-open byte range `[start, end)` in a raw source buffer corresponding to a changed hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ChangedByteSpan {
    pub hunk_id: usize,
    pub start: usize,
    pub end: usize,
}

impl ChangedByteSpan {
    /// Returns `true` if this span overlaps the half-open byte range `[start, end)`.
    #[inline]
    pub const fn intersects(self, start: usize, end: usize) -> bool {
        self.start < end && start < self.end
    }
}

/// Find the first `hunk_id` whose byte span intersects `[start, end)` in O(log H).
///
/// Expects `spans` to be sorted and disjoint (as produced by `LineIndex::hunks_to_byte_spans`).
pub fn intersecting_hunk(spans: &[ChangedByteSpan], start: usize, end: usize) -> Option<usize> {
    if start >= end || spans.is_empty() {
        return None;
    }
    let idx = spans.partition_point(|span| span.end <= start);
    spans
        .get(idx)
        .filter(|span| span.intersects(start, end))
        .map(|span| span.hunk_id)
}

/// Lossless, O(N) byte-offset line index handling LF, CRLF, UTF-8 BOM, and multibyte characters.
#[derive(Debug, Clone)]
pub struct LineIndex {
    /// Byte offsets where each 1-based line begins, plus a trailing sentinel `len`.
    /// For empty files, `line_starts` is `[0]` and `line_count()` is `0`.
    line_starts: Vec<usize>,
}

impl LineIndex {
    /// Build a `LineIndex` over raw file bytes in O(N).
    pub fn new(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self {
                line_starts: vec![0],
            };
        }

        let mut line_starts = Vec::with_capacity(bytes.len() / 32 + 2);
        line_starts.push(0);

        for (idx, &b) in bytes.iter().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }

        if *line_starts.last().unwrap_or(&0) != bytes.len() {
            line_starts.push(bytes.len());
        }

        Self { line_starts }
    }

    /// Total number of logical lines in the buffer.
    #[inline]
    pub fn line_count(&self) -> usize {
        self.line_starts.len().saturating_sub(1)
    }

    /// Convert a 1-based inclusive `LineSpan` to a half-open byte range `[start, end)`.
    pub fn line_span_to_bytes(&self, span: LineSpan) -> Option<(usize, usize)> {
        let total = self.line_count();
        if total == 0 || span.start == 0 || span.start > total || span.start > span.end {
            return None;
        }
        let clamped_end = span.end.min(total);
        let start_byte = self.line_starts[span.start - 1];
        let end_byte = self.line_starts[clamped_end];
        if start_byte < end_byte {
            Some((start_byte, end_byte))
        } else {
            None
        }
    }

    /// Convert changed hunks into sorted, non-empty `ChangedByteSpan`s.
    pub fn hunks_to_byte_spans(&self, hunks: &[ChangedHunk]) -> Vec<ChangedByteSpan> {
        let mut out = Vec::with_capacity(hunks.len());
        for hunk in hunks {
            if let Some(span) = hunk.new_span
                && let Some((start, end)) = self.line_span_to_bytes(span)
            {
                out.push(ChangedByteSpan {
                    hunk_id: hunk.hunk_id,
                    start,
                    end,
                });
            }
        }
        out.sort_by_key(|s| (s.start, s.end, s.hunk_id));
        out
    }

    /// Convert a byte offset to 1-based `(line, column)` where `column` counts Unicode scalar values.
    pub fn offset_to_line_col(&self, source: &[u8], byte_offset: usize) -> (usize, usize) {
        let total = self.line_count();
        if total == 0 {
            return (1, 1);
        }
        let clamped = byte_offset.min(source.len());
        // Upper bound in line_starts[0..total]: last line start <= clamped.
        let line_idx = match self.line_starts[..total].binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let prefix = &source[line_start..clamped];
        let col = String::from_utf8_lossy(prefix).chars().count() + 1;
        (line_idx + 1, col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_lf_crlf_utf8_and_empty_buffers() {
        let empty = LineIndex::new(b"");
        assert_eq!(empty.line_count(), 0);
        assert_eq!(empty.line_span_to_bytes(LineSpan::new(1, 1).unwrap()), None);

        let lf = b"alpha\nbeta\ngamma";
        let idx = LineIndex::new(lf);
        assert_eq!(idx.line_count(), 3);
        assert_eq!(
            idx.line_span_to_bytes(LineSpan::new(2, 2).unwrap()),
            Some((6, 11))
        );
        assert_eq!(
            idx.line_span_to_bytes(LineSpan::new(3, 3).unwrap()),
            Some((11, 16))
        );

        let crlf = "olá\r\nmundo\r\n".as_bytes();
        let crlf_idx = LineIndex::new(crlf);
        assert_eq!(crlf_idx.line_count(), 2);
        // "olá" is 4 UTF-8 bytes ("o"=1, "l"=1, "á"=2), "\r\n" is 2 bytes => line 2 starts at 6
        assert_eq!(
            crlf_idx.line_span_to_bytes(LineSpan::new(2, 2).unwrap()),
            Some((6, 13))
        );
        // Byte offset 3 is inside "á" -> still line 1; byte offset 4 is '\r' (char col 4)
        assert_eq!(crlf_idx.offset_to_line_col(crlf, 4), (1, 4));
        assert_eq!(crlf_idx.offset_to_line_col(crlf, 6), (2, 1));
    }

    #[test]
    fn handles_trailing_newline_without_phantom_line() {
        let src = b"a\nb\n";
        let idx = LineIndex::new(src);
        assert_eq!(idx.line_count(), 2);
        assert_eq!(
            idx.line_span_to_bytes(LineSpan::new(1, 2).unwrap()),
            Some((0, 4))
        );
    }

    #[test]
    fn intersecting_hunk_uses_strict_half_open_bounds() {
        let spans = vec![
            ChangedByteSpan {
                hunk_id: 0,
                start: 0,
                end: 5,
            },
            ChangedByteSpan {
                hunk_id: 1,
                start: 10,
                end: 15,
            },
        ];
        // Adjacent non-overlapping intervals [5, 10) must NOT intersect [0, 5) or [10, 15).
        assert_eq!(intersecting_hunk(&spans, 5, 10), None);
        assert_eq!(intersecting_hunk(&spans, 15, 20), None);
        assert_eq!(intersecting_hunk(&spans, 4, 5), Some(0));
        assert_eq!(intersecting_hunk(&spans, 9, 11), Some(1));
        assert_eq!(intersecting_hunk(&spans, 10, 10), None);
    }
}
