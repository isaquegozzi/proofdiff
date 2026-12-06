//! Strategy A: Ephemeral Per-Worker Shadow Workspace Pool, shallow `node_modules`
//! symlink farm, process-group (`killpg`) isolated command execution, stillborn
//! error classifier, and crash/Ctrl+C/SIGKILL orphan cleanup.

use crate::error::CoreError;
use crate::mutator::{Mutant, apply_mutant_to_bytes};
use crate::report::{IsolationPolicy, assert_within_shadow};
use ignore::WalkBuilder;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_CAPTURED_STREAM_BYTES: usize = 256 * 1024;
const SKIPPED_MIRROR_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".pytest_cache",
    ".next",
    ".turbo",
    ".vite",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".jest-cache",
];
const SKIPPED_NODE_MODULES_CACHES: &[&str] = &[".vite", ".cache", ".vitest", ".jest-cache"];

static RUN_SEQ: AtomicU64 = AtomicU64::new(0);
static SIGNAL_HANDLER_INIT: OnceLock<()> = OnceLock::new();
static ACTIVE_POOLS: OnceLock<Mutex<Vec<PoolCleanupEntry>>> = OnceLock::new();

#[derive(Clone)]
struct PoolCleanupEntry {
    run_root: PathBuf,
    active_pgids: ActivePgids,
}

/// Shared registry of active child process-group IDs and cancellation flag.
#[derive(Debug, Clone, Default)]
pub struct ActivePgids {
    pgids: Arc<Mutex<HashSet<u32>>>,
    cancelled: Arc<AtomicBool>,
}

impl ActivePgids {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a child PGID under lock. Returns `false` (and kills the PGID immediately)
    /// if cancellation was already triggered between `spawn()` and `register()`.
    pub fn register(&self, pgid: u32) -> bool {
        if let Ok(mut guard) = self.pgids.lock() {
            if self.is_cancelled() {
                #[cfg(unix)]
                send_pgid_signal(pgid, rustix::process::Signal::KILL);
                return false;
            }
            guard.insert(pgid);
            return true;
        }
        false
    }

    pub fn unregister(&self, pgid: u32) {
        if let Ok(mut guard) = self.pgids.lock() {
            guard.remove(&pgid);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Terminate every active child process group cleanly (`SIGTERM` -> grace -> `SIGKILL`).
    pub fn kill_all(&self, grace_ms: u64) {
        self.cancel();
        let snapshot: Vec<u32> = self
            .pgids
            .lock()
            .map(|g| g.iter().copied().collect())
            .unwrap_or_default();
        if snapshot.is_empty() {
            return;
        }
        #[cfg(unix)]
        {
            for &pgid in &snapshot {
                send_pgid_signal(pgid, rustix::process::Signal::TERM);
            }
            std::thread::sleep(Duration::from_millis(grace_ms.min(300)));
            for &pgid in &snapshot {
                send_pgid_signal(pgid, rustix::process::Signal::KILL);
            }
        }
        #[cfg(not(unix))]
        let _ = grace_ms;
    }
}

/// Result of running a test runner subprocess in its own process group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolatedExecResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
}

/// A single isolated worker directory under `/tmp/proofdiff-<pid>-<run_id>/w<k>`.
#[derive(Debug, Clone)]
pub struct WorkerShadowDir {
    root: PathBuf,
}

impl WorkerShadowDir {
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Write a mutant's byte edit strictly inside this worker shadow dir, execute `f`,
    /// and unconditionally restore the original bytes (even on panic or error).
    pub fn with_mutant<T>(
        &self,
        mutant: &Mutant,
        orig_bytes: &[u8],
        f: impl FnOnce(&Path) -> Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        let target = self.root.join(&mutant.file);
        let safe_target = assert_within_shadow(&self.root, &target)?;
        let mutated = apply_mutant_to_bytes(orig_bytes, mutant)?;

        if let Some(parent) = safe_target.parent() {
            fs::create_dir_all(parent)?;
        }

        struct RestoreGuard<'a> {
            path: PathBuf,
            orig_bytes: &'a [u8],
        }
        impl Drop for RestoreGuard<'_> {
            fn drop(&mut self) {
                let _ = fs::write(&self.path, self.orig_bytes);
            }
        }

