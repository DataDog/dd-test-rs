// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Builds the core and harness rlibs with the exact `rustc` Cargo uses, and
//! caches them by compiler, target and source version. A lock file next to each
//! entry makes the wrappers of one run share a single build, and every wrapper
//! builds on its own when the lock does not come in time.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

include!(concat!(env!("OUT_DIR"), "/sources.rs"));

const HARNESS_CRATE: &str = "dd_test_harness";
const CORE_CRATE: &str = "dd_test_core";
const PROBE_CRATE: &str = "dd_test_probe";
const WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const INITIAL_BACKOFF: Duration = Duration::from_millis(10);
const MAX_BACKOFF: Duration = Duration::from_millis(50);
const STAGING_MAX_AGE: Duration = Duration::from_secs(3600);
const CLEANUP_MAX_SCAN: usize = 4096;
const CLEANUP_MAX_ENTRIES: usize = 256;
const CLEANUP_MAX_DURATION: Duration = Duration::from_millis(5);
const CLEANUP_CURSOR_FILE: &str = ".cleanup-cursor";

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
type Pid = libc::pid_t;
#[cfg(not(unix))]
type Pid = u32;

pub struct Request {
    pub rustc: PathBuf,
    pub target: Option<String>,
    pub sysroot: Option<String>,
    pub cache_dir: PathBuf,
    /// Embedded in the harness so test binaries can start the agent.
    pub agent: PathBuf,
}

pub struct Built {
    pub dir: PathBuf,
    pub rlib: PathBuf,
}

struct Cache {
    base: PathBuf,
    key: String,
    dir: PathBuf,
    rlib: PathBuf,
    lock: PathBuf,
}

impl Cache {
    fn new(base: &Path, key: String) -> Cache {
        let dir = base.join(&key);
        Cache {
            base: base.to_path_buf(),
            rlib: dir.join(format!("lib{HARNESS_CRATE}.rlib")),
            lock: base.join(format!("{key}.lock")),
            dir,
            key,
        }
    }

    fn hit(&self) -> Option<Built> {
        if !self.rlib.is_file() {
            return None;
        }
        Some(Built {
            dir: self.dir.clone(),
            rlib: self.rlib.clone(),
        })
    }

    fn staging_path(&self, seq: u64) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        self.base
            .join(format!("{}.tmp-{}-{nanos}{seq}", self.key, std::process::id()))
    }

    fn create_staging(&self) -> Result<PathBuf, String> {
        for _ in 0..64 {
            let path = self.staging_path(STAGING_SEQ.fetch_add(1, Ordering::Relaxed));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("creating {}: {error}", path.display())),
            }
        }
        Err(format!("creating staging directory in {}", self.base.display()))
    }
}

pub fn ensure(request: &Request) -> Result<Built, String> {
    let version = rustc_output(&request.rustc, &["-vV"])?;
    let release = version
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .ok_or("cannot read the rustc release")?
        .trim()
        .to_string();
    let key_input = format!(
        "{version}\n{:?}\n{:?}\n{}\n{}\n{SOURCE_HASH:x}",
        request.target,
        request.sysroot,
        request.agent.display(),
        env!("CARGO_PKG_VERSION")
    );
    let key = format!("{:016x}", fnv(key_input.as_bytes()));

    let cache = Cache::new(&request.cache_dir, key);
    ensure_with(&cache, WAIT_TIMEOUT, |staging| {
        build(request, staging, &cache.key, &release)
    })
}

fn ensure_with(cache: &Cache, timeout: Duration, build: impl Fn(&Path) -> Result<(), String>) -> Result<Built, String> {
    ensure_with_hook(cache, timeout, || {}, build)
}

fn ensure_with_hook(
    cache: &Cache,
    timeout: Duration,
    mut on_contended: impl FnMut(),
    build: impl Fn(&Path) -> Result<(), String>,
) -> Result<Built, String> {
    cleanup_stale_staging_dirs(&cache.base, SystemTime::now(), STAGING_MAX_AGE);
    if let Some(built) = cache.hit() {
        return Ok(built);
    }
    std::fs::create_dir_all(&cache.base).map_err(|e| format!("creating {}: {e}", cache.base.display()))?;
    let deadline = Instant::now() + timeout;
    let mut backoff = INITIAL_BACKOFF;
    loop {
        match try_lock(&cache.lock) {
            Ok(LockAttempt::Acquired(_guard)) => return ensure_published(cache, &build),
            Ok(LockAttempt::Interrupted) => {
                if let Some(built) = cache.hit() {
                    return Ok(built);
                }
                if deadline.saturating_duration_since(Instant::now()).is_zero() {
                    break;
                }
                continue;
            }
            Ok(LockAttempt::Contended) => {
                on_contended();
                if let Some(built) = cache.hit() {
                    return Ok(built);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(backoff.min(remaining));
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Err(_) => break,
        }
    }
    ensure_published(cache, &build)
}

fn ensure_published(cache: &Cache, build: &impl Fn(&Path) -> Result<(), String>) -> Result<Built, String> {
    if let Some(built) = cache.hit() {
        return Ok(built);
    }
    let staging = cache.create_staging()?;
    let stage_lock = lock_staging(&staging);
    if let Err(error) = build(&staging) {
        let _ = std::fs::remove_dir_all(&staging);
        drop(stage_lock);
        return Err(error);
    }
    let renamed = std::fs::rename(&staging, &cache.dir);
    drop(stage_lock);
    if renamed.is_ok() {
        let _ = std::fs::remove_file(cache.dir.join(".lock"));
    } else {
        let _ = std::fs::remove_dir_all(&staging);
        if !cache.rlib.is_file() {
            return Err(format!("could not publish the harness to {}", cache.dir.display()));
        }
    }
    Ok(Built {
        dir: cache.dir.canonicalize().unwrap_or_else(|_| cache.dir.clone()),
        rlib: cache.rlib.canonicalize().unwrap_or_else(|_| cache.rlib.clone()),
    })
}

#[cfg_attr(not(unix), allow(dead_code))]
struct FileLock(File);

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
enum LockAttempt {
    Acquired(FileLock),
    Contended,
    Interrupted,
}

#[cfg(unix)]
fn try_lock(path: &Path) -> std::io::Result<LockAttempt> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(LockAttempt::Acquired(FileLock(file)));
    }
    let error = std::io::Error::last_os_error();
    match error.kind() {
        ErrorKind::Interrupted => Ok(LockAttempt::Interrupted),
        ErrorKind::WouldBlock => Ok(LockAttempt::Contended),
        _ => Err(error),
    }
}

