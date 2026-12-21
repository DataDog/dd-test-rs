// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! `RUSTC_WORKSPACE_WRAPPER` that injects the Datadog test harness into `--test` builds.
//!
//! Cargo runs `dd-test-wrapper <rustc> <args>...`. Every compilation passes
//! through unchanged, except test harness builds, which get
//! `--extern test=<harness>` so the generated `main` calls our libtest shim.
//! Instrumented test binaries run `dd-test-wrapper agent` to report results.
//! `dd-test-wrapper --version` prints the version.

mod harness;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(rustc) = args.next() else {
        eprintln!("usage: RUSTC_WORKSPACE_WRAPPER=dd-test-wrapper cargo test");
        return ExitCode::from(2);
    };
    if rustc == "agent" {
        close_inherited_fds();
        return ExitCode::from(dd_test_agent::run().clamp(0, 255) as u8);
    }
    if rustc == "--version" || rustc == "-V" {
        println!("dd-test-wrapper {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let mut args: Vec<OsString> = args.collect();
    let Some(extra) = injection(&rustc, &args) else {
        return run(Command::new(rustc).args(args));
    };
    let dep_info = dep_info_path(&args);
    args.extend(extra);
    let status = match Command::new(rustc).args(args).status() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("dd-test-wrapper: failed to run rustc: {error}");
            return ExitCode::from(1);
        }
    };
    if status.success() {
        if let Some(path) = dep_info {
            track_wrapper(&path);
        }
    }
    ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8)
}

/// The dep-info file Cargo asks rustc to write: `<out-dir>/<crate-name><extra-filename>.d`.
fn dep_info_path(args: &[OsString]) -> Option<PathBuf> {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let out_dir = value(&args, "--out-dir")?;
    let crate_name = value(&args, "--crate-name")?;
    let extra = args
        .iter()
        .find_map(|a| a.strip_prefix("extra-filename="))
        .unwrap_or("");
    Some(PathBuf::from(out_dir).join(format!("{crate_name}{extra}.d")))
}

/// Cargo does not see the injected harness. Listing the wrapper as a source of
/// the test binary makes Cargo rebuild instrumented tests when the wrapper changes.
/// Cargo only reads the first rule of the file, so the path goes there.
fn track_wrapper(dep_info: &std::path::Path) {
    let (Ok(contents), Ok(wrapper)) = (std::fs::read_to_string(dep_info), std::env::current_exe()) else {
        return;
    };
    let wrapper = wrapper
        .canonicalize()
        .unwrap_or(wrapper)
        .to_string_lossy()
        .replace(' ', "\\ ");
    let (first, rest) = contents.split_once('\n').unwrap_or((&contents, ""));
    let _ = std::fs::write(dep_info, format!("{first} {wrapper}\n{rest}"));
}

fn debug(message: impl std::fmt::Display) {
    if dd_test_agent::env::flag("DD_TRACE_DEBUG").unwrap_or(false) {
        eprintln!("[dd-test-wrapper] {message}");
    }
}