        let _guard = RestoreGuard {
            path: safe_target.clone(),
            orig_bytes,
        };
        fs::write(&safe_target, mutated)?;
        f(&self.root)
    }
}

/// Ephemeral per-worker shadow workspace pool with RAII `Drop` and `Ctrl+C`/`SIGTERM` cleanup.
pub struct ShadowPool {
    run_root: PathBuf,
    workers: Vec<WorkerShadowDir>,
    active_pgids: ActivePgids,
    kill_grace_ms: u64,
}

impl ShadowPool {
    /// Create `worker_count` isolated shadow workspaces in `/tmp/proofdiff-<pid>-<id>/w<0..K-1>`.
    ///
    /// Strictly read-only on `orig_root`. Overlays `target_overlays` (e.g. git index or `HEAD`
    /// bytes for `--staged` / `--base`) so worker contents match the exact diffed revision.
    pub fn create(
        orig_root: &Path,
        target_overlays: &BTreeMap<PathBuf, Vec<u8>>,
        worker_count: usize,
        policy: &IsolationPolicy,
    ) -> Result<Self, CoreError> {
        sweep_orphan_shadow_dirs();
        ensure_signal_handler();

        let canonical_orig = orig_root.canonicalize()?;
        let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let run_root = std::env::temp_dir().join(format!(
            "proofdiff-{}-{}-{:x}",
            std::process::id(),
            seq,
            nanos & 0xFFFF_FFFF
        ));
        fs::create_dir_all(&run_root)?;
        let canonical_run_root = run_root.canonicalize()?;

        let active_pgids = ActivePgids::new();
        register_pool(&canonical_run_root, &active_pgids);

        // Collect mirrorable files once from `orig_root` (read-only).
        let files_to_mirror = collect_mirror_files(&canonical_orig)?;
        let node_modules_dirs = collect_node_modules_dirs(&canonical_orig);

        let k = worker_count.max(1);
        let mut workers = Vec::with_capacity(k);

        let build_result: Result<(), CoreError> = (|| {
            for idx in 0..k {
                if active_pgids.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                let w_dir = canonical_run_root.join(format!("w{idx}"));
                fs::create_dir_all(&w_dir)?;
                mirror_files_into(&canonical_orig, &w_dir, &files_to_mirror)?;
                apply_overlays(&w_dir, target_overlays)?;
                for rel_nm in &node_modules_dirs {
                    build_node_modules_farm(&canonical_orig, &w_dir, rel_nm)?;
                }
                workers.push(WorkerShadowDir { root: w_dir });
            }
            Ok(())
        })();

        if let Err(e) = build_result {
            unregister_pool(&canonical_run_root);
            let _ = fs::remove_dir_all(&canonical_run_root);
            return Err(e);
        }

        Ok(Self {
            run_root: canonical_run_root,
            workers,
            active_pgids,
            kill_grace_ms: policy.kill_grace_ms,
        })
    }

    pub fn run_root(&self) -> &Path {
        &self.run_root
    }

    pub fn workers(&self) -> &[WorkerShadowDir] {
        &self.workers
    }

    pub fn active_pgids(&self) -> &ActivePgids {
        &self.active_pgids
    }
}

impl Drop for ShadowPool {
    fn drop(&mut self) {
        self.active_pgids.kill_all(self.kill_grace_ms);
        unregister_pool(&self.run_root);
        let _ = fs::remove_dir_all(&self.run_root);
    }
}

/// Sweep stale `/tmp/proofdiff-<pid>-*` directories left behind by prior `SIGKILL` crashes.
///
/// Only removes directories whose `<pid>` is dead (`ESRCH`) AND older than 10 seconds.
pub fn sweep_orphan_shadow_dirs() {
    sweep_orphan_shadow_dirs_in(&std::env::temp_dir(), Duration::from_secs(10));
}