#[cfg(not(unix))]
fn try_lock(_path: &Path) -> std::io::Result<LockAttempt> {
    Err(ErrorKind::Unsupported.into())
}

#[cfg(unix)]
fn lock_staging(staging: &Path) -> Option<FileLock> {
    let path = staging.join(".lock");
    for _ in 0..8 {
        match try_lock(&path) {
            Ok(LockAttempt::Acquired(lock)) => return Some(lock),
            Ok(LockAttempt::Interrupted) => continue,
            Ok(LockAttempt::Contended) | Err(_) => return None,
        }
    }
    None
}

#[cfg(not(unix))]
fn lock_staging(_staging: &Path) -> Option<FileLock> {
    None
}

#[cfg(unix)]
fn stage_lock_free(dir: &Path) -> Option<Option<FileLock>> {
    use std::os::unix::io::AsRawFd;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(".lock"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Some(Some(FileLock(file)))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn stage_lock_free(_dir: &Path) -> Option<Option<FileLock>> {
    Some(None)
}

fn cleanup_stale_staging_dirs(base: &Path, now: SystemTime, max_age: Duration) {
    let rotation = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(0)
        ^ (std::process::id() as usize);
    cleanup_stale_staging_dirs_with(
        base,
        now,
        max_age,
        CLEANUP_MAX_SCAN,
        CLEANUP_MAX_ENTRIES,
        CLEANUP_MAX_DURATION,
        rotation,
        process_alive,
    );
}

#[allow(clippy::too_many_arguments)]
fn cleanup_stale_staging_dirs_with(
    base: &Path,
    now: SystemTime,
    max_age: Duration,
    max_scan: usize,
    max_entries: usize,
    max_duration: Duration,
    rotation: usize,
    is_alive: impl Fn(Pid) -> bool,
) {
    if max_scan == 0 {
        return;
    }
    let started = Instant::now();
    let (cursor, cursor_present) = read_cleanup_cursor(base);
    let Ok(mut entries) = std::fs::read_dir(base) else {
        return;
    };
    let mut saw_error = false;
    let mut skipped = 0;
    while skipped < cursor {
        if started.elapsed() > max_duration {
            remove_cleanup_cursor(base);
            return;
        }
        match entries.next() {
            None => {
                if !saw_error {
                    remove_cleanup_cursor(base);
                }
                return;
            }
            Some(Err(_)) => {
                saw_error = true;
                skipped += 1;
            }
            // A cursor that counted itself would shift every other entry's offset.
            Some(Ok(entry)) => {
                if entry.file_name() != CLEANUP_CURSOR_FILE {
                    skipped += 1;
                }
            }
        }
    }
    let mut candidates = Vec::new();
    let mut scanned = 0;
    let mut eof = true;
    loop {
        if scanned == max_scan {
            match entries.next() {
                Some(Ok(entry)) if entry.file_name() == CLEANUP_CURSOR_FILE => continue,
                Some(_) => eof = false,
                None => {}
            }
            break;
        }
        if started.elapsed() > max_duration {
            eof = false;
            break;
        }
        let entry = match entries.next() {
            None => break,
            Some(Err(_)) => {
                saw_error = true;
                scanned += 1;
                continue;
            }
            Some(Ok(entry)) => entry,
        };
        let file_name = entry.file_name();
        if file_name == CLEANUP_CURSOR_FILE {
            continue;
        }
        scanned += 1;
        if let Some(pid) = staging_owner(&file_name.to_string_lossy()) {
            candidates.push((entry.path(), pid));
        }
    }
    let mut removed = 0;
    if !candidates.is_empty() && max_entries > 0 {
        let start = rotation % candidates.len();
        let limit = max_entries.min(candidates.len());
        for (path, pid) in candidates.iter().cycle().skip(start).take(limit) {
            if started.elapsed() > max_duration {
                break;
            }
            // `symlink_metadata` does not follow a symlink, so only a real directory counts.
            let Ok(metadata) = std::fs::symlink_metadata(path) else {
                continue;
            };
            let age = metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok());
            if !metadata.is_dir() || !age.is_some_and(|age| age >= max_age) || is_alive(*pid) {
                continue;
            }
            let Some(_guard) = stage_lock_free(path) else {
                continue;
            };
            if std::fs::remove_dir_all(path).is_ok() {
                removed += 1;
            }
        }
    }
    if (eof && !saw_error) || scanned == 0 {
        if cursor_present {
            remove_cleanup_cursor(base);
        }
    } else if !eof {
        // Entries after the window shift back by as many as the sweep removed.
        let next = cursor.saturating_add(scanned).saturating_sub(removed);
        if next > 0 {
            write_cleanup_cursor(base, next);
        } else if cursor_present {
            remove_cleanup_cursor(base);
        }
    }
}

/// Returns the offset and whether a regular cursor file was read, so a sweep that read none never removes one.
#[cfg(unix)]
fn read_cleanup_cursor(base: &Path) -> (usize, bool) {
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(base.join(CLEANUP_CURSOR_FILE))
    else {
        return (0, false);
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return (0, false);
    }
    let mut buf = [0u8; 32];
    let read = file.read(&mut buf).unwrap_or(0);
    if read == buf.len() && file.read(&mut [0u8; 1]).unwrap_or(0) > 0 {
        return (0, true);
    }
    let offset = std::str::from_utf8(&buf[..read])
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    (offset, true)
}

#[cfg(not(unix))]
fn read_cleanup_cursor(base: &Path) -> (usize, bool) {
    let path = base.join(CLEANUP_CURSOR_FILE);
    if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return (0, false);
    }
    let Ok(mut file) = File::open(&path) else {
        return (0, false);
    };
    let mut buf = [0u8; 32];
    let read = file.read(&mut buf).unwrap_or(0);
    if read == buf.len() && file.read(&mut [0u8; 1]).unwrap_or(0) > 0 {
        return (0, true);
    }
    let offset = std::str::from_utf8(&buf[..read])
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    (offset, true)
}