/// Arguments to add to this compilation, if it builds a libtest harness we can instrument.
fn injection(rustc: &OsString, args: &[OsString]) -> Option<Vec<OsString>> {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if !args.iter().any(|a| a == "--test") {
        return None;
    }
    let crate_name = value(&args, "--crate-name").unwrap_or_default();
    if let Some(root) = crate_root(&args) {
        if std::fs::read_to_string(&root).is_ok_and(|s| uses_custom_test_runner(&s)) {
            debug(format!("{crate_name}: custom test runner, not instrumented"));
            return None;
        }
    }
    let out_dir = value(&args, "--out-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let agent = match std::env::current_exe() {
        Ok(exe) => exe.canonicalize().unwrap_or(exe),
        Err(error) => {
            eprintln!(
                "warning: Datadog test harness unavailable for {crate_name}, tests are not instrumented: {error}"
            );
            return None;
        }
    };
    let request = harness::Request {
        rustc: PathBuf::from(rustc),
        target: value(&args, "--target"),
        sysroot: value(&args, "--sysroot"),
        cache_dir: std::env::var_os("DD_TEST_HARNESS_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| out_dir.join("..").join(".dd-test-harness")),
        agent,
    };
    match harness::ensure(&request) {
        Ok(built) => {
            debug(format!("{crate_name}: using harness {}", built.rlib.display()));
            let mut extra: Vec<OsString> = vec![
                "--extern".into(),
                format!("test={}", built.rlib.display()).into(),
                "-L".into(),
                format!("dependency={}", built.dir.display()).into(),
            ];
            let target = effective_target(request.target.as_deref(), built.host.as_deref());
            if exports_dynamic_symbols(target) {
                extra.push("-C".into());
                extra.push(export_dynamic_link_arg(&args).into());
            }
            Some(extra)
        }
        Err(error) => {
            eprintln!(
                "warning: Datadog test harness unavailable for {crate_name}, tests are not instrumented: {error}"
            );
            None
        }
    }
}

/// Resolves the effective compilation target from an explicit `--target` flag or the selected
/// `rustc`'s host triple.
fn effective_target<'a>(explicit: Option<&'a str>, rustc_host: Option<&'a str>) -> Option<&'a str> {
    explicit.or(rustc_host)
}

/// Whether the test binary target uses a GNU/ELF dynamic linker where `dlsym(RTLD_DEFAULT, ...)`
/// only resolves symbols explicitly exported to `.dynsym`.
fn exports_dynamic_symbols(target: Option<&str>) -> bool {
    match target {
        Some(triple) => triple.contains("linux") && !triple.contains("musl"),
        None => cfg!(all(target_os = "linux", not(target_env = "musl"))),
    }
}

/// Returns the `-C link-arg=...` value to export dynamic symbols for the configured linker.
///
/// Direct ELF linkers (`ld`, `ld.lld`, `rust-lld`, etc.) expect `--export-dynamic` directly,
/// whereas compiler drivers (`cc`, `gcc`, `clang`, `gnu-lld-cc`, etc.) expect `-Wl,--export-dynamic`.
fn export_dynamic_link_arg(args: &[String]) -> &'static str {
    let direct = match codegen_value(args, "linker-flavor") {
        Some(flavor) => matches!(flavor, "gnu" | "gnu-lld" | "ld" | "ld.lld" | "lld" | "unix"),
        None => codegen_value(args, "linker").is_some_and(is_direct_linker_name),
    };
    if direct {
        "link-arg=--export-dynamic"
    } else {
        "link-arg=-Wl,--export-dynamic"
    }
}

/// Returns the last value configured for a rustc `-C <key>=<value>` / `--codegen <key>=<value>` option.
fn codegen_value<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    let mut found = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let opt = if arg == "-C" || arg == "--codegen" {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("-C").or_else(|| arg.strip_prefix("--codegen="))
        };
        if let Some(value) = opt.and_then(|o| o.strip_prefix(&prefix)) {
            found = Some(value);
        }
    }
    found
}

fn is_direct_linker_name(linker: &str) -> bool {
    let name = linker.rsplit(['/', '\\']).next().unwrap_or(linker);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(
        name,
        "ld" | "ld.bfd" | "ld.gold" | "ld.lld" | "lld" | "rust-lld" | "mold" | "wild"
    ) || name.starts_with("ld.lld-")
        || name.starts_with("lld-")
        || name.ends_with("-ld")
        || name.ends_with("-ld.bfd")
        || name.ends_with("-ld.gold")
        || name.ends_with("-ld.lld")
}

fn value(args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    args.iter().enumerate().find_map(|(i, arg)| {
        if arg == flag {
            args.get(i + 1).cloned()
        } else {
            arg.strip_prefix(&prefix).map(str::to_string)
        }
    })
}

fn crate_root(args: &[String]) -> Option<PathBuf> {
    args.iter()
        .find(|a| a.ends_with(".rs") && !a.starts_with('-'))
        .map(PathBuf::from)
}

/// Whether the crate attributes, at the top of the crate root, include
/// `#![test_runner(...)]`, possibly inside `#![cfg_attr(...)]`.
fn uses_custom_test_runner(source: &str) -> bool {
    let mut rest = source.strip_prefix('\u{feff}').unwrap_or(source);
    if let Some(after) = rest.strip_prefix("#!") {
        if !skip_trivia(after).starts_with('[') {
            rest = after.find('\n').map_or("", |end| &after[end..]);
        }
    }
    loop {
        let Some(attribute) = skip_trivia(rest)
            .strip_prefix('#')
            .and_then(|a| skip_trivia(a).strip_prefix('!'))
            .and_then(|a| skip_trivia(a).strip_prefix('['))
        else {
            return false;
        };
        let Some((tokens, tail)) = attribute_tokens(attribute) else {
            return false;
        };
        if is_test_runner(&tokens) {
            return true;
        }
        rest = tail;
    }
}

