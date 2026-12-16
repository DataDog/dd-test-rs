// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Files under the tree `bazel test` prepares for a test binary.
//!
//! A test reads its data files through the runfiles tree, or through the
//! manifest that maps every runfile to a path when the tree cannot be built.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// The path `raw` names, as it is or inside the runfiles tree.
pub fn resolve(raw: &str) -> Option<PathBuf> {
    resolve_with(raw, |key| std::env::var(key).ok())
}

pub fn resolve_with(raw: &str, get: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    if path.is_file() {
        return Some(PathBuf::from(raw));
    }
    if path.is_relative() {
        if let Some(found) = resolve_in_roots(raw, &get) {
            return Some(found);
        }
    }
    resolve_in_manifest(raw, &get)
}

fn resolve_in_roots(raw: &str, get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let workspace = non_empty(get, "TEST_WORKSPACE");
    for key in ["RUNFILES_DIR", "TEST_SRCDIR"] {
        let Some(root) = non_empty(get, key) else { continue };
        let root = Path::new(&root);
        if let Some(found) = under(root, raw) {
            return Some(found);
        }
        let Some(workspace) = workspace.as_deref() else {
            continue;
        };
        let main = raw.strip_prefix("_main/");
        if let Some(rest) = main.filter(|_| workspace != "_main") {
            if let Some(found) = under(root, &format!("{workspace}/{rest}")) {
                return Some(found);
            }
        }
        if let Some(rest) = raw.strip_prefix(&format!("{workspace}/")) {
            if let Some(found) = under(root, &format!("_main/{rest}")) {
                return Some(found);
            }
        } else if main.is_none() {
            if let Some(found) = under(root, &format!("{workspace}/{raw}")) {
                return Some(found);
            }
        }
    }
    None
}

fn resolve_in_manifest(raw: &str, get: &impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let manifest = non_empty(get, "RUNFILES_MANIFEST_FILE")?;
    let workspace = non_empty(get, "TEST_WORKSPACE");
    let text = std::fs::read_to_string(manifest).ok()?;
    for line in text.lines() {
        let Some((rlocation, target)) = manifest_line(line) else {
            continue;
        };
        if !aliased(&rlocation, raw, workspace.as_deref()) {
            continue;
        }
        let target = target.trim_end_matches('\r');
        if target.is_empty() {
            continue;
        }
        let path = Path::new(target);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

/// The rlocation and target of a manifest line, which escapes spaces as `\s` on a line that starts with a space.
fn manifest_line(line: &str) -> Option<(Cow<'_, str>, Cow<'_, str>)> {
    let Some(escaped) = line.strip_prefix(' ') else {
        let (rlocation, target) = line.split_once(' ')?;
        return Some((rlocation.into(), target.into()));
    };
    let (rlocation, target) = split_escaped(escaped)?;
    Some((unescape(rlocation).into(), unescape(target).into()))
}

/// The two halves of an escaped manifest line, split on its first unescaped space.
fn split_escaped(line: &str) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == ' ' {
            return Some((&line[..index], &line[index + 1..]));
        }
    }
    None
}

fn unescape(text: &str) -> String {
    let mut unescaped = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            unescaped.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => unescaped.push(' '),
            Some('n') => unescaped.push('\n'),
            Some('b') => unescaped.push('\\'),
            Some(other) => unescaped.extend(['\\', other]),
            None => unescaped.push('\\'),
        }
    }
    unescaped
}

/// Whether `rlocation` names the same runfile as `raw`, with or without a workspace prefix.
fn aliased(rlocation: &str, raw: &str, workspace: Option<&str>) -> bool {
    if rlocation == raw {
        return true;
    }
    let Some(workspace) = workspace else {
        return false;
    };
    match (split_workspace(rlocation, workspace), split_workspace(raw, workspace)) {
        (Some((rlocation_main, rlocation)), Some((raw_main, raw))) => rlocation_main != raw_main && rlocation == raw,
        (Some((rlocation_main, rlocation)), None) => (!rlocation_main || workspace == "_main") && rlocation == raw,
        _ => false,
    }
}

fn split_workspace<'a>(path: &'a str, workspace: &str) -> Option<(bool, &'a str)> {
    match path.strip_prefix("_main/") {
        Some(rest) => Some((true, rest)),
        None => path
            .strip_prefix(workspace)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(|rest| (false, rest)),
    }
}

/// The directory `dir` as the workspace sees it, so that a test reports a path
/// that does not depend on where its runfiles were unpacked.
pub fn normalize_working_dir(dir: &Path) -> PathBuf {
    normalize_working_dir_with(dir, |key| std::env::var(key).ok())
}