#[cfg(unix)]
fn write_cleanup_cursor(base: &Path, offset: usize) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(base.join(CLEANUP_CURSOR_FILE))
    else {
        return;
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return;
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return;
    }
    let mut lock = FileLock(file);
    let _ = lock.0.set_len(0);
    let _ = lock.0.write_all(offset.to_string().as_bytes());
}

#[cfg(not(unix))]
fn write_cleanup_cursor(base: &Path, offset: usize) {
    let path = base.join(CLEANUP_CURSOR_FILE);
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
        return;
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .and_then(|mut file| file.write_all(offset.to_string().as_bytes()));
}

fn remove_cleanup_cursor(base: &Path) {
    let path = base.join(CLEANUP_CURSOR_FILE);
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        let _ = std::fs::remove_file(&path);
    }
}

fn staging_owner(name: &str) -> Option<Pid> {
    let (key, rest) = name.split_once(".tmp-")?;
    if key.len() != 16 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let (pid, nonce) = rest.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(nonce) {
        return None;
    }
    staging_pid(pid)
}

#[cfg(unix)]
fn staging_pid(pid: &str) -> Option<Pid> {
    let pid = pid.parse::<u32>().ok()?;
    libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)
}

#[cfg(not(unix))]
fn staging_pid(pid: &str) -> Option<Pid> {
    pid.parse::<u32>().ok().filter(|pid| *pid > 0)
}

