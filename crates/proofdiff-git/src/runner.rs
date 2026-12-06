use crate::error::GitError;
use crate::parser::parse_unified_diff;
use proofdiff_core::{ChangedFile, ChangedHunk, DiffTarget, FileStatus, LineIndex, LineSpan};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Git's well-known empty tree object hash, used when diffing repositories with unborn `HEAD`.
const EMPTY_TREE_HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Resolve the canonical git repository top-level directory containing `path`.
pub fn repo_root(path: &Path) -> Result<PathBuf, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;

    if !output.status.success() {
        return Err(GitError::NotAGitRepo(path.to_path_buf()));
    }

    let root = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\n', '\r'])
        .to_string();
    Ok(PathBuf::from(root))
}

/// Collect all diff-touched files and line hunks for `target` without modifying the repository.
pub fn collect_diff(repo: &Path, target: &DiffTarget) -> Result<Vec<ChangedFile>, GitError> {
    let mut args = vec![
        "-c".to_string(),
        "core.quotepath=false".to_string(),
        "-c".to_string(),
        "diff.noprefix=false".to_string(),
        "-c".to_string(),
        "diff.mnemonicPrefix=false".to_string(),
        "diff".to_string(),
        "--unified=0".to_string(),
        "--no-color".to_string(),
        "--no-ext-diff".to_string(),
        "--diff-filter=AMCR".to_string(),
        "--find-renames=50%".to_string(),
    ];

    match target {
        DiffTarget::WorkingTree => {
            if has_head_commit(repo)? {
                args.push("HEAD".to_string());
            } else {
                args.push(EMPTY_TREE_HASH.to_string());
            }
            args.push("--".to_string());
        }
        DiffTarget::Staged => {
            args.push("--cached".to_string());
            args.push("--".to_string());
        }
        DiffTarget::BaseRef { base } => {
            let base_oid = resolve_commit_oid(repo, base)?;
            args.push(format!("{base_oid}...HEAD"));
            args.push("--".to_string());
        }
    }

    let raw_diff = run_git_stdout(repo, &args)?;
    let mut files = parse_unified_diff(&raw_diff);

    // In WorkingTree mode, also include untracked non-ignored files (e.g. newly generated AI files).
    if matches!(target, DiffTarget::WorkingTree) {
        let already_seen: BTreeSet<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let untracked = list_untracked_files(repo)?;
        for rel_path in untracked {
            if already_seen.contains(&rel_path) {
                continue;
            }
            let full = repo.join(&rel_path);
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let bytes = fs::read(&full).map_err(|source| GitError::ReadFailed {
                path: full.clone(),
                source,
            })?;
            let is_binary = looks_binary(&bytes);
            let hunks = if is_binary {
                Vec::new()
            } else {
                let idx = LineIndex::new(&bytes);
                match LineSpan::new(1, idx.line_count()) {
                    Some(span) => vec![ChangedHunk {
                        hunk_id: 0,
                        old_start: 0,
                        old_count: 0,
                        new_span: Some(span),
                        deleted_lines: Vec::new(),
                    }],
                    None => Vec::new(),
                }
            };
            files.push(ChangedFile {
                path: rel_path,
                old_path: None,
                status: FileStatus::Untracked,
                hunks,
                is_binary,
            });
        }
    }

    // Canonical deterministic ordering across all diff modes.
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Read the exact file bytes matching `target` so Tree-sitter offsets never drift from git hunks:
/// - `WorkingTree`: reads from disk (`repo.join(rel_path)`)
/// - `Staged`: reads from the git index (`git show :<rel_path>`)
/// - `BaseRef`: reads from `HEAD` (`git show HEAD:<rel_path>`)
pub fn read_target_bytes(
    repo: &Path,
    target: &DiffTarget,
    rel_path: &Path,
) -> Result<Vec<u8>, GitError> {
    match target {
        DiffTarget::WorkingTree => {
            let full = repo.join(rel_path);
            let meta = fs::symlink_metadata(&full).map_err(|source| GitError::ReadFailed {
                path: full.clone(),
                source,
            })?;
            if meta.file_type().is_symlink() {
                return Err(GitError::SymlinkNotAllowed(full));
            }
            fs::read(&full).map_err(|source| GitError::ReadFailed { path: full, source })
        }
        DiffTarget::Staged => {
            let spec = format!(":{}", git_rel_path(rel_path));
            run_git_bytes(repo, &["show", &spec])
        }
        DiffTarget::BaseRef { .. } => {
            let spec = format!("HEAD:{}", git_rel_path(rel_path));
            run_git_bytes(repo, &["show", &spec])
        }
    }
}

/// Resolve and validate a user-supplied git ref into a canonical commit OID.
///
/// Prevents git option injection (e.g. `--base --output=/tmp/pwn` or `--ext-diff`).
fn resolve_commit_oid(repo: &Path, base: &str) -> Result<String, GitError> {
    if base.is_empty()
        || base.starts_with('-')
        || base
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\0')
    {
        return Err(GitError::InvalidRef(base.to_string()));
    }
    let rev = format!("{base}^{{commit}}");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--end-of-options", &rev])
        .output()?;
    if !output.status.success() {
        return Err(GitError::InvalidRef(base.to_string()));
    }
    let oid = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\n', '\r'])
        .to_string();
    if oid.len() < 40 || !oid.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(GitError::InvalidRef(base.to_string()));
    }
    Ok(oid)
}

fn has_head_commit(repo: &Path) -> Result<bool, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()?;
    Ok(output.status.success())
}

