// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Builds the core and harness rlibs with the exact `rustc` Cargo uses, and
//! caches them by compiler, target and source version. A lock file next to each
//! entry makes the wrappers of one run share a single build, and every wrapper
//! builds on its own when the lock does not come in time.

use std::fs::File;
use std::io::ErrorKind;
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
const STAGING_BASE: &str = ".staging";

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
    staging_base: PathBuf,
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
            staging_base: base.join(STAGING_BASE),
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
        self.staging_base
            .join(format!("{}.tmp-{}-{nanos}{seq}", self.key, std::process::id()))
    }

    fn create_staging(&self) -> Result<PathBuf, String> {
        match std::fs::create_dir(&self.staging_base) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&self.staging_base).is_ok_and(|metadata| metadata.is_dir()) {
                    return Err(format!("{} is not a directory", self.staging_base.display()));
                }
            }
            Err(error) => return Err(format!("creating {}: {error}", self.staging_base.display())),
        }
        for _ in 0..64 {
            let path = self.staging_path(STAGING_SEQ.fetch_add(1, Ordering::Relaxed));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("creating {}: {error}", path.display())),
            }
        }
        Err(format!("creating staging directory in {}", self.staging_base.display()))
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
    cleanup_stale_staging_dirs(&cache.staging_base, SystemTime::now(), STAGING_MAX_AGE);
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

fn cleanup_stale_staging_dirs(staging_base: &Path, now: SystemTime, max_age: Duration) {
    cleanup_stale_staging_dirs_with(
        staging_base,
        now,
        max_age,
        CLEANUP_MAX_SCAN,
        CLEANUP_MAX_ENTRIES,
        CLEANUP_MAX_DURATION,
        process_alive,
    );
}

fn cleanup_stale_staging_dirs_with(
    staging_base: &Path,
    now: SystemTime,
    max_age: Duration,
    max_scan: usize,
    max_entries: usize,
    max_duration: Duration,
    is_alive: impl Fn(Pid) -> bool,
) {
    if max_scan == 0 || max_entries == 0 {
        return;
    }
    if !std::fs::symlink_metadata(staging_base).is_ok_and(|metadata| metadata.is_dir()) {
        return;
    }
    let Ok(mut entries) = std::fs::read_dir(staging_base) else {
        return;
    };
    let started = Instant::now();
    let mut scanned = 0;
    let mut removed = 0;
    while scanned < max_scan && removed < max_entries {
        if scanned > 0 && started.elapsed() > max_duration {
            break;
        }
        let Some(entry) = entries.next() else {
            break;
        };
        scanned += 1;
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = staging_owner(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        let path = entry.path();
        // `symlink_metadata` does not follow a symlink, so only a real directory counts.
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        if !metadata.is_dir() || !age.is_some_and(|age| age >= max_age) || is_alive(pid) {
            continue;
        }
        let Some(_guard) = stage_lock_free(&path) else {
            continue;
        };
        let _ = std::fs::remove_dir_all(&path);
        removed += 1;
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

    let (api, probed) = resolve_libtest_api(release, release_version_is_overridden(), || {
        probe_libtest_api(request, staging)
    })?;

    compile(&mut core_command(request, staging, &core_src, &metadata), "core")?;

    let mut attempt = 0;
    compile_harness_with_fallback(
        api,
        probed,
        || probe_libtest_api(request, staging),
        |api| {
            if attempt > 0 {
                let _ = std::fs::remove_file(staging.join(format!("lib{HARNESS_CRATE}.rlib")));
            }
            attempt += 1;
            compile(
                &mut harness_command(request, staging, &harness_src, &metadata, release, api),
                "harness",
            )
        },
    )?;
    let _ = std::fs::remove_dir_all(staging.join("src"));
    let _ = std::fs::remove_dir_all(staging.join("probe"));
    Ok(())
}

/// The libtest entry points the harness must provide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibtestApi {
    /// `test_main_static`, which exits the process on failure.
    Static,
    /// `test_main_static`, plus `test_main_with_exit_callback` to run code before exiting.
    ExitCallback,
    /// `test_main_env_args` and `test_main`, which return an `ExitCode`.
    EnvArgs,
}

fn resolve_libtest_api(
    release: &str,
    overridden: bool,
    probe: impl FnOnce() -> Result<LibtestApi, String>,
) -> Result<(LibtestApi, bool), String> {
    if overridden {
        return probe().map(|api| (api, true));
    }
    // Probe before accepting Static: a newer toolchain whose release string was
    // spoofed to <=1.87 still compiles in Static mode, so the compile-failure
    // fallback would never run and agent finalization would stay inside the
    // last timed test.
    match libtest_api_for_release(release) {
        Some(LibtestApi::Static) | None => probe().map(|api| (api, true)),
        Some(api) => Ok((api, false)),
    }
}

fn compile_harness_with_fallback(
    api: LibtestApi,
    probed: bool,
    probe: impl FnOnce() -> Result<LibtestApi, String>,
    mut compile_harness: impl FnMut(LibtestApi) -> Result<(), String>,
) -> Result<(), String> {
    let error = match compile_harness(api) {
        Ok(()) => return Ok(()),
        Err(error) if probed => return Err(error),
        Err(error) => error,
    };
    match probe() {
        Ok(probed_api) if probed_api != api => compile_harness(probed_api),
        _ => Err(error),
    }
}

fn release_version_is_overridden() -> bool {
    std::env::var_os("RUSTC_OVERRIDE_VERSION_STRING").is_some()
}

/// Classifies the libtest API for known stable `rustc` semver releases without
/// spawning `rustc --emit=metadata` probe processes. Returns `None` for
/// pre-release (nightly/beta/dev), custom, or unrecognized versions so the
/// caller falls back to probing.
fn libtest_api_for_release(release: &str) -> Option<LibtestApi> {
    let mut parts = release.split('.');
    let major = parse_semver_part(parts.next()?)?;
    let minor = parse_semver_part(parts.next()?)?;
    let _patch = parse_semver_part(parts.next()?)?;
    if parts.next().is_some() || major != 1 {
        return None;
    }
    Some(match minor {
        ..=87 => LibtestApi::Static,
        88..=99 => LibtestApi::ExitCallback,
        100.. => LibtestApi::EnvArgs,
    })
}

fn parse_semver_part(part: &str) -> Option<u32> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse().ok()
}

