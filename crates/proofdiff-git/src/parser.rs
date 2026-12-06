use proofdiff_core::{ChangedFile, ChangedHunk, FileStatus, LineSpan};
use std::path::PathBuf;

/// Parse output of `git -c core.quotepath=false diff --unified=0 --no-color --no-ext-diff`
/// into deterministic `ChangedFile` entries.
///
/// Correctly handles:
/// - New, modified, renamed (pure 100% and edited), copied, and deleted files
/// - Pure deletion hunks (`+c,0` -> `new_span: None`) while preserving `deleted_lines`
/// - File paths containing spaces or UTF-8 characters
/// - Binary files (`Binary files ... differ` / `GIT binary patch`)
/// - Gitlink submodules (`mode 160000`), which are skipped
pub fn parse_unified_diff(raw: &str) -> Vec<ChangedFile> {
    let mut files = Vec::new();
    let mut current: Option<PendingFile> = None;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(pending) = current.take()
                && let Some(finished) = pending.finish()
            {
                files.push(finished);
            }
            let (fallback_old, fallback_new) = parse_diff_git_header(rest);
            current = Some(PendingFile {
                fallback_old,
                fallback_new,
                old_path: None,
                new_path: None,
                status: FileStatus::Modified,
                hunks: Vec::new(),
                current_hunk: None,
                is_binary: false,
                is_submodule: false,
                is_symlink: false,
            });
            continue;
        }

        let Some(pending) = current.as_mut() else {
            continue;
        };

        if let Some(hunk) = parse_hunk_header(line, pending.hunks.len()) {
            if let Some(prev) = pending.current_hunk.take() {
                pending.hunks.push(prev);
            }
            pending.current_hunk = Some(hunk);
            continue;
        }

        if let Some(active_hunk) = pending.current_hunk.as_mut() {
            if let Some(deleted) = line.strip_prefix('-') {
                active_hunk.deleted_lines.push(deleted.to_string());
            }
            // Added lines (`+...`), context lines (` ...`), and `\ No newline at end of file`
            // are handled by line spans and do not require storage here.
            continue;
        }

        // File-level metadata headers before the first hunk.
        if let Some(mode) = line.strip_prefix("new file mode ") {
            pending.status = FileStatus::Added;
            mark_special_mode(pending, mode.trim());
        } else if let Some(mode) = line.strip_prefix("deleted file mode ") {
            pending.status = FileStatus::Deleted;
            mark_special_mode(pending, mode.trim());
        } else if let Some(mode) = line.strip_prefix("old mode ") {
            mark_special_mode(pending, mode.trim());
        } else if let Some(mode) = line.strip_prefix("new mode ") {
            mark_special_mode(pending, mode.trim());
        } else if let Some(rest) = line.strip_prefix("index ") {
            if let Some(mode) = rest.split_whitespace().nth(1) {
                mark_special_mode(pending, mode);
            }
        } else if let Some(from) = line.strip_prefix("rename from ") {
            pending.status = FileStatus::Renamed;
            pending.old_path = Some(unquote_git_path(from));
        } else if let Some(to) = line.strip_prefix("rename to ") {
            pending.status = FileStatus::Renamed;
            pending.new_path = Some(unquote_git_path(to));
        } else if let Some(from) = line.strip_prefix("copy from ") {
            pending.status = FileStatus::Copied;
            pending.old_path = Some(unquote_git_path(from));
        } else if let Some(to) = line.strip_prefix("copy to ") {
            pending.status = FileStatus::Copied;
            pending.new_path = Some(unquote_git_path(to));
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            pending.is_binary = true;
        } else if let Some(path_str) = line.strip_prefix("+++ ") {
            let trimmed = strip_diff_timestamp(path_str);
            if trimmed != "/dev/null" {
                let unquoted = unquote_git_path(trimmed);
                let clean = strip_git_diff_prefix(&unquoted);
                pending.new_path = Some(clean.to_string());
            }
        } else if let Some(path_str) = line.strip_prefix("--- ") {
            let trimmed = strip_diff_timestamp(path_str);
            if trimmed != "/dev/null" && pending.old_path.is_none() {
                let unquoted = unquote_git_path(trimmed);
                let clean = strip_git_diff_prefix(&unquoted);
                pending.old_path = Some(clean.to_string());
            }
        }
    }

    if let Some(pending) = current
        && let Some(finished) = pending.finish()
    {
        files.push(finished);
    }

    files
}