const IGNORED_UNTRACKED_DIRS: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "target",
    "dist",
    "build",
    "coverage",
    ".next",
    ".turbo",
    ".vite",
    ".vitest",
    ".jest-cache",
    ".cache",
];

fn is_ignored_untracked_path(path: &Path) -> bool {
    path.components().any(|comp| {
        comp.as_os_str()
            .to_str()
            .is_some_and(|seg| IGNORED_UNTRACKED_DIRS.contains(&seg))
    })
}

fn list_untracked_files(repo: &Path) -> Result<Vec<PathBuf>, GitError> {
    let bytes = run_git_bytes(
        repo,
        &[
            "-c",
            "core.quotepath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    let mut paths = Vec::new();
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let path = PathBuf::from(String::from_utf8_lossy(entry).into_owned());
        if !is_ignored_untracked_path(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn looks_binary(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8192)];
    probe.contains(&0)
}

fn git_rel_path(rel_path: &Path) -> String {
    rel_path.to_string_lossy().replace('\\', "/")
}

fn run_git_stdout(repo: &Path, args: &[String]) -> Result<String, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git invocation");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        git(tmp.path(), &["init", "-b", "main"]);
        git(tmp.path(), &["config", "user.email", "test@proofdiff.dev"]);
        git(tmp.path(), &["config", "user.name", "ProofDiff Test"]);
        tmp
    }

    #[test]
    fn collects_working_tree_staged_and_untracked_accurately() {
        let tmp = init_repo();
        let p = tmp.path();
        fs::create_dir_all(p.join("src")).unwrap();
        fs::write(
            p.join("src/a.ts"),
            "export const a = (x: number) => x > 1;\n",
        )
        .unwrap();
        git(p, &["add", "."]);
        git(p, &["commit", "-m", "initial"]);

        // Stage one change, then add an unstaged edit on top, plus an untracked file.
        fs::write(
            p.join("src/a.ts"),
            "export const a = (x: number) => x >= 1;\n",
        )
        .unwrap();
        git(p, &["add", "src/a.ts"]);
        fs::write(
            p.join("src/a.ts"),
            "export const a = (x: number) => x >= 2;\nexport const b = 3;\n",
        )
        .unwrap();
        fs::write(p.join("src/new.py"), "def ok(x):\n    return x == 1\n").unwrap();

        let staged = collect_diff(p, &DiffTarget::Staged).unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].path, PathBuf::from("src/a.ts"));
        let staged_bytes =
            read_target_bytes(p, &DiffTarget::Staged, Path::new("src/a.ts")).unwrap();
        assert_eq!(
            String::from_utf8(staged_bytes).unwrap(),
            "export const a = (x: number) => x >= 1;\n"
        );

        let wt = collect_diff(p, &DiffTarget::WorkingTree).unwrap();
        assert_eq!(wt.len(), 2);
        assert_eq!(wt[0].path, PathBuf::from("src/a.ts"));
        assert_eq!(wt[1].path, PathBuf::from("src/new.py"));
        assert_eq!(wt[1].status, FileStatus::Untracked);
        assert_eq!(wt[1].hunks[0].new_span, LineSpan::new(1, 2));
    }

    #[test]
    fn rejects_git_flag_injection_in_base_ref_and_skips_tracked_symlinks() {
        let tmp = init_repo();
        let p = tmp.path();
        fs::write(p.join("a.ts"), "export const x = 1;\n").unwrap();
        git(p, &["add", "."]);
        git(p, &["commit", "-m", "init"]);

        // C1 regression: `--output=...` must be rejected and NEVER create any file on disk.
        let pwn_path = p.join("should_never_exist");
        let malicious = format!("--output={}", pwn_path.display());
        let err = collect_diff(p, &DiffTarget::BaseRef { base: malicious }).unwrap_err();
        assert!(matches!(err, GitError::InvalidRef(_)));
        assert!(!pwn_path.exists());
        assert!(!p.join("should_never_exist...HEAD").exists());

        // H3 regression: tracked symlinks (mode 120000) — broken or external — must be skipped.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/nonexistent/does_not_exist.ts", p.join("broken.ts"))
                .unwrap();
            git(p, &["add", "broken.ts"]);
            let diff = collect_diff(p, &DiffTarget::WorkingTree).unwrap();
            assert!(
                !diff.iter().any(|f| f.path == Path::new("broken.ts")),
                "mode 120000 symlink must be skipped by diff parser"
            );
            assert!(matches!(
                read_target_bytes(p, &DiffTarget::WorkingTree, Path::new("broken.ts")),
                Err(GitError::SymlinkNotAllowed(_))
            ));
        }
    }

    #[test]
    fn ignores_untracked_vendor_and_venv_directories_without_gitignore() {
        let tmp = init_repo();
        let p = tmp.path();
        fs::create_dir_all(p.join("src")).unwrap();
        fs::write(p.join("src/a.ts"), "export const a = 1;\n").unwrap();
        git(p, &["add", "."]);
        git(p, &["commit", "-m", "init"]);

        fs::create_dir_all(p.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(p.join(".venv/lib")).unwrap();
        fs::write(p.join("node_modules/pkg/index.js"), "try {} catch {}\n").unwrap();
        fs::write(p.join(".venv/lib/mod.py"), "def f(): pass\n").unwrap();
        fs::write(p.join("src/new.ts"), "export const b = 2;\n").unwrap();

        let wt = collect_diff(p, &DiffTarget::WorkingTree).unwrap();
        let paths: Vec<PathBuf> = wt.into_iter().map(|f| f.path).collect();
        assert_eq!(paths, vec![PathBuf::from("src/new.ts")]);
    }
}