fn probe_libtest_api(request: &Request, staging: &Path) -> Result<LibtestApi, String> {
    if has_libtest_item(request, staging, "test::test_main_env_args")? {
        Ok(LibtestApi::EnvArgs)
    } else if has_libtest_item(request, staging, "test::test_main_with_exit_callback::<fn()>")? {
        Ok(LibtestApi::ExitCallback)
    } else {
        Ok(LibtestApi::Static)
    }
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

fn core_command(request: &Request, staging: &Path, core_src: &Path, metadata: &str) -> Command {
    let mut core = rustc(request);
    core.args(["--crate-name", CORE_CRATE, "--crate-type", "rlib", "--edition", "2021"])
        .args([
            "-C",
            "opt-level=0",
            "-C",
            &format!("metadata={metadata}"),
            "--cap-lints",
            "allow",
        ])
        .arg("--out-dir")
        .arg(staging)
        .arg(core_src.join("lib.rs"));
    core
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
            "opt-level=0",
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
        [dir.to_path_buf(), dir.join(STAGING_BASE)]
            .into_iter()
            .filter(|dir| dir.is_dir())
            .flat_map(|dir| std::fs::read_dir(dir).unwrap().flatten())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp-"))
            .collect()
    }

    fn sweep(staging_base: &Path, now: SystemTime, max_scan: usize, max_entries: usize) {
        cleanup_stale_staging_dirs_with(
            staging_base,
            now,
            STAGING_MAX_AGE,
            max_scan,
            max_entries,
            Duration::from_secs(60),
            |_| false,
        );
    }

    fn aged(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap() + Duration::from_secs(7200)
    }

    fn staging_base(dir: &Path) -> PathBuf {
        let path = dir.join(STAGING_BASE);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn staging_dir(staging_base: &Path, pid: Pid, index: usize) -> PathBuf {
        let path = staging_base.join(format!("{}.tmp-{pid}-{index}", "a".repeat(16)));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    // Above the kernel's pid limit, so no process ever owns it.
    #[cfg(unix)]
    const NEVER_LIVE_PID: Pid = Pid::MAX;

    #[cfg(unix)]
    fn backdate(path: &Path) {
        let modified = SystemTime::now() - (STAGING_MAX_AGE + Duration::from_secs(60));
        File::open(path).unwrap().set_modified(modified).unwrap();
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
        let path = cache.staging_path(0);
        assert_eq!(path.parent(), Some(cache.staging_base.as_path()));
        let staging = path.file_name().unwrap().to_string_lossy().to_string();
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
        let staging = staging_base(&dir);
        let live_pid: Pid = 22222;
        let stale = staging_dir(&staging, 11111, 1);
        let live = staging_dir(&staging, live_pid, 1);
        let modified = std::fs::metadata(&stale).unwrap().modified().unwrap();

        cleanup_stale_staging_dirs_with(
            &staging,
            modified + Duration::from_secs(1800),
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            |pid| pid == live_pid,
        );
        assert!(stale.is_dir(), "a recent staging directory is kept");

        cleanup_stale_staging_dirs_with(
            &staging,
            modified + Duration::from_secs(7200),
            STAGING_MAX_AGE,
            CLEANUP_MAX_SCAN,
            CLEANUP_MAX_ENTRIES,
            Duration::from_secs(60),
            |pid| pid == live_pid,
        );
        assert!(!stale.exists());
        assert!(live.is_dir(), "a running wrapper keeps its staging directory");
        assert!(staging.is_dir(), "cleanup never removes the staging base");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_preserves_staging_dir_with_held_stage_lock() {
        let dir = base("stage-lock");
        let staging = staging_base(&dir);
        let stale = staging_dir(&staging, 99999, 1);
        let guard = lock_staging(&stale).expect("staging lock acquired");
        let later = aged(&stale);

        sweep(&staging, later, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        assert!(stale.is_dir(), "held staging lock preserves the staging directory");

        drop(guard);
        sweep(&staging, later, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        assert!(!stale.exists(), "released staging lock allows cleanup");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_respects_entry_budget() {
        let dir = base("budget");
        let staging = staging_base(&dir);
        let stale_dirs: Vec<PathBuf> = (0..4).map(|index| staging_dir(&staging, 11111, index)).collect();
        let unrelated_dirs: Vec<PathBuf> = (0..4)
            .map(|index| {
                let path = staging.join(format!("unrelated-{index}"));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        let now = aged(&stale_dirs[0]);

        sweep(&staging, now, CLEANUP_MAX_SCAN, 0);
        assert_eq!(
            stale_dirs.iter().filter(|path| path.is_dir()).count(),
            4,
            "a zero entry budget removes nothing"
        );

        sweep(&staging, now, CLEANUP_MAX_SCAN, 1);
        assert_eq!(stale_dirs.iter().filter(|path| path.is_dir()).count(), 3);

        sweep(&staging, now, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        assert_eq!(stale_dirs.iter().filter(|path| path.is_dir()).count(), 0);
        assert_eq!(unrelated_dirs.iter().filter(|path| path.is_dir()).count(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_is_not_starved_by_persistent_or_live_entries() {
        let dir = base("no-starvation");
        let staging = staging_base(&dir);
        let persistent = persistent_files(&dir, 300);
        let stale = staging_dir(&staging, 11111, 0);
        let now = aged(&stale);

        sweep(&staging, now, CLEANUP_MAX_SCAN, 1);
        assert!(
            !stale.exists(),
            "persistent cache entries must not starve stale staging cleanup"
        );
        assert_eq!(persistent.iter().filter(|path| path.is_file()).count(), 300);

        let live_pid: Pid = 22222;
        let live: Vec<PathBuf> = (0..5).map(|index| staging_dir(&staging, live_pid, index)).collect();
        let stale: Vec<PathBuf> = (0..3).map(|index| staging_dir(&staging, 11111, index)).collect();
        let now = aged(&stale[0]);
        for _ in 0..3 {
            cleanup_stale_staging_dirs_with(
                &staging,
                now,
                STAGING_MAX_AGE,
                CLEANUP_MAX_SCAN,
                2,
                Duration::from_secs(60),
                |pid| pid == live_pid,
            );
        }
        assert!(
            stale.iter().all(|path| !path.exists()),
            "live entries must not starve stale staging cleanup"
        );
        assert_eq!(live.iter().filter(|path| path.is_dir()).count(), 5);
        assert!(persistent.iter().all(|path| path.is_file()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_reaches_stale_dirs_past_one_window() {
        let dir = base("window");
        let staging = staging_base(&dir);
        let stale: Vec<PathBuf> = (0..8).map(|index| staging_dir(&staging, 11111, index)).collect();
        let now = aged(&stale[0]);
        let max_scan = 4;

        sweep(&staging, now, max_scan, max_scan);
        let remaining = stale.iter().filter(|path| path.is_dir()).count();
        assert!(remaining > 0, "a single sweep must not scan every entry");
        assert!(
            remaining >= stale.len() - max_scan,
            "a sweep must only scan a window of entries"
        );

        let mut sweeps = 0;
        while stale.iter().any(|path| path.exists()) {
            assert!(sweeps < 32, "bounded sweeps never reached every stale directory");
            sweep(&staging, now, max_scan, max_scan);
            sweeps += 1;
        }
        assert!(staging.is_dir(), "cleanup never removes the staging base");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_drains_staging_dirs_without_a_cursor() {
        let dir = base("drain");
        let staging = staging_base(&dir);
        let live_pid: Pid = 22222;
        let live: Vec<PathBuf> = (0..3).map(|index| staging_dir(&staging, live_pid, index)).collect();
        let recent: Vec<PathBuf> = (0..3).map(|index| staging_dir(&staging, 33333, index)).collect();
        let stale: Vec<PathBuf> = (0..6)
            .map(|index| {
                let path = staging_dir(&staging, 11111, index);
                backdate(&path);
                path
            })
            .collect();
        let now = SystemTime::now();

        let mut sweeps = 0;
        while stale.iter().any(|path| path.exists()) {
            assert!(sweeps < 32, "bounded sweeps never reached every stale directory");
            cleanup_stale_staging_dirs_with(
                &staging,
                now,
                STAGING_MAX_AGE,
                CLEANUP_MAX_SCAN,
                2,
                Duration::from_secs(60),
                |pid| pid == live_pid,
            );
            sweeps += 1;
        }
        assert_eq!(
            sweeps, 3,
            "each sweep spends its whole entry budget on stale directories"
        );
        assert_eq!(live.iter().filter(|path| path.is_dir()).count(), 3);
        assert_eq!(recent.iter().filter(|path| path.is_dir()).count(), 3);
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 6);
        assert!(
            !staging.join(".cleanup-cursor").exists(),
            "cleanup must not persist a cursor file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_respects_zero_window_and_zero_budget() {
        let dir = base("zero-limits");
        let staging = staging_base(&dir);
        let stale = staging_dir(&staging, 11111, 0);
        let now = aged(&stale);

        sweep(&staging, now, 0, CLEANUP_MAX_ENTRIES);
        assert!(stale.is_dir(), "a zero scan window leaves every entry alone");

        sweep(&staging, now, CLEANUP_MAX_SCAN, 0);
        assert!(stale.is_dir(), "a zero entry budget removes nothing");

        sweep(&staging, now, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        assert!(!stale.exists(), "the default budgets remove a stale staging directory");
        assert!(staging.is_dir(), "cleanup never removes the staging base");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn ignores_a_symlinked_staging_base() {
        let dir = base("staging-symlink");
        let cache = cache(&dir);
        let target = dir.join("real-staging");
        let stale = staging_dir(&target, NEVER_LIVE_PID, 0);
        std::os::unix::fs::symlink(&target, &cache.staging_base).unwrap();

        let now = aged(&target);
        sweep(&cache.staging_base, now, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        assert!(stale.is_dir(), "a symlinked staging base is not swept");

        assert!(
            cache.create_staging().is_err(),
            "a symlinked staging base does not create staging directories"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
        assert!(std::fs::symlink_metadata(&cache.staging_base).unwrap().is_symlink());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn publishes_from_the_staging_base_past_persistent_cache_entries() {
        let dir = base("publish");
        let cache = cache(&dir);
        let staging = staging_base(&dir);
        let stale: Vec<PathBuf> = (0..4)
            .map(|index| {
                let path = staging_dir(&staging, NEVER_LIVE_PID, index);
                backdate(&path);
                path
            })
            .collect();
        let persistent: Vec<PathBuf> = (0..300)
            .map(|index| {
                let path = dir.join(format!("{index:016x}"));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        let calls = AtomicUsize::new(0);
        let build = |staging: &Path| {
            assert_eq!(staging.parent(), Some(cache.staging_base.as_path()));
            assert!(!cache.dir.exists(), "the build publishes only on rename");
            calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(rlib(staging), b"rlib").map_err(|e| e.to_string())
        };
        let built = ensure_with(&cache, WAIT_TIMEOUT, build).unwrap();

        assert_eq!(built.rlib, cache.rlib.canonicalize().unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            stale.iter().any(|path| !path.exists()),
            "cleanup always scans the first entry"
        );
        for _ in 0..stale.len() {
            if stale.iter().all(|path| !path.exists()) {
                break;
            }
            ensure_with(&cache, WAIT_TIMEOUT, build).unwrap();
        }
        assert!(
            stale.iter().all(|path| !path.exists()),
            "stale staging directories are reclaimed"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(staging.is_dir(), "cleanup never removes the staging base");
        assert!(
            leftovers(&dir).is_empty(),
            "the build published out of the staging base"
        );
        assert!(
            persistent.iter().all(|path| path.is_dir()),
            "persistent cache entries are untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_entries_that_are_not_stale_staging_directories() {
        let dir = base("kept");
        let staging = staging_base(&dir);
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
            std::fs::create_dir_all(staging.join(name)).unwrap();
        }
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = format!("{key}.tmp-{dead}-2");
        std::os::unix::fs::symlink(&target, staging.join(&link)).unwrap();
        names.push(link);
        let stale = staging_dir(&staging, dead, 3);

        let now = aged(&stale);
        sweep(&staging, now, CLEANUP_MAX_SCAN, CLEANUP_MAX_ENTRIES);
        for name in &names {
            assert!(staging.join(name).symlink_metadata().is_ok(), "{name} was removed");
        }
        assert!(target.is_dir());
        assert!(!stale.exists(), "the only stale staging directory is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_libtest_api_for_known_stable_releases() {
        for (release, expected) in [
            ("1.81.0", Some(LibtestApi::Static)),
            ("1.87.0", Some(LibtestApi::Static)),
            ("1.87.9", Some(LibtestApi::Static)),
            ("1.88.0", Some(LibtestApi::ExitCallback)),
            ("1.98.1", Some(LibtestApi::ExitCallback)),
            ("1.99.0", Some(LibtestApi::ExitCallback)),
            ("1.99.3", Some(LibtestApi::ExitCallback)),
            ("1.100.0", Some(LibtestApi::EnvArgs)),
            ("1.100.1", Some(LibtestApi::EnvArgs)),
            ("1.105.0", Some(LibtestApi::EnvArgs)),
            // Pre-releases, non-1.x, and malformed versions fall back to probing.
            ("1.96.0-nightly", None),
            ("1.100.0-beta.1", None),
            ("1.101.0-dev", None),
            ("1.98.1+custom", None),
            ("2.0.0", None),
            ("0.12.0", None),
            ("1.98", None),
            ("1.98.1.0", None),
            ("1.98.a", None),
            ("1.+98.0", None),
            ("", None),
        ] {
            assert_eq!(libtest_api_for_release(release), expected, "release={release}");
        }
    }

    #[test]
    fn resolve_libtest_api_skips_probe_on_known_stable_and_falls_back_otherwise() {
        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.88.0", false, || {
            probed = true;
            Ok(LibtestApi::Static)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::ExitCallback, false));
        assert!(!probed, "1.88+ stable release must not spawn rustc probes");

        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.98.1", false, || {
            probed = true;
            Ok(LibtestApi::Static)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::ExitCallback, false));
        assert!(!probed, "known stable release must not spawn rustc probes");

        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.100.1", false, || {
            probed = true;
            Ok(LibtestApi::Static)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::EnvArgs, false));
        assert!(!probed);

        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.87.0", false, || {
            probed = true;
            Ok(LibtestApi::ExitCallback)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::ExitCallback, true));
        assert!(
            probed,
            "Static release string must probe so spoofed newer toolchains still discover ExitCallback"
        );

        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.81.0", false, || {
            probed = true;
            Ok(LibtestApi::Static)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::Static, true));
        assert!(probed, "Static release string must probe");

        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.99.0", true, || {
            probed = true;
            Ok(LibtestApi::EnvArgs)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::EnvArgs, true));
        assert!(probed, "overridden release string must fall back to probing");

        let mut probed = false;
        let (api, did_probe) = resolve_libtest_api("1.101.0-nightly", false, || {
            probed = true;
            Ok(LibtestApi::EnvArgs)
        })
        .unwrap();
        assert_eq!((api, did_probe), (LibtestApi::EnvArgs, true));
        assert!(probed, "nightly release must fall back to probing");

        let err = resolve_libtest_api("1.101.0-beta.1", false, || Err("probe failed".to_string())).unwrap_err();
        assert_eq!(err, "probe failed");
    }

    #[test]
    fn compile_harness_retries_with_probed_api_when_release_selected_build_fails() {
        // Fast-path success does not probe.
        let mut probed = false;
        let mut attempts = Vec::new();
        compile_harness_with_fallback(
            LibtestApi::ExitCallback,
            false,
            || {
                probed = true;
                Ok(LibtestApi::EnvArgs)
            },
            |api| {
                attempts.push(api);
                Ok(())
            },
        )
        .unwrap();
        assert!(!probed);
        assert_eq!(attempts, vec![LibtestApi::ExitCallback]);

        // Release-selected build failure probes and retries once when the probed API differs.
        let mut probed = false;
        let mut attempts = Vec::new();
        compile_harness_with_fallback(
            LibtestApi::ExitCallback,
            false,
            || {
                probed = true;
                Ok(LibtestApi::EnvArgs)
            },
            |api| {
                attempts.push(api);
                if api == LibtestApi::EnvArgs {
                    Ok(())
                } else {
                    Err("wrong libtest api".to_string())
                }
            },
        )
        .unwrap();
        assert!(probed);
        assert_eq!(attempts, vec![LibtestApi::ExitCallback, LibtestApi::EnvArgs]);

        // If the probed API matches the failed release-selected API, do not retry and keep the original error.
        let mut attempts = Vec::new();
        let err = compile_harness_with_fallback(
            LibtestApi::ExitCallback,
            false,
            || Ok(LibtestApi::ExitCallback),
            |api| {
                attempts.push(api);
                Err("compile failed".to_string())
            },
        )
        .unwrap_err();
        assert_eq!(err, "compile failed");
        assert_eq!(attempts, vec![LibtestApi::ExitCallback]);

        // If probing itself fails, preserve the original compile error.
        let err = compile_harness_with_fallback(
            LibtestApi::ExitCallback,
            false,
            || Err("probe failed".to_string()),
            |_| Err("compile failed".to_string()),
        )
        .unwrap_err();
        assert_eq!(err, "compile failed");

        // Already-probed build failure does not probe or retry.
        let mut probed = false;
        let mut attempts = Vec::new();
        let err = compile_harness_with_fallback(
            LibtestApi::EnvArgs,
            true,
            || {
                probed = true;
                Ok(LibtestApi::Static)
            },
            |api| {
                attempts.push(api);
                Err("probed compile failed".to_string())
            },
        )
        .unwrap_err();
        assert!(!probed);
        assert_eq!(err, "probed compile failed");
        assert_eq!(attempts, vec![LibtestApi::EnvArgs]);
    }

    #[test]
    fn core_and_harness_compile_with_opt_level_0() {
        let request = Request {
            rustc: PathBuf::from("rustc"),
            target: None,
            sysroot: None,
            cache_dir: PathBuf::from("/tmp/cache"),
            agent: PathBuf::from("/tmp/agent"),
        };
        let staging = PathBuf::from("/tmp/staging");
        let core_src = PathBuf::from("/tmp/staging/src/core");
        let harness_src = PathBuf::from("/tmp/staging/src/harness");

        for (label, cmd) in [
            ("core", core_command(&request, &staging, &core_src, "dd-test-meta")),
            (
                "harness",
                harness_command(
                    &request,
                    &staging,
                    &harness_src,
                    "dd-test-meta",
                    "1.98.1",
                    LibtestApi::ExitCallback,
                ),
            ),
        ] {
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(
                args.windows(2).any(|w| w == ["-C", "opt-level=0"]),
                "{label} command must pass -C opt-level=0: {args:?}"
            );
            assert!(
                !args.iter().any(|a| a == "opt-level=1"),
                "{label} command must not pass opt-level=1: {args:?}"
            );
        }
    }
}