pub fn normalize_working_dir_with(dir: &Path, get: impl Fn(&str) -> Option<String>) -> PathBuf {
    let Some(workspace) = non_empty(&get, "TEST_WORKSPACE") else {
        return dir.to_path_buf();
    };
    for key in ["RUNFILES_DIR", "TEST_SRCDIR"] {
        let Some(root) = non_empty(&get, key) else { continue };
        let workspace_root = Path::new(&root).join(&workspace);
        if let Some(relative) = workspace_relative(dir, &workspace_root) {
            return workspace_path(&relative);
        }
    }
    dir.to_path_buf()
}

/// The path of `dir` under `root`, following the symlinks of either when it is not directly under it.
fn workspace_relative(dir: &Path, root: &Path) -> Option<PathBuf> {
    dir.strip_prefix(root).ok().map(Path::to_path_buf).or_else(|| {
        let root = root.canonicalize().ok()?;
        let dir = dir.canonicalize().ok()?;
        dir.strip_prefix(&root).ok().map(Path::to_path_buf)
    })
}

fn workspace_path(relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        return PathBuf::from(".");
    }
    PathBuf::from(relative.to_string_lossy().replace('\\', "/"))
}

fn under(root: &Path, relative: &str) -> Option<PathBuf> {
    let path = root.join(relative);
    path.is_file().then_some(path)
}