#[cfg(unix)]
fn process_alive(pid: Pid) -> bool {
    if pid == std::process::id() as Pid {
        return true;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

// Liveness cannot be checked on non-Unix, so keep the directory.
#[cfg(not(unix))]
fn process_alive(_pid: Pid) -> bool {
    true
}

fn build(request: &Request, staging: &Path, key: &str, release: &str) -> Result<(), String> {
    let core_src = write_sources(&staging.join("src/core"), CORE_SOURCES)?;
    let harness_src = write_sources(&staging.join("src/harness"), HARNESS_SOURCES)?;
    let metadata = format!("dd-test-{key}");

    let api = if has_libtest_item(request, staging, "test::test_main_env_args")? {
        LibtestApi::EnvArgs
    } else if has_libtest_item(request, staging, "test::test_main_with_exit_callback::<fn()>")? {
        LibtestApi::ExitCallback
    } else {
        LibtestApi::Static
    };

    compile(
        rustc(request)
            .args(["--crate-name", CORE_CRATE, "--crate-type", "rlib", "--edition", "2021"])
            .args([
                "-C",
                "opt-level=1",
                "-C",
                &format!("metadata={metadata}"),
                "--cap-lints",
                "allow",
            ])
            .arg("--out-dir")
            .arg(staging)
            .arg(core_src.join("lib.rs")),
        "core",
    )?;

    compile(
        &mut harness_command(request, staging, &harness_src, &metadata, release, api),
        "harness",
    )?;
    let _ = std::fs::remove_dir_all(staging.join("src"));
    let _ = std::fs::remove_dir_all(staging.join("probe"));
    Ok(())
}

/// The libtest entry points the harness must provide.
#[derive(Clone, Copy)]
enum LibtestApi {
    /// `test_main_static`, which exits the process on failure.
    Static,
    /// `test_main_static`, plus `test_main_with_exit_callback` to run code before exiting.
    ExitCallback,
    /// `test_main_env_args` and `test_main`, which return an `ExitCode`.
    EnvArgs,
}

fn has_libtest_item(request: &Request, staging: &Path, item: &str) -> Result<bool, String> {
    let probe = staging.join("src/probe.rs");
    std::fs::write(
        &probe,
        format!("#![feature(test)]\nextern crate test;\npub fn probe() {{ let _ = {item}; }}\n"),
    )
    .map_err(|e| e.to_string())?;
    Ok(rustc(request)
        .env("RUSTC_BOOTSTRAP", PROBE_CRATE)
        .args([
            "--crate-name",
            PROBE_CRATE,
            "--crate-type",
            "lib",
            "--edition",
            "2021",
            "--emit",
            "metadata",
        ])
        .arg("--out-dir")
        .arg(staging.join("probe"))
        .arg(&probe)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false))
}

fn harness_command(
    request: &Request,
    staging: &Path,
    harness_src: &Path,
    metadata: &str,
    release: &str,
    api: LibtestApi,
) -> Command {
    let mut harness = rustc(request);
    harness
        .env("RUSTC_BOOTSTRAP", HARNESS_CRATE)
        .env("DD_TEST_RUSTC_VERSION", release)
        .env("DD_TEST_LIBRARY_VERSION", env!("CARGO_PKG_VERSION"))
        .env("DD_TEST_AGENT_PATH", &request.agent)
        .args([
            "--crate-name",
            HARNESS_CRATE,
            "--crate-type",
            "rlib",
            "--edition",
            "2021",
        ])
        .args([
            "-C",
            "opt-level=1",
            "-C",
            &format!("metadata={metadata}"),
            "--cap-lints",
            "allow",
        ])
        .arg("--extern")
        .arg(format!(
            "{CORE_CRATE}={}",
            staging.join(format!("lib{CORE_CRATE}.rlib")).display()
        ))
        .arg("-L")
        .arg(format!("dependency={}", staging.display()))
        .arg("--out-dir")
        .arg(staging)
        .arg(harness_src.join("lib.rs"));
    match api {
        LibtestApi::Static => {}
        LibtestApi::ExitCallback => {
            harness.args(["--cfg", "dd_test_exit_callback"]);
        }
        LibtestApi::EnvArgs => {
            harness.args(["--cfg", "dd_test_env_args"]);
        }
    }
    harness
}

fn rustc(request: &Request) -> Command {
    let mut command = Command::new(&request.rustc);
    command.env_remove("RUSTC_BOOTSTRAP");
    if let Some(target) = &request.target {
        command.args(["--target", target]);
    }
    if let Some(sysroot) = &request.sysroot {
        command.args(["--sysroot", sysroot]);
    }
    command
}

fn compile(command: &mut Command, what: &str) -> Result<(), String> {
    let output = command
        .output()
        .map_err(|e| format!("running rustc for the {what}: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "building the {what} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

fn write_sources(root: &Path, files: &[(&str, &str)]) -> Result<PathBuf, String> {
    for (relative, contents) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, contents).map_err(|e| format!("writing {}: {e}", path.display()))?;
    }
    Ok(root.to_path_buf())
}

fn rustc_output(rustc: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new(rustc)
        .args(args)
        .output()
        .map_err(|e| format!("running {}: {e}", rustc.display()))?;
    if !output.status.success() {
        return Err(format!("{} {} failed", rustc.display(), args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ *byte as u64).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::BufRead;
    #[cfg(unix)]
    use std::process::{Child, Stdio};
    #[cfg(unix)]
    use std::sync::atomic::AtomicUsize;
    #[cfg(unix)]
    use std::sync::{mpsc, Arc, Barrier};

    fn base(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("dd-test-harness-{}-{name}-{nonce}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn cache(base: &Path) -> Cache {
        Cache::new(base, "a".repeat(16))
    }

    #[cfg(unix)]
    fn rlib(dir: &Path) -> PathBuf {
        dir.join(format!("lib{HARNESS_CRATE}.rlib"))
    }

    #[cfg(unix)]
    fn building(calls: &AtomicUsize) -> impl Fn(&Path) -> Result<(), String> + '_ {
        move |staging| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(rlib(staging), b"rlib").map_err(|e| e.to_string())
        }
    }

    #[cfg(unix)]
    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp-"))
            .collect()
    }

    fn sweep(base: &Path, now: SystemTime, max_scan: usize, max_entries: usize) {
        cleanup_stale_staging_dirs_with(
            base,
            now,
            STAGING_MAX_AGE,
            max_scan,
            max_entries,
            Duration::from_secs(60),
            0,
            |_| false,
        );
    }

    fn aged(base: &Path) -> SystemTime {
        std::fs::metadata(base).unwrap().modified().unwrap() + Duration::from_secs(7200)
    }

    fn staging_dir(base: &Path, index: usize) -> PathBuf {
        let path = base.join(format!("{}.tmp-11111-{index}", "a".repeat(16)));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn persistent_files(base: &Path, count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|i| {
                let path = base.join(format!("{i:016x}.lock"));
                std::fs::File::create(&path).unwrap();
                path
            })
            .collect()
    }

    #[cfg(unix)]
    struct ChildGuard(Option<Child>);

    #[cfg(unix)]
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn reads_only_the_names_of_staging_directories() {
        let cache = cache(&base("names"));
        let staging = cache.staging_path(0).file_name().unwrap().to_string_lossy().to_string();
        let pid = std::process::id();
        assert_eq!(staging_owner(&staging), Pid::try_from(pid).ok());
        assert_eq!(staging_owner(&format!("{}.tmp-42-1", cache.key)), Some(42));
        for name in [
            cache.dir.file_name().unwrap().to_string_lossy().to_string(),
            format!("{}.lock", cache.key),
            format!("{}.tmp-0-1", cache.key),
            format!("{}.tmp--1-1", cache.key),
            format!("{}.tmp-4294967296-1", cache.key),
            format!("{}.tmp-42-", cache.key),
            format!("{}.tmp-42-x", cache.key),
            format!("{}.tmp-42-1-1", cache.key),
            format!("{}.tmp-42-1", "a".repeat(15)),
            format!("{}.tmp-42-1", "A".repeat(16)),
            format!("{}.tmp-42-1", "g".repeat(16)),
            "unrelated".to_string(),
        ] {
            assert!(staging_owner(&name).is_none(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_wrappers_build_once() {
        let dir = base("concurrent");
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));
        let (contended_tx, contended_rx) = mpsc::channel();
        let contended_rx = Arc::new(std::sync::Mutex::new(contended_rx));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (dir, calls, barrier, contended_tx, contended_rx) = (
                    dir.clone(),
                    Arc::clone(&calls),
                    Arc::clone(&barrier),
                    contended_tx.clone(),
                    Arc::clone(&contended_rx),
                );
                std::thread::spawn(move || {
                    let mut tx = Some(contended_tx);
                    barrier.wait();
                    ensure_with_hook(
                        &cache(&dir),
                        WAIT_TIMEOUT,
                        || {
                            if let Some(tx) = tx.take() {
                                tx.send(()).unwrap();
                            }
                        },
                        |staging| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            let rx = contended_rx.lock().unwrap();
                            for _ in 0..7 {
                                rx.recv_timeout(Duration::from_secs(10))
                                    .expect("waiters did not report contention");
                            }
                            std::fs::write(rlib(staging), b"rlib").map_err(|e| e.to_string())
                        },
                    )
                    .unwrap()
                })
            })
            .collect();
        drop(contended_tx);
        let results: Vec<_> = threads.into_iter().map(|thread| thread.join().unwrap()).collect();
        for built in results {
            assert!(built.rlib.is_file());
            assert!(built.dir.is_dir());
            assert!(!built.dir.join(".lock").exists());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(leftovers(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn falls_back_when_the_lock_is_taken() {
        let dir = base("taken");
        let cache = cache(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let LockAttempt::Acquired(held) = try_lock(&cache.lock).unwrap() else {
            panic!("the lock is free");
        };
        let calls = AtomicUsize::new(0);
        let built = ensure_with(&cache, Duration::ZERO, building(&calls)).unwrap();
        assert!(built.rlib.is_file());
        assert!(!built.dir.join(".lock").exists());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(try_lock(&cache.lock).unwrap(), LockAttempt::Contended),
            "the lock is still held"
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn independent_keys_do_not_block_each_other() {
        let dir = base("independent-keys");
        std::fs::create_dir_all(&dir).unwrap();
        let cache_a = Cache::new(&dir, "a".repeat(16));
        let cache_b = Cache::new(&dir, "b".repeat(16));
        let LockAttempt::Acquired(held) = try_lock(&cache_a.lock).unwrap() else {
            panic!("key A lock is free");
        };
        let calls = AtomicUsize::new(0);
        let contended = AtomicUsize::new(0);
        let built = ensure_with_hook(
            &cache_b,
            WAIT_TIMEOUT,
            || {
                contended.fetch_add(1, Ordering::SeqCst);
            },
            building(&calls),
        )
        .unwrap();
        assert!(built.rlib.is_file());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(contended.load(Ordering::SeqCst), 0);
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_waiter_builds_when_the_lock_holder_fails() {
        let dir = base("holder-failed");
        let (held_tx, held_rx) = mpsc::channel();
        let (contended_tx, contended_rx) = mpsc::channel();
        let (fail_tx, fail_rx) = mpsc::channel();
        let holder = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                ensure_with(&cache(&dir), WAIT_TIMEOUT, |_staging| {
                    held_tx.send(()).unwrap();
                    fail_rx.recv().unwrap();
                    Err("the build failed".to_string())
                })
            })
        };
        held_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let waiter = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let mut tx = Some(contended_tx);
                let calls = AtomicUsize::new(0);
                let built = ensure_with_hook(
                    &cache(&dir),
                    Duration::from_secs(30),
                    || {
                        if let Some(tx) = tx.take() {
                            tx.send(()).unwrap();
                        }
                    },
                    building(&calls),
                );
                (built, calls.load(Ordering::SeqCst))
            })
        };
        contended_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("waiter did not report contention");
        fail_tx.send(()).unwrap();
        assert!(holder.join().unwrap().is_err());
        let (built, calls) = waiter.join().unwrap();
        assert!(built.unwrap().rlib.is_file());
        assert_eq!(calls, 1);
        assert!(leftovers(&dir).is_empty(), "the failed holder cleaned up after itself");
        assert!(cache(&dir).rlib.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn takes_over_the_lock_of_a_killed_wrapper() {
        let dir = base("killed");
        let cache = cache(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = ChildGuard(Some(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "harness::tests::holds_the_lock_until_killed",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DD_TEST_HARNESS_LOCK", &cache.lock)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        ));
        let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
        let (locked_tx, locked_rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let lines = std::io::BufReader::new(stdout).lines();
            if lines.take(10).any(|line| line.is_ok_and(|line| line == "locked")) {
                let _ = locked_tx.send(());
            }
        });
        locked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the subprocess did not take the lock");
        let proc = child.0.as_mut().unwrap();
        proc.kill().unwrap();
        let status = proc.wait().unwrap();
        child.0 = None;
        assert!(!status.success());
        let _ = reader.join();
        assert!(
            matches!(try_lock(&cache.lock).unwrap(), LockAttempt::Acquired(_)),
            "the killed subprocess still holds the lock"
        );
        let calls = AtomicUsize::new(0);
        let built = ensure_with(&cache, Duration::from_secs(30), building(&calls)).unwrap();
        assert!(built.rlib.is_file());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "runs as a subprocess of another test"]
    fn holds_the_lock_until_killed() {
        let Some(path) = std::env::var_os("DD_TEST_HARNESS_LOCK").map(PathBuf::from) else {
            return;
        };
        let LockAttempt::Acquired(_guard) = try_lock(&path).unwrap() else {
            panic!("the lock is free");
        };
        println!("locked");
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn removes_the_staging_directories_of_dead_wrappers() {
        let dir = base("stale");
        let key = "a".repeat(16);
        let dead_pid: Pid = 11111;
        let live_pid: Pid = 22222;
        let stale = dir.join(format!("{key}.tmp-{dead_pid}-1"));
        let live = dir.join(format!("{key}.tmp-{live_pid}-1"));
        for path in [&stale, &live] {
            std::fs::create_dir_all(path).unwrap();
        }
        let modified = std::fs::metadata(&stale).unwrap().modified().unwrap();

        cleanup_stale_staging_dirs_with(
            &dir,
            modified + Duration::from_secs(1800),
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            0,
            |pid| pid == live_pid,
        );
        assert!(stale.is_dir(), "a recent staging directory is kept");

        cleanup_stale_staging_dirs_with(
            &dir,
            modified + Duration::from_secs(7200),
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            0,
            |pid| pid == live_pid,
        );
        assert!(!stale.exists());
        assert!(live.is_dir(), "a running wrapper keeps its staging directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_preserves_staging_dir_with_held_stage_lock() {
        let dir = base("stage-lock");
        let key = "a".repeat(16);
        let stale = dir.join(format!("{key}.tmp-99999-1"));
        std::fs::create_dir_all(&stale).unwrap();
        let guard = lock_staging(&stale).expect("staging lock acquired");
        let modified = std::fs::metadata(&stale).unwrap().modified().unwrap();
        let later = modified + Duration::from_secs(7200);

        cleanup_stale_staging_dirs_with(
            &dir,
            later,
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        assert!(stale.is_dir(), "held staging lock preserves the staging directory");

        drop(guard);
        cleanup_stale_staging_dirs_with(
            &dir,
            later,
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        assert!(!stale.exists(), "released staging lock allows cleanup");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_respects_entry_budget() {
        let dir = base("budget");
        let key = "a".repeat(16);
        let stale_dirs: Vec<PathBuf> = (0..4).map(|i| dir.join(format!("{key}.tmp-11111-{i}"))).collect();
        let unrelated_dirs: Vec<PathBuf> = (0..4).map(|i| dir.join(format!("unrelated-{i}"))).collect();
        for path in stale_dirs.iter().chain(&unrelated_dirs) {
            std::fs::create_dir_all(path).unwrap();
        }
        let modified = std::fs::metadata(&stale_dirs[0]).unwrap().modified().unwrap();
        let later = modified + Duration::from_secs(7200);

        cleanup_stale_staging_dirs_with(
            &dir,
            later,
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            0,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        assert_eq!(stale_dirs.iter().filter(|p| p.is_dir()).count(), 4);

        cleanup_stale_staging_dirs_with(
            &dir,
            later,
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            1,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        assert_eq!(stale_dirs.iter().filter(|p| p.is_dir()).count(), 3);

        cleanup_stale_staging_dirs_with(
            &dir,
            later,
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        assert_eq!(stale_dirs.iter().filter(|p| p.is_dir()).count(), 0);
        assert_eq!(unrelated_dirs.iter().filter(|p| p.is_dir()).count(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_is_not_starved_by_persistent_or_live_entries() {
        let dir = base("no-starvation");
        std::fs::create_dir_all(&dir).unwrap();
        let key = "a".repeat(16);
        let persistent: Vec<PathBuf> = (0..300)
            .map(|i| {
                let path = dir.join(format!("{i:016x}.lock"));
                std::fs::File::create(&path).unwrap();
                path
            })
            .collect();
        let stale = dir.join(format!("{key}.tmp-11111-0"));
        std::fs::create_dir_all(&stale).unwrap();
        let modified = std::fs::metadata(&stale).unwrap().modified().unwrap();
        let later = modified + Duration::from_secs(7200);

        cleanup_stale_staging_dirs_with(
            &dir,
            later,
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            1,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        assert!(
            !stale.exists(),
            "persistent entries must not starve stale staging cleanup"
        );
        assert_eq!(persistent.iter().filter(|p| p.is_file()).count(), 300);

        let live_pid: Pid = 22222;
        let dead_pid: Pid = 11111;
        let live_dirs: Vec<PathBuf> = (0..5)
            .map(|i| {
                let path = dir.join(format!("{key}.tmp-{live_pid}-{i}"));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        let stale_dirs: Vec<PathBuf> = (0..2)
            .map(|i| {
                let path = dir.join(format!("{key}.tmp-{dead_pid}-{i}"));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        let later = std::fs::metadata(&stale_dirs[0]).unwrap().modified().unwrap() + Duration::from_secs(7200);

        for rotation in 0..13 {
            cleanup_stale_staging_dirs_with(
                &dir,
                later,
                STAGING_MAX_AGE,
                CLEANUP_MAX_SCAN,
                2,
                Duration::from_secs(60),
                rotation,
                |pid| pid == live_pid,
            );
        }
        assert_eq!(
            stale_dirs.iter().filter(|p| p.exists()).count(),
            0,
            "rotating across calls must reach stale staging entries behind live ones"
        );
        assert_eq!(live_dirs.iter().filter(|p| p.is_dir()).count(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_reaches_stale_dirs_past_one_window() {
        let dir = base("cursor-progress");
        std::fs::create_dir_all(&dir).unwrap();
        let persistent = persistent_files(&dir, 8);
        let stale: Vec<PathBuf> = (0..8).map(|i| staging_dir(&dir, i)).collect();
        let now = aged(&dir);
        let max_scan = 4;

        sweep(&dir, now, max_scan, max_scan);
        let remaining = stale.iter().filter(|path| path.is_dir()).count();
        assert!(remaining > 0, "a single sweep must not scan every entry");
        assert!(
            remaining >= stale.len() - max_scan,
            "a sweep must only scan a window of entries"
        );

        let mut sweeps = 0;
        while stale.iter().any(|path| path.exists()) {
            assert!(sweeps < 32, "the cursor never reached every stale directory");
            sweep(&dir, now, max_scan, max_scan);
            sweeps += 1;
        }
        assert!(persistent.iter().all(|path| path.is_file()));

        let mut wraps = 0;
        while dir.join(CLEANUP_CURSOR_FILE).exists() {
            assert!(wraps < 32, "the cursor never wrapped around");
            sweep(&dir, now, max_scan, max_scan);
            wraps += 1;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_cursor_advances_past_windows_without_candidates() {
        let dir = base("cursor-empty-windows");
        std::fs::create_dir_all(&dir).unwrap();
        let persistent = persistent_files(&dir, 16);
        let stale = staging_dir(&dir, 0);
        let cursor = dir.join(CLEANUP_CURSOR_FILE);
        let now = aged(&dir);
        let max_scan = 4;

        sweep(&dir, now, max_scan, max_scan);
        assert!(read_cleanup_cursor(&dir).0 > 0, "a partial sweep persists the cursor");

        let mut sweeps = 0;
        while stale.exists() {
            assert!(sweeps < 32, "the cursor never reached the stale directory");
            sweep(&dir, now, max_scan, max_scan);
            sweeps += 1;
        }
        assert!(persistent.iter().all(|path| path.is_file()));

        let mut wraps = 0;
        while cursor.exists() {
            assert!(wraps < 32, "the cursor never wrapped around");
            sweep(&dir, now, max_scan, max_scan);
            wraps += 1;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_cursor_only_persists_while_entries_remain() {
        let dir = base("cursor-boundary");
        std::fs::create_dir_all(&dir).unwrap();
        let entries = persistent_files(&dir, 4);
        let cursor = dir.join(CLEANUP_CURSOR_FILE);
        let now = aged(&dir);

        sweep(&dir, now, 4, 4);
        assert!(!cursor.exists(), "a directory that fits one window needs no cursor");
        assert!(entries.iter().all(|path| path.is_file()));

        std::fs::File::create(dir.join("extra.lock")).unwrap();
        sweep(&dir, now, 4, 4);
        assert!(cursor.exists(), "a second window persists the cursor");
        sweep(&dir, now, 4, 4);
        assert!(!cursor.exists(), "the last window clears the cursor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_respects_zero_window_and_zero_budget() {
        let dir = base("cursor-zero-limits");
        std::fs::create_dir_all(&dir).unwrap();
        let stale = staging_dir(&dir, 0);
        let cursor = dir.join(CLEANUP_CURSOR_FILE);
        let now = aged(&dir);

        sweep(&dir, now, 0, CLEANUP_MAX_ENTRIES);
        assert!(stale.is_dir(), "a zero scan window leaves every entry alone");
        assert!(!cursor.exists(), "a zero scan window needs no cursor");

        let persistent = persistent_files(&dir, 6);
        sweep(&dir, now, 4, 0);
        assert!(stale.is_dir(), "a zero entry budget removes nothing");
        assert!(persistent.iter().all(|path| path.is_file()));
        assert_eq!(read_cleanup_cursor(&dir).0, 4, "the cursor advances without removals");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_cursor_walks_a_directory_of_persistent_entries() {
        let dir = base("cursor-persistent-only");
        std::fs::create_dir_all(&dir).unwrap();
        let persistent = persistent_files(&dir, 10);
        let cursor = dir.join(CLEANUP_CURSOR_FILE);
        let now = aged(&dir);
        let max_scan = 4;

        sweep(&dir, now, max_scan, max_scan);
        assert_eq!(
            read_cleanup_cursor(&dir),
            (4, true),
            "the first window persists the cursor"
        );
        sweep(&dir, now, max_scan, max_scan);
        assert_eq!(
            read_cleanup_cursor(&dir),
            (8, true),
            "the cursor advances across windows without candidates"
        );
        sweep(&dir, now, max_scan, max_scan);
        assert!(!cursor.exists(), "the last window clears the cursor");
        assert!(persistent.iter().all(|path| path.is_file()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_discards_unusable_cursor_offsets() {
        let cases = [
            ("garbage", "not-a-number".to_string()),
            ("zero", "0".to_string()),
            ("oversized", "1".repeat(64)),
            ("padded", format!("5{}", " ".repeat(40))),
        ];
        for (index, (label, content)) in cases.into_iter().enumerate() {
            let dir = base(&format!("cursor-unusable-{index}"));
            std::fs::create_dir_all(&dir).unwrap();
            let stale = staging_dir(&dir, 0);
            std::fs::write(dir.join(CLEANUP_CURSOR_FILE), &content).unwrap();
            let now = aged(&dir);

            assert_eq!(read_cleanup_cursor(&dir), (0, true), "{label} reads as offset zero");

            sweep(&dir, now, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
            assert!(!stale.exists(), "{label} must not make the sweep skip entries");
            assert!(!dir.join(CLEANUP_CURSOR_FILE).exists(), "{label} is dropped at the end");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_a_symlinked_cursor() {
        let dir = base("cursor-symlink");
        std::fs::create_dir_all(&dir).unwrap();
        let persistent = persistent_files(&dir, 6);
        let target = dir.join("cursor-target");
        std::fs::write(&target, "7").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(CLEANUP_CURSOR_FILE)).unwrap();
        let now = aged(&dir);

        sweep(&dir, now, 2, 2);

        assert_eq!(read_cleanup_cursor(&dir), (0, false), "a symlinked cursor is not read");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "7",
            "a symlinked cursor is not written"
        );
        assert!(
            std::fs::symlink_metadata(dir.join(CLEANUP_CURSOR_FILE))
                .unwrap()
                .is_symlink(),
            "the sweep replaced the symlink"
        );

        sweep(&dir, now, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        remove_cleanup_cursor(&dir);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "7");
        assert!(
            dir.join(CLEANUP_CURSOR_FILE).symlink_metadata().is_ok(),
            "a symlink is not removed"
        );
        assert!(persistent.iter().all(|path| path.is_file()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_entries_that_are_not_stale_staging_directories() {
        let dir = base("kept");
        std::fs::create_dir_all(&dir).unwrap();
        let dead = 11111;
        let key = "a".repeat(16);
        let mut names: Vec<String> = [
            key.clone(),
            format!("{key}.lock"),
            format!("{key}.tmp-0-1"),
            format!("{key}.tmp--1-1"),
            format!("{key}.tmp-4294967295-1"),
            format!("{key}.tmp-4294967296-1"),
            format!("{key}.tmp-{dead}-"),
            format!("{key}.tmp-{dead}-1-1"),
            format!("{key}.tmp-{dead}-x"),
            format!("{}.tmp-{dead}-1", "a".repeat(15)),
            format!("{}.tmp-{dead}-1", "g".repeat(16)),
            format!("{}.tmp-{dead}-1", "A".repeat(16)),
            "unrelated".to_string(),
        ]
        .into();
        for name in &names {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = format!("{key}.tmp-{dead}-2");
        std::os::unix::fs::symlink(&target, dir.join(&link)).unwrap();
        names.push(link);

        let modified = std::fs::metadata(&dir).unwrap().modified().unwrap();
        cleanup_stale_staging_dirs_with(
            &dir,
            modified + Duration::from_secs(7200),
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            0,
            |_| false,
        );
        for name in &names {
            assert!(dir.join(name).symlink_metadata().is_ok(), "{name} was removed");
        }
        assert!(target.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