fn sweep_orphan_shadow_dirs_in(base_dir: &Path, min_age: Duration) {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("proofdiff-") else {
            continue;
        };
        let Some((pid_str, _)) = rest.split_once('-') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() || is_pid_alive(pid) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .unwrap_or_default();
        if age >= min_age {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Execute `cmd` in an isolated OS process group with strict timeout, output-cap pipe draining,
/// and `SIGTERM` -> grace -> `SIGKILL` process-group termination (zero orphan processes).
pub fn run_command_isolated(
    cmd: &mut Command,
    timeout: Duration,
    kill_grace_ms: u64,
    active_pgids: &ActivePgids,
) -> Result<IsolatedExecResult, CoreError> {
    if active_pgids.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let started = Instant::now();
    let mut child = cmd.spawn()?;
    let pgid = child.id();
    if !active_pgids.register(pgid) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(CoreError::Cancelled);
    }

    struct PgidGuard<'a> {
        pgids: &'a ActivePgids,
        pgid: u32,
    }
    impl Drop for PgidGuard<'_> {
        fn drop(&mut self) {
            self.pgids.unregister(self.pgid);
        }
    }
    let _pgid_guard = PgidGuard {
        pgids: active_pgids,
        pgid,
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || drain_capped(stdout_pipe));
    let err_handle = std::thread::spawn(move || drain_capped(stderr_pipe));

    let mut timed_out = false;
    let mut cancelled = false;
    let mut sleep_ms = 2u64;

    let exit_status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if active_pgids.is_cancelled() {
            cancelled = true;
            terminate_process_group(&mut child, pgid, kill_grace_ms);
            break child.wait()?;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            terminate_process_group(&mut child, pgid, kill_grace_ms);
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(sleep_ms));
        sleep_ms = (sleep_ms * 2).min(15);
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    let duration_ms = started.elapsed().as_millis() as u64;

    Ok(IsolatedExecResult {
        exit_code: exit_status.code(),
        stdout,
        stderr,
        timed_out,
        cancelled,
        duration_ms,
    })
}

/// Detect stillborn syntax / parse / TypeScript compile errors so they are classified as
/// `CompileError` (excluded from denominator) rather than false kills.
///
/// Deliberately excludes runtime `JSON.parse` `SyntaxError`s and normal `AssertionError`s
/// (even when an asserted string contains substrings like `"TS2340"`).
pub fn is_stillborn_output(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stdout}\n{stderr}");

    // Runtime JSON parsing failures and test assertion failures are genuine mutant kills!
    const RUNTIME_EXCLUSIONS: &[&str] = &[
        "Unexpected end of JSON input",
        "is not valid JSON",
        "in JSON at position",
        "at JSON.parse",
        "JSONDecodeError",
    ];
    if RUNTIME_EXCLUSIONS.iter().any(|ex| combined.contains(ex)) {
        return false;
    }

    // Unambiguous parse / compile / transpile failure markers.
    const DEFINITE_MARKERS: &[&str] = &[
        "IndentationError:",
        "TabError:",
        "Transform failed with",
        "Failed to parse source for import analysis",
        "Unable to compile TypeScript",
        "TSError:",
        "SyntaxError: Unexpected token",
        "SyntaxError: Unexpected identifier",
        "SyntaxError: Unexpected end of input",
        "SyntaxError: Missing ",
        "SyntaxError: Illegal ",
        "SyntaxError: Cannot use import",
        "SyntaxError: await is only valid",
        "SyntaxError: invalid syntax",
        "SyntaxError: expected ",
        "SyntaxError: unterminated ",
    ];
    if DEFINITE_MARKERS.iter().any(|m| combined.contains(m)) {
        return true;
    }

    // Match structured TypeScript compiler diagnostic codes (`error TS1234` or `TS2322:`).
    if contains_ts_diagnostic_code(&combined) {
        return true;
    }

    // Generic `SyntaxError:` only counts as stillborn when accompanied by load/collection failure
    // markers (never when a test suite ran and hit an `AssertionError`).
    if combined.contains("SyntaxError:")
        && !combined.contains("AssertionError")
        && (combined.contains("ERROR collecting")
            || combined.contains("Test suite failed to run")
            || combined.contains("Syntax Error"))
    {
        return true;
    }

    false
}

/// Match `error TSdddd` or `TSdddd:` (where `dddd` is 4 ASCII digits, e.g. `TS2322:`)
/// without matching arbitrary payload strings like `"TS2340"`.
fn contains_ts_diagnostic_code(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, win) in bytes.windows(6).enumerate() {
        if win[0] == b'T' && win[1] == b'S' && win[2..6].iter().all(u8::is_ascii_digit) {
            let preceded_by_error = i >= 6 && &bytes[i - 6..i] == b"error ";
            let followed_by_colon = bytes.get(i + 6).copied() == Some(b':');
            if preceded_by_error || followed_by_colon {
                return true;
            }
        }
    }
    false
}