fn is_test_runner(attribute: &str) -> bool {
    let attribute = attribute.strip_prefix("r#").unwrap_or(attribute);
    attribute.starts_with("test_runner(")
        || attribute
            .strip_prefix("cfg_attr(")
            .and_then(|a| a.strip_suffix(')'))
            .is_some_and(|arguments| top_level_items(arguments).into_iter().skip(1).any(is_test_runner))
}

/// The comma-separated items of `tokens` that are not nested in delimiters.
fn top_level_items(tokens: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let (mut depth, mut start) = (0, 0);
    for (i, c) in tokens.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                items.push(&tokens[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    items.push(&tokens[start..]);
    items
}

/// The attribute up to its closing bracket without whitespace, comments and
/// literal contents, and the source after it.
fn attribute_tokens(attribute: &str) -> Option<(String, &str)> {
    let mut tokens = String::new();
    let mut depth = 0usize;
    let mut rest = attribute;
    loop {
        rest = skip_trivia(rest);
        if let Some(length) = literal_length(rest) {
            tokens.push_str("\"\"");
            rest = &rest[length..];
            continue;
        }
        let c = rest.chars().next()?;
        rest = &rest[c.len_utf8()..];
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' if depth == 0 => return Some((tokens, rest)),
            ']' | ')' | '}' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        tokens.push(c);
    }
}

/// The length of the string or character literal `source` starts with.
fn literal_length(source: &str) -> Option<usize> {
    let prefix = usize::from(source.starts_with(['b', 'c']));
    let literal = &source[prefix..];
    if let Some(body) = literal.strip_prefix('\'') {
        let first = body.chars().next()?;
        let end = if first == '\\' {
            2 + body.get(2..)?.find('\'')?
        } else if body[first.len_utf8()..].starts_with('\'') {
            first.len_utf8()
        } else {
            return None;
        };
        return Some(prefix + 1 + end + 1);
    }
    if let Some(raw) = literal.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        let body = raw[hashes..].strip_prefix('"')?;
        let end = body.find(&format!("\"{}", "#".repeat(hashes)))?;
        return Some(prefix + 1 + hashes + 1 + end + 1 + hashes);
    }
    let body = literal.strip_prefix('"')?;
    let mut escaped = false;
    let end = body.find(|c| {
        let closes = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        closes
    })?;
    Some(prefix + 1 + end + 1)
}

fn skip_trivia(mut source: &str) -> &str {
    loop {
        source = source.trim_start();
        if let Some(comment) = source.strip_prefix("//") {
            source = comment.find('\n').map_or("", |end| &comment[end..]);
        } else if source.starts_with("/*") {
            source = skip_block_comment(source);
        } else {
            return source;
        }
    }
}

fn skip_block_comment(source: &str) -> &str {
    let bytes = source.as_bytes();
    let (mut i, mut depth) = (0, 0);
    while i + 1 < bytes.len() {
        match &bytes[i..i + 2] {
            b"/*" => (depth, i) = (depth + 1, i + 2),
            b"*/" => {
                (depth, i) = (depth - 1, i + 2);
                if depth == 0 {
                    return &source[i..];
                }
            }
            _ => i += 1,
        }
    }
    ""
}

/// Closes the descriptors the agent inherited from the test binary. The agent
/// outlives it as the finalizer of a `cargo nextest run`, and nextest reports a
/// leak while a pipe of the run stays open.
#[cfg(unix)]
fn close_inherited_fds() {
    const FALLBACK_MAX_FD: libc::c_int = 65_536;
    for path in [c"/proc/self/fd", c"/dev/fd"] {
        let dir = unsafe { libc::opendir(path.as_ptr()) };
        if dir.is_null() {
            continue;
        }
        let dir_fd = unsafe { libc::dirfd(dir) };
        if dir_fd < 0 {
            unsafe { libc::closedir(dir) };
            continue;
        }
        let mut fds = Vec::new();
        loop {
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                break;
            }
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
            let fd = name.to_str().ok().and_then(|name| name.parse::<libc::c_int>().ok());
            fds.extend(fd.filter(|fd| *fd > 2 && *fd != dir_fd));
        }
        unsafe { libc::closedir(dir) };
        for fd in fds {
            unsafe { libc::close(fd) };
        }
        return;
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let max_fd = match unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } {
        0 => limit.rlim_cur.max(limit.rlim_max).min(FALLBACK_MAX_FD as libc::rlim_t) as libc::c_int,
        _ => FALLBACK_MAX_FD,
    };
    for fd in 3..max_fd {
        unsafe { libc::close(fd) };
    }
}