struct PendingFile {
    fallback_old: Option<String>,
    fallback_new: Option<String>,
    old_path: Option<String>,
    new_path: Option<String>,
    status: FileStatus,
    hunks: Vec<ChangedHunk>,
    current_hunk: Option<ChangedHunk>,
    is_binary: bool,
    is_submodule: bool,
    is_symlink: bool,
}

fn mark_special_mode(pending: &mut PendingFile, mode: &str) {
    match mode {
        "160000" => pending.is_submodule = true,
        "120000" => pending.is_symlink = true,
        _ => {}
    }
}

impl PendingFile {
    fn finish(mut self) -> Option<ChangedFile> {
        if self.is_submodule || self.is_symlink {
            return None;
        }
        if let Some(last) = self.current_hunk.take() {
            self.hunks.push(last);
        }

        // Deleted files have `+++ /dev/null`, so prefer `old_path` over `fallback_new`.
        let path = if self.status == FileStatus::Deleted {
            self.old_path
                .clone()
                .or(self.fallback_old.clone())
                .or(self.new_path)
                .or(self.fallback_new)?
        } else {
            self.new_path
                .or(self.fallback_new)
                .or_else(|| self.old_path.clone())
                .or_else(|| self.fallback_old.clone())?
        };

        let old_path = match self.status {
            FileStatus::Renamed | FileStatus::Copied => {
                self.old_path.or(self.fallback_old).map(PathBuf::from)
            }
            _ => None,
        };

        Some(ChangedFile {
            path: PathBuf::from(path),
            old_path,
            status: self.status,
            hunks: self.hunks,
            is_binary: self.is_binary,
        })
    }
}

/// Parse `a/<old> b/<new>` (including C-quoted tokens and directories containing ` b/`)
/// from `diff --git` as a fallback when `+++ b/...` or `rename to` is absent.
fn parse_diff_git_header(rest: &str) -> (Option<String>, Option<String>) {
    let clean = rest.trim_end_matches(['\r', '\n']);

    // 1. If either token is C-quoted (`"a/..." "b/..."`), split by quoted token parser.
    if clean.starts_with('"') || clean.ends_with('"') {
        if let Some((tok1, after)) = take_git_token(clean) {
            let after = after.strip_prefix(' ').unwrap_or(after);
            if let Some((tok2, _)) = take_git_token(after) {
                let old = strip_git_diff_prefix(&unquote_git_path(tok1)).to_string();
                let new = strip_git_diff_prefix(&unquote_git_path(tok2)).to_string();
                return (Some(old), Some(new));
            }
        }
    }

    // 2. Symmetric fast path for non-renamed files (`a/<p> b/<p>`), safely handling ` b/` inside `<p>`.
    if clean.len() >= 5 && clean.len() % 2 == 1 {
        let mid = clean.len() / 2;
        if clean.as_bytes()[mid] == b' ' {
            let left = &clean[..mid];
            let right = &clean[mid + 1..];
            if let (Some(l), Some(r)) = (left.strip_prefix("a/"), right.strip_prefix("b/"))
                && l == r
            {
                return (Some(l.to_string()), Some(r.to_string()));
            }
        }
    }

    // 3. Fallback for unquoted renames.
    if let Some(idx) = clean.rfind(" b/") {
        let left = &clean[..idx];
        let right = &clean[idx + 1..];
        let old = strip_git_diff_prefix(&unquote_git_path(left)).to_string();
        let new = strip_git_diff_prefix(&unquote_git_path(right)).to_string();
        return (Some(old), Some(new));
    }
    (None, None)
}