fn drain_capped<R: Read>(pipe: Option<R>) -> String {
    let Some(mut reader) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < MAX_CAPTURED_STREAM_BYTES {
                    let take = (MAX_CAPTURED_STREAM_BYTES - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn terminate_process_group(child: &mut std::process::Child, pgid: u32, kill_grace_ms: u64) {
    #[cfg(unix)]
    {
        send_pgid_signal(pgid, rustix::process::Signal::TERM);
        let deadline = Instant::now() + Duration::from_millis(kill_grace_ms);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        send_pgid_signal(pgid, rustix::process::Signal::KILL);
        let _ = child.kill();
    }
    #[cfg(not(unix))]
    {
        let _ = (pgid, kill_grace_ms);
        let _ = child.kill();
    }
}

#[cfg(unix)]
fn send_pgid_signal(pgid: u32, sig: rustix::process::Signal) {
    if let Ok(raw) = i32::try_from(pgid)
        && let Some(pid) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(pid, sig);
    }
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return true;
    };
    let Some(p) = rustix::process::Pid::from_raw(raw) else {
        return true;
    };
    !matches!(
        rustix::process::test_kill_process(p),
        Err(rustix::io::Errno::SRCH)
    )
}

#[cfg(not(unix))]
fn is_pid_alive(_pid: u32) -> bool {
    true
}

fn ensure_signal_handler() {
    SIGNAL_HANDLER_INIT.get_or_init(|| {
        let _ = ctrlc::set_handler(|| {
            if let Some(pools) = ACTIVE_POOLS.get()
                && let Ok(list) = pools.lock()
            {
                for entry in list.iter() {
                    entry.active_pgids.kill_all(250);
                }
                for entry in list.iter() {
                    if fs::remove_dir_all(&entry.run_root).is_err() {
                        std::thread::sleep(Duration::from_millis(20));
                        let _ = fs::remove_dir_all(&entry.run_root);
                    }
                }
            }
            std::process::exit(130);
        });
    });
}

fn register_pool(run_root: &Path, active_pgids: &ActivePgids) {
    let pools = ACTIVE_POOLS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut list) = pools.lock() {
        list.push(PoolCleanupEntry {
            run_root: run_root.to_path_buf(),
            active_pgids: active_pgids.clone(),
        });
    }
}

fn unregister_pool(run_root: &Path) {
    if let Some(pools) = ACTIVE_POOLS.get()
        && let Ok(mut list) = pools.lock()
    {
        list.retain(|e| e.run_root != run_root);
    }
}

fn collect_mirror_files(orig_root: &Path) -> Result<Vec<PathBuf>, CoreError> {
    let mut files = Vec::new();
    let walker = WalkBuilder::new(orig_root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .follow_links(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_str().unwrap_or_default();
            !SKIPPED_MIRROR_DIRS.contains(&name)
        })
        .build();

    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(orig_root) {
            files.push(rel.to_path_buf());
        }
    }
    files.sort();
    Ok(files)
}

fn mirror_files_into(
    orig_root: &Path,
    shadow_root: &Path,
    rel_files: &[PathBuf],
) -> Result<(), CoreError> {
    for rel in rel_files {
        let dst = assert_within_shadow(shadow_root, &shadow_root.join(rel))?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(orig_root.join(rel), dst)?;
    }
    Ok(())
}

fn apply_overlays(
    shadow_root: &Path,
    overlays: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<(), CoreError> {
    for (rel, bytes) in overlays {
        let dst = assert_within_shadow(shadow_root, &shadow_root.join(rel))?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dst, bytes)?;
    }
    Ok(())
}

fn collect_node_modules_dirs(orig_root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    fn scan(base: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            if name_str == "node_modules" {
                if let Ok(rel) = path.strip_prefix(base) {
                    out.push(rel.to_path_buf());
                }
                continue;
            }
            if SKIPPED_MIRROR_DIRS.contains(&name_str) {
                continue;
            }
            scan(base, &path, depth + 1, out);
        }
    }
    scan(orig_root, orig_root, 0, &mut found);
    found.sort();
    found
}