fn non_empty(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |key: &str| map.get(key).cloned()
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dd-test-runfiles-{name}-{:x}", crate::ids::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(dir: &Path, relative: &str) -> PathBuf {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "data").unwrap();
        path
    }

    #[test]
    fn reads_a_path_that_exists_as_it_is() {
        let dir = temp("direct");
        let path = file(&dir, "data.json");
        assert_eq!(
            resolve_with(path.to_str().unwrap(), env(&[])),
            Some(path.clone()),
            "a runfile that exists needs no lookup"
        );
        assert_eq!(resolve_with("", env(&[])), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_a_runfile_under_the_runfiles_dir() {
        let dir = temp("runfiles-dir");
        let target = file(&dir, "_main/crates/a/data.json");
        let get = env(&[("RUNFILES_DIR", dir.to_str().unwrap())]);
        assert_eq!(resolve_with("_main/crates/a/data.json", &get), Some(target));
        assert_eq!(resolve_with("_main/crates/a/missing.json", &get), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_a_runfile_under_the_test_srcdir() {
        let dir = temp("test-srcdir");
        let target = file(&dir, "_main/crates/a/data.json");
        let get = env(&[("TEST_SRCDIR", dir.to_str().unwrap())]);
        assert_eq!(resolve_with("_main/crates/a/data.json", &get), Some(target));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_a_runfile_through_the_workspace_name() {
        let dir = temp("workspace");
        let under_workspace = file(&dir, "ws/crates/a/data.json");
        let under_main = file(&dir, "_main/crates/b/data.json");
        let get = env(&[("RUNFILES_DIR", dir.to_str().unwrap()), ("TEST_WORKSPACE", "ws")]);
        assert_eq!(
            resolve_with("_main/crates/a/data.json", &get),
            Some(under_workspace.clone()),
            "`_main` is the workspace of the build"
        );
        assert_eq!(
            resolve_with("ws/crates/b/data.json", &get),
            Some(under_main),
            "the workspace name is its directory in the runfiles tree"
        );
        assert_eq!(
            resolve_with("crates/a/data.json", &get),
            Some(under_workspace),
            "a runfile of the workspace needs no prefix"
        );
        assert_eq!(resolve_with("_main/crates/b/missing.json", &get), None);
        assert_eq!(
            resolve_with("crates/b/data.json", &get),
            None,
            "a runfile of the workspace is not under `_main`"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_a_runfile_from_the_manifest() {
        let dir = temp("manifest");
        let target = file(&dir, "bin/data.json");
        let agent = file(&dir, "bin/agent");
        let manifest = dir.join("MANIFEST");
        std::fs::write(
            &manifest,
            format!(
                "_main/crates/a/data.json {}\r\n_main/crates/a/empty.json \nws/tools/agent {}\nnoise\n",
                target.display(),
                agent.display()
            ),
        )
        .unwrap();
        let get = env(&[
            ("RUNFILES_MANIFEST_FILE", manifest.to_str().unwrap()),
            ("TEST_WORKSPACE", "ws"),
        ]);
        assert_eq!(resolve_with("_main/crates/a/data.json", &get), Some(target.clone()));
        assert_eq!(
            resolve_with("tools/agent", &get),
            Some(agent),
            "a runfile of the workspace needs no prefix"
        );
        assert_eq!(resolve_with("ws/crates/a/data.json", &get), Some(target));
        assert_eq!(resolve_with("ws/crates/a/empty.json", &get), None);
        assert_eq!(resolve_with("ws/crates/a/other.json", &get), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_an_escaped_manifest_line() {
        let dir = temp("manifest-escaped");
        let spaced = file(&dir, "space dir/agent");
        let backslash = file(&dir, "bin/agent");
        let manifest = dir.join("MANIFEST");
        std::fs::write(
            &manifest,
            format!(
                " ws/tools/with\\sspace {}\n ws/tools/back\\bslash {}\n",
                spaced.display(),
                backslash.display()
            ),
        )
        .unwrap();
        let get = env(&[
            ("RUNFILES_MANIFEST_FILE", manifest.to_str().unwrap()),
            ("TEST_WORKSPACE", "ws"),
        ]);
        assert_eq!(
            resolve_with("tools/with space", &get),
            Some(spaced),
            "`\\s` is a space in the rlocation and in the target"
        );
        assert_eq!(
            resolve_with("tools/back\\slash", &get),
            Some(backslash),
            "`\\b` is a backslash"
        );
        assert_eq!(resolve_with("tools/with", &get), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_a_runfile_of_the_main_workspace_with_or_without_its_prefix() {
        let dir = temp("workspace-main");
        let target = file(&dir, "_main/crates/a/data.json");
        let get = env(&[("RUNFILES_DIR", dir.to_str().unwrap()), ("TEST_WORKSPACE", "_main")]);
        assert_eq!(resolve_with("_main/crates/a/data.json", &get), Some(target));

        let agent = file(&dir, "_main/tools/agent");
        let manifest = dir.join("MANIFEST");
        std::fs::write(&manifest, format!("_main/tools/agent {}\n", agent.display())).unwrap();
        let get = env(&[
            ("RUNFILES_MANIFEST_FILE", manifest.to_str().unwrap()),
            ("TEST_WORKSPACE", "_main"),
        ]);
        assert_eq!(
            resolve_with("tools/agent", &get),
            Some(agent),
            "`_main` is the workspace, so its runfiles need no prefix"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_a_missing_runfile_as_none() {
        let dir = temp("missing");
        let get = env(&[("RUNFILES_DIR", dir.join("absent").to_str().unwrap())]);
        assert_eq!(resolve_with("_main/data.json", &get), None);
        assert_eq!(resolve_with("/", &get), None);
        assert_eq!(resolve_with("missing", env(&[])), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_a_directory_under_the_workspace() {
        let dir = temp("normalize");
        let root = dir.join("runfiles");
        let member = root.join("ws/crates/a");
        std::fs::create_dir_all(&member).unwrap();
        let root_text = root.to_str().unwrap();
        let get = env(&[("RUNFILES_DIR", root_text), ("TEST_WORKSPACE", "ws")]);
        assert_eq!(normalize_working_dir_with(&member, &get), PathBuf::from("crates/a"));
        assert_eq!(normalize_working_dir_with(&root.join("ws"), &get), PathBuf::from("."));
        assert_eq!(normalize_working_dir_with(&dir.join("other"), &get), dir.join("other"));

        let srcdir = env(&[("TEST_SRCDIR", root_text), ("TEST_WORKSPACE", "ws")]);
        assert_eq!(normalize_working_dir_with(&member, &srcdir), PathBuf::from("crates/a"));

        let absent = env(&[
            ("RUNFILES_DIR", dir.join("absent").to_str().unwrap()),
            ("TEST_WORKSPACE", "ws"),
        ]);
        assert_eq!(normalize_working_dir_with(&member, &absent), member);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_a_directory_outside_a_workspace_as_it_is() {
        let dir = temp("normalize-nothing");
        let get = env(&[("RUNFILES_DIR", dir.to_str().unwrap())]);
        assert_eq!(normalize_working_dir_with(&dir, &get), dir);
        let get = env(&[("TEST_WORKSPACE", "ws")]);
        assert_eq!(normalize_working_dir_with(&dir, &get), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn normalizes_a_directory_through_a_symlink() {
        let dir = temp("normalize-symlink");
        let root = dir.join("runfiles");
        std::fs::create_dir_all(root.join("ws/crates/a")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let get = env(&[("RUNFILES_DIR", root.to_str().unwrap()), ("TEST_WORKSPACE", "ws")]);
        assert_eq!(
            normalize_working_dir_with(&link.join("ws/crates/a"), &get),
            PathBuf::from("crates/a")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