#[cfg(not(unix))]
fn close_inherited_fds() {}

#[cfg(unix)]
fn run(command: &mut Command) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    eprintln!("dd-test-wrapper: failed to run rustc: {error}");
    ExitCode::from(1)
}

#[cfg(not(unix))]
fn run(command: &mut Command) -> ExitCode {
    match command.status() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(1) as u8),
        Err(error) => {
            eprintln!("dd-test-wrapper: failed to run rustc: {error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_flag_values_in_both_forms() {
        let args = strings(&["--crate-name", "foo", "--target=aarch64-apple-darwin", "src/lib.rs"]);
        assert_eq!(value(&args, "--crate-name").as_deref(), Some("foo"));
        assert_eq!(value(&args, "--target").as_deref(), Some("aarch64-apple-darwin"));
        assert_eq!(value(&args, "--sysroot"), None);
        assert_eq!(crate_root(&args), Some(PathBuf::from("src/lib.rs")));
    }

    #[test]
    fn detects_custom_test_runner_attributes() {
        for source in [
            "#![feature(custom_test_frameworks)]\n#![test_runner(crate::runner)]\n",
            "#! [ test_runner ( crate::runner ) ]",
            "#![cfg_attr(test, test_runner(crate::runner))]",
            "#![no_std]\n#![cfg_attr(all(test, target_os = \"none\"), test_runner(crate::runner))]",
            "//! Docs\n/* note */\n#![doc = \"/*\"]\n#![test_runner(crate::runner)]",
            "#![doc = r#\"a \"]\" b\"#]\n#![doc = \"\\\"]\"]\n#![cfg_attr(test, /* why */ test_runner(crate::runner))]",
            "\u{feff}#![test_runner(crate::runner)]",
            "#![doc = concat!(']', '\\'', '\\u{5d}', b']', \" docs\")]\n#![test_runner(crate::runner)]",
            "#![cfg_attr(test, allow(dead_code), cfg_attr(unix, test_runner(crate::runner)))]",
            "#![no_std]\n# /* why */ ![test_runner(crate::runner)]",
            "#![r#cfg_attr(test, r#test_runner(crate::runner))]",
        ] {
            assert!(uses_custom_test_runner(source), "{source}");
        }
        for source in [
            "// #![test_runner(crate::runner)]\nfn main() {}",
            "/* #![test_runner(crate::runner)] /* nested */ */",
            "fn setup_test_runner() {}\n#[test]\nfn uses() { setup_test_runner(); }",
            "#![cfg_attr(test, allow(dead_code))]\nfn test_runner(_: &[&dyn Fn()]) {}",
            "#!/usr/bin/env rust-script\nfn test_runner() {}",
            "//! #![test_runner(crate::runner)]\nfn main() {}",
            "const EXAMPLE: &str = \"#![test_runner (crate::runner)]\";",
            "#![doc = r#\"#![test_runner(crate::runner)]\"#]",
            "#![doc = \"\\\"]#![test_runner(crate::runner)]\"]",
            "fn main() {}\n#![test_runner(crate::runner)]",
            "#![cfg_attr(test, doc = stringify!(example, test_runner (example)))]",
            "#![cfg_attr(test_runner(x), allow(dead_code))]",
        ] {
            assert!(!uses_custom_test_runner(source), "{source}");
        }
    }

    #[test]
    fn exports_dynamic_symbols_resolves_explicit_and_rustc_host_targets() {
        // Without explicit --target, the selected rustc's host triple decides whether
        // dynamic symbol export is needed (critical when a musl wrapper drives a GNU rustc).
        assert!(exports_dynamic_symbols(effective_target(
            None,
            Some("x86_64-unknown-linux-gnu")
        )));
        assert!(exports_dynamic_symbols(effective_target(
            None,
            Some("aarch64-unknown-linux-gnu")
        )));
        assert!(!exports_dynamic_symbols(effective_target(
            None,
            Some("x86_64-unknown-linux-musl")
        )));
        assert!(!exports_dynamic_symbols(effective_target(
            None,
            Some("aarch64-apple-darwin")
        )));
        assert!(!exports_dynamic_symbols(effective_target(
            None,
            Some("x86_64-pc-windows-msvc")
        )));

        // Explicit --target overrides the rustc host triple in both directions.
        assert!(!exports_dynamic_symbols(effective_target(
            Some("x86_64-unknown-linux-musl"),
            Some("x86_64-unknown-linux-gnu")
        )));
        assert!(exports_dynamic_symbols(effective_target(
            Some("aarch64-unknown-linux-gnu"),
            Some("x86_64-unknown-linux-musl")
        )));
    }

    #[test]
    fn export_dynamic_link_arg_matches_linker_flavor_and_direct_linkers() {
        // Default (compiler driver) uses -Wl,--export-dynamic.
        assert_eq!(
            export_dynamic_link_arg(&strings(&["--test", "src/lib.rs"])),
            "link-arg=-Wl,--export-dynamic"
        );
        assert_eq!(
            export_dynamic_link_arg(&strings(&["-C", "linker=clang", "-C", "link-arg=-fuse-ld=lld"])),
            "link-arg=-Wl,--export-dynamic"
        );
        assert_eq!(
            export_dynamic_link_arg(&strings(&["-C", "linker=x86_64-linux-gnu-gcc"])),
            "link-arg=-Wl,--export-dynamic"
        );
        assert_eq!(
            export_dynamic_link_arg(&strings(&["-C", "linker-flavor=gnu-lld-cc"])),
            "link-arg=-Wl,--export-dynamic"
        );
        assert_eq!(
            export_dynamic_link_arg(&strings(&["-Clinker-flavor=gcc"])),
            "link-arg=-Wl,--export-dynamic"
        );

        // Explicit direct-linker flavors use --export-dynamic without -Wl,.
        for args in [
            &["-C", "linker=rust-lld", "-C", "linker-flavor=ld.lld"][..],
            &["-Clinker-flavor=ld.lld"][..],
            &["-C", "linker-flavor=gnu-lld"][..],
            &["-C", "linker-flavor=gnu"][..],
            &["-C", "linker-flavor=ld"][..],
            &["--codegen", "linker-flavor=ld.lld"][..],
            &["--codegen=linker-flavor=gnu-lld"][..],
        ] {
            assert_eq!(
                export_dynamic_link_arg(&strings(args)),
                "link-arg=--export-dynamic",
                "{args:?}"
            );
        }

        // Direct linker binaries without an explicit linker-flavor also get --export-dynamic.
        for args in [
            &["-C", "linker=rust-lld"][..],
            &["-Clinker=/usr/bin/ld.lld"][..],
            &["-C", "linker=/usr/bin/ld.lld-18"][..],
            &["-C", "linker=ld"][..],
            &["-C", "linker=ld.bfd"][..],
            &["-C", "linker=ld.gold"][..],
            &["-C", "linker=mold"][..],
            &["-C", "linker=x86_64-linux-gnu-ld.bfd"][..],
        ] {
            assert_eq!(
                export_dynamic_link_arg(&strings(args)),
                "link-arg=--export-dynamic",
                "{args:?}"
            );
        }

        // Explicit linker-flavor overrides linker binary heuristic, and last flag wins.
        assert_eq!(
            export_dynamic_link_arg(&strings(&[
                "-C",
                "linker=rust-lld",
                "-C",
                "linker-flavor=ld.lld",
                "-C",
                "linker-flavor=gnu-lld-cc",
            ])),
            "link-arg=-Wl,--export-dynamic"
        );
        assert_eq!(
            export_dynamic_link_arg(&strings(&[
                "-C",
                "linker=cc",
                "-C",
                "linker-flavor=gnu-cc",
                "-C",
                "linker-flavor=ld.lld",
            ])),
            "link-arg=--export-dynamic"
        );
    }
}