/// Build a shallow `node_modules` symlink farm inside `shadow_root` (preventing Vitest `.vite`
/// cache writes from leaking into `orig_root/node_modules`, and retargeting workspace symlinks
/// back to `shadow_root` so monorepo packages resolve mutated shadow code).
fn build_node_modules_farm(
    orig_root: &Path,
    shadow_root: &Path,
    rel_nm: &Path,
) -> Result<(), CoreError> {
    let orig_nm = orig_root.join(rel_nm);
    let shadow_nm = assert_within_shadow(shadow_root, &shadow_root.join(rel_nm))?;
    fs::create_dir_all(&shadow_nm)?;

    let Ok(entries) = fs::read_dir(&orig_nm) else {
        return Ok(());
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if SKIPPED_NODE_MODULES_CACHES.contains(&name_str.as_ref()) {
            continue;
        }

        let orig_entry = entry.path();
        let shadow_entry = shadow_nm.join(&name);

        // Expand `@scope` directories one level so workspace packages inside `@org/*` can be retargeted.
        let Ok(meta) = fs::symlink_metadata(&orig_entry) else {
            continue;
        };
        if name_str.starts_with('@') && meta.file_type().is_dir() {
            fs::create_dir_all(&shadow_entry)?;
            if let Ok(scoped_entries) = fs::read_dir(&orig_entry) {
                for scoped in scoped_entries.flatten() {
                    let s_orig = scoped.path();
                    let s_shadow = shadow_entry.join(scoped.file_name());
                    link_nm_entry(orig_root, shadow_root, &s_orig, &s_shadow)?;
                }
            }
        } else {
            link_nm_entry(orig_root, shadow_root, &orig_entry, &shadow_entry)?;
        }
    }

    Ok(())
}