fn take_git_token(s: &str) -> Option<(&str, &str)> {
    if s.is_empty() {
        return None;
    }
    if s.starts_with('"') {
        let bytes = s.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return Some((&s[..=i], &s[i + 1..]));
            }
            i += 1;
        }
        return None;
    }
    if let Some(idx) = s.find(" \"") {
        Some((&s[..idx], &s[idx..]))
    } else if let Some(idx) = s.find(" b/") {
        Some((&s[..idx], &s[idx..]))
    } else {
        Some((s, ""))
    }
}

/// Strip standard git diff prefixes (`a/`, `b/`) as well as mnemonic prefixes (`i/`, `w/`, `c/`, `o/`).
fn strip_git_diff_prefix(path: &str) -> &str {
    for prefix in ["a/", "b/", "i/", "w/", "c/", "o/"] {
        if let Some(stripped) = path.strip_prefix(prefix) {
            return stripped;
        }
    }
    path
}

/// Strip trailing `\t<timestamp>` if present on `+++`/`---` lines.
fn strip_diff_timestamp(s: &str) -> &str {
    s.split('\t').next().unwrap_or(s)
}

/// Unquote C-style git quoted paths (`"a/foo \"bar\"\303\251.ts"`) while preserving trailing spaces.
fn unquote_git_path(s: &str) -> String {
    let trimmed = s.trim_end_matches(['\r', '\n']);
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed.as_bytes()[1..trimmed.len() - 1];
        let mut out: Vec<u8> = Vec::with_capacity(inner.len());
        let mut i = 0;
        while i < inner.len() {
            if inner[i] == b'\\' && i + 1 < inner.len() {
                i += 1;
                match inner[i] {
                    b'"' => {
                        out.push(b'"');
                        i += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        // Decode up to 3 octal digits into a raw UTF-8 byte.
                        let mut val = (inner[i] - b'0') as u16;
                        i += 1;
                        for _ in 0..2 {
                            if i < inner.len() && (b'0'..=b'7').contains(&inner[i]) {
                                val = val * 8 + (inner[i] - b'0') as u16;
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => {
                        out.push(b'\\');
                        out.push(other);
                        i += 1;
                    }
                }
            } else {
                out.push(inner[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    } else {
        trimmed.to_string()
    }
}

/// Parse a unified diff hunk header `@@ -a[,b] +c[,d] @@...`.
fn parse_hunk_header(line: &str, hunk_id: usize) -> Option<ChangedHunk> {
    let rest = line.strip_prefix("@@ ")?;
    let end_marker = rest.find(" @@")?;
    let range_spec = &rest[..end_marker];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;

    let (old_start, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;

    let new_span = if new_count == 0 {
        None
    } else {
        LineSpan::new(new_start, new_start.saturating_add(new_count - 1))
    };

    Some(ChangedHunk {
        hunk_id,
        old_start,
        old_count,
        new_span,
        deleted_lines: Vec::new(),
    })
}

fn parse_range_pair(spec: &str) -> Option<(usize, usize)> {
    if let Some((start_s, count_s)) = spec.split_once(',') {
        Some((start_s.parse().ok()?, count_s.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modifications_pure_deletions_renames_binary_and_submodules() {
        let diff = "\
diff --git a/src/auth.ts b/src/auth.ts
index 1111111..2222222 100644
--- a/src/auth.ts
+++ b/src/auth.ts
@@ -10,2 +10,3 @@ export function canEdit(user: User) {
-  if (user.role === 'admin') {
-    return true;
+  if (user.role === 'admin' && user.active) {
+    return true;
+  }
@@ -25,2 +26,0 @@
-  assert(oldCheck);
-  legacy();
diff --git a/src/old name.ts b/src/new name.ts
similarity index 100%
rename from src/old name.ts
rename to src/new name.ts
diff --git a/assets/logo.png b/assets/logo.png
new file mode 100644
Binary files /dev/null and b/assets/logo.png differ
diff --git a/vendor/sub b/vendor/sub
new file mode 160000
index 0000000..abcdef1
--- /dev/null
+++ b/vendor/sub
@@ -0,0 +1 @@
+Subproject commit abcdef1
";

        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 3, "submodule must be excluded");

        let auth = &files[0];
        assert_eq!(auth.path, PathBuf::from("src/auth.ts"));
        assert_eq!(auth.status, FileStatus::Modified);
        assert_eq!(auth.hunks.len(), 2);
        assert_eq!(auth.hunks[0].new_span, LineSpan::new(10, 12));
        assert_eq!(auth.hunks[0].deleted_lines.len(), 2);
        assert_eq!(auth.hunks[1].new_span, None, "pure deletion emits no span");
        assert_eq!(
            auth.hunks[1].deleted_lines,
            vec!["  assert(oldCheck);", "  legacy();"]
        );

        let renamed = &files[1];
        assert_eq!(renamed.path, PathBuf::from("src/new name.ts"));
        assert_eq!(renamed.old_path, Some(PathBuf::from("src/old name.ts")));
        assert_eq!(renamed.status, FileStatus::Renamed);
        assert!(renamed.hunks.is_empty());

        let binary = &files[2];
        assert_eq!(binary.path, PathBuf::from("assets/logo.png"));
        assert!(binary.is_binary);
    }

    #[test]
    fn parses_single_line_hunk_without_comma_count() {
        let diff = "\
diff --git a/app.py b/app.py
--- a/app.py
+++ b/app.py
@@ -4 +4 @@ def check(x):
-    return x > 0
+    return x >= 0
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].hunks[0].new_span, LineSpan::new(4, 4));
    }

    #[test]
    fn parses_quoted_octal_paths_b_in_dirname_deleted_trailing_spaces_and_skips_symlinks() {
        let diff = concat!(
            "diff --git a/src/foo b/bin.png b/src/foo b/bin.png\n",
            "new file mode 100644\n",
            "Binary files /dev/null and b/src/foo b/bin.png differ\n",
            "diff --git \"a/src/quote\\\"file.png\" \"b/src/quote\\\"file.png\"\n",
            "new file mode 100644\n",
            "Binary files /dev/null and \"b/src/quote\\\"file.png\" differ\n",
            "diff --git a/src/foo b/old.ts b/src/foo b/old.ts\n",
            "deleted file mode 100644\n",
            "--- a/src/foo b/old.ts\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-export const old = 1;\n",
            "diff --git \"a/src/caf\\303\\251.ts\" \"b/src/caf\\303\\251.ts\"\n",
            "--- \"a/src/caf\\303\\251.ts\"\n",
            "+++ \"b/src/caf\\303\\251.ts\"\n",
            "@@ -1 +1 @@\n",
            "-export const x = 1;\n",
            "+export const x = 2;\n",
            "diff --git a/src/space.ts  b/src/space.ts \n",
            "--- a/src/space.ts \n",
            "+++ b/src/space.ts \n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
            "diff --git a/src/link.ts b/src/link.ts\n",
            "new file mode 120000\n",
            "--- /dev/null\n",
            "+++ b/src/link.ts\n",
            "@@ -0,0 +1 @@\n",
            "+/etc/passwd\n",
        );

        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 5, "symlink mode 120000 must be skipped");
        assert_eq!(files[0].path, PathBuf::from("src/foo b/bin.png"));
        assert!(files[0].is_binary);
        assert_eq!(files[1].path, PathBuf::from("src/quote\"file.png"));
        assert!(files[1].is_binary);
        assert_eq!(files[2].path, PathBuf::from("src/foo b/old.ts"));
        assert_eq!(files[2].status, FileStatus::Deleted);
        assert_eq!(files[3].path, PathBuf::from("src/café.ts"));
        assert_eq!(files[4].path, PathBuf::from("src/space.ts "));
    }
}