fn link_nm_entry(
    orig_root: &Path,
    shadow_root: &Path,
    orig_entry: &Path,
    shadow_entry: &Path,
) -> Result<(), CoreError> {
    let target = resolve_nm_link_target(orig_root, shadow_root, orig_entry);
    #[cfg(unix)]
    {
        if !shadow_entry.exists() && fs::symlink_metadata(shadow_entry).is_err() {
            std::os::unix::fs::symlink(&target, shadow_entry)?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (target, shadow_entry);
    }
    Ok(())
}

fn resolve_nm_link_target(orig_root: &Path, shadow_root: &Path, orig_entry: &Path) -> PathBuf {
    if let Ok(meta) = fs::symlink_metadata(orig_entry)
        && meta.file_type().is_symlink()
        && let Ok(canon) = orig_entry.canonicalize()
        && let Ok(rel) = canon.strip_prefix(orig_root)
    {
        let inside_nm = rel
            .components()
            .any(|c| matches!(c, Component::Normal(s) if s == "node_modules"));
        let candidate = shadow_root.join(rel);
        // Only retarget if the mirrored workspace directory actually exists in shadow
        // (avoids broken symlinks when pointing into skipped dirs like `dist/`).
        if !inside_nm && candidate.exists() {
            return candidate;
        }
    }
    orig_entry.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::Language;
    use crate::mutator::{MutatorCategory, MutatorId, PriorityTier};
    use tempfile::TempDir;

    #[test]
    fn shadow_pool_mirrors_cleanly_retargets_workspace_and_cleans_up_on_drop() {
        let orig = TempDir::new().unwrap();
        let root = orig.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("packages/shared")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg-a")).unwrap();
        fs::create_dir_all(root.join("node_modules/.vite/vitest")).unwrap();
        fs::create_dir_all(root.join("node_modules/@acme")).unwrap();
        fs::write(
            root.join("src/app.ts"),
            b"export const ok = (x: number) => x >= 1;\n",
        )
        .unwrap();
        fs::write(
            root.join("packages/shared/index.ts"),
            b"export const v = 1;\n",
        )
        .unwrap();
        fs::write(root.join("node_modules/.vite/vitest/cache.json"), b"{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            root.join("packages/shared"),
            root.join("node_modules/@acme/shared"),
        )
        .unwrap();

        let run_root_copy;
        {
            let pool =
                ShadowPool::create(root, &BTreeMap::new(), 2, &IsolationPolicy::default()).unwrap();
            run_root_copy = pool.run_root().to_path_buf();
            assert_eq!(pool.workers().len(), 2);

            let w0 = &pool.workers()[0];
            // `.vite` cache dir must NOT be linked into shadow node_modules.
            assert!(!w0.path().join("node_modules/.vite").exists());
            assert!(w0.path().join("node_modules/pkg-a").exists());

            // Workspace package `@acme/shared` must be retargeted to w0/packages/shared!
            #[cfg(unix)]
            {
                let link_target =
                    fs::read_link(w0.path().join("node_modules/@acme/shared")).unwrap();
                assert_eq!(link_target, w0.path().join("packages/shared"));
            }

            // Apply mutant inside w0 and ensure orig_root stays untouched & w0 restores after closure.
            let orig_bytes = fs::read(root.join("src/app.ts")).unwrap();
            let mutant = Mutant {
                id: "M01".into(),
                fingerprint: "12345678".into(),
                file: PathBuf::from("src/app.ts"),
                language: Language::TypeScript,
                hunk_id: 0,
                mutator: MutatorId::Boundary,
                category: MutatorCategory::Boundary,
                tier: PriorityTier::P1,
                score: 200,
                edit_start: 35,
                edit_end: 37,
                line: 1,
                column: 36,
                end_line: 1,
                original: ">=".into(),
                replacement: ">".into(),
                rationale: "test".into(),
            };
            w0.with_mutant(&mutant, &orig_bytes, |shadow_path| {
                let mutated_text = fs::read_to_string(shadow_path.join("src/app.ts")).unwrap();
                assert!(mutated_text.contains("x > 1"));
                let orig_text = fs::read_to_string(root.join("src/app.ts")).unwrap();
                assert!(orig_text.contains("x >= 1"));
                Ok(())
            })
            .unwrap();
            let restored = fs::read_to_string(w0.path().join("src/app.ts")).unwrap();
            assert!(restored.contains("x >= 1"));
        }

        // Pool drop must remove the entire ephemeral run directory.
        assert!(!run_root_copy.exists());
    }

    #[cfg(unix)]
    #[test]
    fn isolated_command_kills_process_group_on_timeout() {
        let pgids = ActivePgids::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]);
        let res = run_command_isolated(&mut cmd, Duration::from_millis(120), 100, &pgids).unwrap();
        assert!(res.timed_out);
        assert!(res.duration_ms < 2_000);
    }

    #[test]
    fn stillborn_classifier_distinguishes_syntax_from_runtime_failures() {
        assert!(is_stillborn_output("", "SyntaxError: Unexpected token"));
        assert!(is_stillborn_output(
            "",
            "IndentationError: unexpected indent"
        ));
        assert!(is_stillborn_output(
            "src/a.ts(4,2): error TS2322: Type 'null' is not assignable",
            ""
        ));
        assert!(!is_stillborn_output(
            "",
            "TypeError: Cannot read properties of null"
        ));
        assert!(!is_stillborn_output(
            "AssertionError: expected 10 to equal 20",
            ""
        ));
        // H1 regressions: runtime JSON.parse SyntaxError and AssertionError with "TS2340" must NOT be stillborn!
        assert!(!is_stillborn_output(
            "",
            "SyntaxError: Unexpected end of JSON input\n    at JSON.parse (<anonymous>)"
        ));
        assert!(!is_stillborn_output(
            "AssertionError: expected 'TS2340' to equal 'TS2341'",
            ""
        ));
        assert!(is_stillborn_output(
            "src/a.ts:3:5 - error TS2345: Argument of type 'null' is not assignable",
            ""
        ));
    }

    #[cfg(unix)]
    #[test]
    fn orphan_sweeper_removes_dead_pid_dirs_and_preserves_live_pid_dirs() {
        let sandbox = TempDir::new().unwrap();
        let dead_dir = sandbox.path().join("proofdiff-99999999-stale");
        let live_dir = sandbox
            .path()
            .join(format!("proofdiff-{}-active", std::process::id()));
        fs::create_dir_all(&dead_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();

        sweep_orphan_shadow_dirs_in(sandbox.path(), Duration::ZERO);

        assert!(
            !dead_dir.exists(),
            "dead-PID orphan shadow dir must be swept"
        );
        assert!(live_dir.exists(), "live-PID shadow dir must be preserved");
    }
}
