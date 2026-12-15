// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! The owners of the files the tests live in, from the repository's `CODEOWNERS`,
//! reported as the `test.codeowners` tag.

use dd_test_core::warn;
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

/// Where repositories keep the file, in the order both GitHub and GitLab look for it.
const CANDIDATES: [&str; 4] = [
    ".github/CODEOWNERS",
    "CODEOWNERS",
    "docs/CODEOWNERS",
    ".gitlab/CODEOWNERS",
];
/// A larger file is not a list of owners, so it is not read.
const MAX_FILE_LEN: u64 = 3 * 1024 * 1024;
/// The intake drops a `test.codeowners` value longer than this, in UTF-16 code units.
const MAX_TAG_LEN: usize = 5_000;

/// The owners of the paths of one repository.
#[derive(Debug)]
pub struct Codeowners {
    /// In declaration order, the unnamed default section first.
    sections: Vec<Section>,
}

#[derive(Debug, Default)]
struct Section {
    rules: Vec<Rule>,
    /// The paths the section does not apply to, from its `!pattern` lines.
    exclusions: Vec<Pattern>,
}

#[derive(Debug)]
struct Rule {
    pattern: Pattern,
    /// Empty for a rule that lists no owners, which clears the match of the rules before it.
    owners: Arc<[String]>,
}

/// A path glob, with the escapes of its source kept apart from its wildcards.
#[derive(Debug, PartialEq, Eq)]
struct Pattern {
    segments: Vec<Segment>,
    /// Matches from the root of the repository only.
    anchored: bool,
    /// Ends in `/`, so it matches the paths inside the directory it names.
    directory: bool,
    /// Names a directory without a wildcard, so it also matches the paths inside it.
    descendants: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Segment {
    /// `**`, matching any number of segments.
    Deep,
    Parts(Vec<Part>),
}

#[derive(Debug, PartialEq, Eq)]
enum Part {
    Literal(char),
    Star,
    Single,
    Class { negated: bool, items: Vec<ClassItem> },
}

#[derive(Debug, PartialEq, Eq)]
enum ClassItem {
    Char(char),
    Range(char, char),
}

impl Codeowners {
    /// Reads the file the repository keeps its owners in, when it has one.
    pub fn discover(repo_root: &Path) -> Option<Codeowners> {
        for candidate in CANDIDATES {
            let Ok(file) = std::fs::File::open(repo_root.join(candidate)) else {
                continue;
            };
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            if metadata.len() > MAX_FILE_LEN {
                warn!("ignoring {candidate}: the file is larger than {MAX_FILE_LEN} bytes");
                continue;
            }
            let mut content = String::new();
            if let Err(error) = file.take(MAX_FILE_LEN + 1).read_to_string(&mut content) {
                warn!("could not read {candidate}: {error}");
                continue;
            }
            if content.len() as u64 > MAX_FILE_LEN {
                warn!("ignoring {candidate}: the file is larger than {MAX_FILE_LEN} bytes");
                continue;
            }
            return Some(Codeowners::parse(&content));
        }
        None
    }

    /// Parses the contents of a `CODEOWNERS` file, in the GitHub syntax and the
    /// sections of the GitLab one.
    pub fn parse(content: &str) -> Codeowners {
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut sections = vec![Section::default()];
        let mut indices: BTreeMap<String, usize> = BTreeMap::new();
        let mut active = 0;
        let mut defaults: Arc<[String]> = Arc::new([]);
        for line in content.lines() {
            // A trailing space belongs to the pattern when it is escaped.
            let line = line.trim_start_matches(|c: char| c.is_ascii_whitespace());
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((name, rest)) = section_header(line) {
                let key = name.to_lowercase();
                active = match indices.get(&key) {
                    Some(&index) => index,
                    None => {
                        sections.push(Section::default());
                        indices.insert(key, sections.len() - 1);
                        sections.len() - 1
                    }
                };
                defaults = parse_owners(rest).into();
                continue;
            }
            let Some((pattern, excluded, listed)) = parse_rule(line) else {
                continue;
            };
            if excluded {
                sections[active].exclusions.push(pattern);
            } else {
                let owners = if listed.is_empty() {
                    Arc::clone(&defaults)
                } else {
                    listed.into()
                };
                sections[active].rules.push(Rule { pattern, owners });
            }
        }
        Codeowners { sections }
    }

    /// The owners of `path`, from the last rule of each section that applies to it.
    pub fn owners(&self, path: &str) -> Vec<&str> {
        let replaced;
        let path = if path.contains('\\') {
            replaced = path.replace('\\', "/");
            replaced.as_str()
        } else {
            path
        };
        let Some(path) = normalize(path) else { return Vec::new() };
        let mut owners: Vec<&str> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for section in &self.sections {
            if section.exclusions.iter().any(|pattern| pattern.matches(&path)) {
                continue;
            }
            let rule = section.rules.iter().rev().find(|rule| rule.pattern.matches(&path));
            for owner in rule.into_iter().flat_map(|rule| rule.owners.iter().map(String::as_str)) {
                if seen.insert(owner) {
                    owners.push(owner);
                }
            }
        }
        owners
    }

    /// The `test.codeowners` tag of `path`, when it has owners.
    pub fn owners_tag(&self, path: &str) -> Option<String> {
        format_codeowners_tag(&self.owners(path))
    }
}

/// The `test.codeowners` tag of a list of owners: a JSON array of their names, cut
/// to the size the intake accepts.
fn format_codeowners_tag(owners: &[&str]) -> Option<String> {
    let mut body = String::new();
    // The brackets count too, in UTF-16 code units, as the intake measures them.
    let mut length = 2;
    for owner in owners {
        let encoded = serde_json::to_string(owner).ok()?;
        let separator = usize::from(!body.is_empty());
        let units = separator + encoded.encode_utf16().count();
        if length + units > MAX_TAG_LEN {
            break;
        }
        if separator == 1 {
            body.push(',');
        }
        body.push_str(&encoded);
        length += units;
    }
    (!body.is_empty()).then(|| format!("[{body}]"))
}

/// The name and the default owners of a GitLab section header, when the line is one.
fn section_header(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('^').unwrap_or(line);
    let rest = rest.strip_prefix('[')?;
    let close = rest.find(']')?;
    let name = rest[..close].trim();
    if name.is_empty() {
        return None;
    }
    let mut rest = &rest[close + 1..];
    // `[Section][2]` also asks for approvals, which this reports nothing about.
    if let Some(counted) = rest.strip_prefix('[') {
        let close = counted.find(']')?;
        let count = &counted[..close];
        if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        rest = &counted[close + 1..];
    }
    let followed = rest.chars().next();
    let separates = followed.is_none_or(|c| c.is_ascii_whitespace() || c == '#');
    separates.then_some((name, rest))
}

/// The pattern of a rule line, whether it excludes paths from its section, and the owners it lists.
fn parse_rule(line: &str) -> Option<(Pattern, bool, Vec<String>)> {
    let mut raw: Vec<(char, bool)> = Vec::new();
    let mut rest = "";
    let mut chars = line.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '\\' => {
                if let Some((_, escaped)) = chars.next() {
                    raw.push((escaped, true));
                }
            }
            ' ' | '\t' | '#' => {
                rest = &line[index..];
                break;
            }
            _ => raw.push((c, false)),
        }
    }
    let excluded = matches!(raw.first(), Some(&('!', false)));
    let raw = if excluded { &raw[1..] } else { &raw[..] };
    Some((parse_pattern(raw)?, excluded, parse_owners(rest)))
}

fn parse_owners(rest: &str) -> Vec<String> {
    let rest = rest.split('#').next().unwrap_or_default();
    rest.split_ascii_whitespace().map(str::to_string).collect()
}

fn parse_pattern(raw: &[(char, bool)]) -> Option<Pattern> {
    let mut token = raw;
    let root = matches!(token.first(), Some(&('/', false)));
    if root {
        token = &token[1..];
    }
    let directory = matches!(token.last(), Some(&('/', false)));
    if directory {
        token = &token[..token.len() - 1];
    }
    let anchored = root || token.iter().any(|&(c, escaped)| c == '/' && !escaped);
    let mut segments: Vec<Segment> = Vec::new();
    let mut current: Vec<(char, bool)> = Vec::new();
    for &(c, escaped) in token {
        if c == '/' && !escaped {
            segments.extend(segment(&current));
            current.clear();
        } else {
            current.push((c, escaped));
        }
    }
    segments.extend(segment(&current));
    if segments.is_empty() {
        return None;
    }
    let descendants = matches!(segments.last(), Some(Segment::Parts(parts)) if is_literal(parts));
    Some(Pattern {
        segments,
        anchored,
        directory,
        descendants,
    })
}

fn segment(raw: &[(char, bool)]) -> Option<Segment> {
    if raw.is_empty() {
        return None;
    }
    if raw.len() == 2 && raw.iter().all(|&(c, escaped)| c == '*' && !escaped) {
        return Some(Segment::Deep);
    }
    Some(Segment::Parts(parse_parts(raw)))
}

fn is_literal(parts: &[Part]) -> bool {
    parts.iter().all(|part| matches!(part, Part::Literal(_)))
}

fn parse_parts(raw: &[(char, bool)]) -> Vec<Part> {
    let mut parts = Vec::new();
    // Past the last `]` no `[` can open a class, so they are all literals.
    let closes = raw.iter().rposition(|&(c, escaped)| c == ']' && !escaped);
    let mut index = 0;
    while index < raw.len() {
        let (c, escaped) = raw[index];
        if escaped {
            parts.push(Part::Literal(c));
            index += 1;
        } else if c == '*' {
            parts.push(Part::Star);
            index += 1;
        } else if c == '?' {
            parts.push(Part::Single);
            index += 1;
        } else if c == '[' && closes.is_some_and(|closes| closes > index) {
            match parse_class(&raw[index + 1..]) {
                Some((class, consumed)) => {
                    parts.push(class);
                    index += 1 + consumed;
                }
                None => {
                    parts.push(Part::Literal('['));
                    index += 1;
                }
            }
        } else {
            parts.push(Part::Literal(c));
            index += 1;
        }
    }
    parts
}

/// The character class that follows a `[`, and how many characters it consumed,
/// including its `]`. Without a `]` there is no class.
fn parse_class(raw: &[(char, bool)]) -> Option<(Part, usize)> {
    let mut index = 0;
    let negated = matches!(raw.first(), Some(&('!', false)) | Some(&('^', false)));
    if negated {
        index += 1;
    }
    let start = index;
    let mut items = Vec::new();
    while index < raw.len() {
        let (c, escaped) = raw[index];
        if !escaped && c == ']' {
            if index == start {
                return None;
            }
            return Some((Part::Class { negated, items }, index + 1));
        }
        let ranged =
            !escaped && index + 2 < raw.len() && raw[index + 1] == ('-', false) && raw[index + 2] != (']', false);
        if ranged {
            items.push(ClassItem::Range(c, raw[index + 2].0));
            index += 3;
        } else {
            items.push(ClassItem::Char(c));
            index += 1;
        }
    }
    None
}

/// The segments of a path, or `None` when it names no file of the repository.
fn normalize(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() {
        return None;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return None,
            other => segments.push(other),
        }
    }
    (!segments.is_empty()).then_some(segments)
}

impl Pattern {
    fn matches(&self, path: &[&str]) -> bool {
        // A trailing `**` takes whatever the pattern leaves, but at least one segment.
        let deep = matches!(self.segments.last(), Some(Segment::Deep));
        let segments = if deep {
            &self.segments[..self.segments.len() - 1]
        } else {
            &self.segments[..]
        };
        let starts = if self.anchored { 0..1 } else { 0..path.len() };
        for start in starts {
            for (consumed, reachable) in reachable(segments, &path[start..]).into_iter().enumerate() {
                if !reachable {
                    continue;
                }
                let end = start + consumed;
                let inside = path.len() - end;
                // A trailing `/` needs a path inside the directory, so `a/**/` needs a
                // segment under the one `**` takes, and does not match `a/file.rs`.
                let matched = if deep {
                    inside > usize::from(self.directory)
                } else if inside == 0 {
                    !self.directory
                } else {
                    self.directory || self.descendants
                };
                if matched {
                    return true;
                }
            }
        }
        false
    }
}

/// The numbers of segments `segments` can match, as one flag per count, from the
/// start of `path`. Checks every pair of a segment and a path index once, so no
/// number of `**` makes it backtrack.
fn reachable(segments: &[Segment], path: &[&str]) -> Vec<bool> {
    let mut reachable = vec![false; path.len() + 1];
    reachable[0] = true;
    for segment in segments {
        let mut next = vec![false; path.len() + 1];
        match segment {
            Segment::Deep => {
                if let Some(first) = reachable.iter().position(|&matched| matched) {
                    next[first..].fill(true);
                }
            }
            Segment::Parts(parts) => {
                for (consumed, &matched) in reachable.iter().enumerate() {
                    if matched && consumed < path.len() && parts_match(parts, path[consumed]) {
                        next[consumed + 1] = true;
                    }
                }
            }
        }
        if !next.iter().any(|&matched| matched) {
            return next;
        }
        reachable = next;
    }
    reachable
}

fn parts_match(parts: &[Part], segment: &str) -> bool {
    let text: Vec<char> = segment.chars().collect();
    let mut index = 0;
    let mut part = 0;
    let mut star = None;
    let mut resume = 0;
    while index < text.len() {
        match parts.get(part) {
            Some(Part::Star) => {
                star = Some(part);
                resume = index;
                part += 1;
            }
            Some(other) if part_matches(other, text[index]) => {
                index += 1;
                part += 1;
            }
            _ => match star {
                Some(starred) => {
                    resume += 1;
                    index = resume;
                    part = starred + 1;
                }
                None => return false,
            },
        }
    }
    parts[part..].iter().all(|part| *part == Part::Star)
}

fn part_matches(part: &Part, c: char) -> bool {
    match part {
        Part::Literal(literal) => *literal == c,
        Part::Single => true,
        Part::Class { negated, items } => {
            let listed = items.iter().any(|item| match item {
                ClassItem::Char(item) => *item == c,
                ClassItem::Range(start, end) => (*start..=*end).contains(&c),
            });
            listed != *negated
        }
        Part::Star => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::new_id;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dd-test-codeowners-{name}-{:x}", new_id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn owners_of(content: &str, path: &str) -> Vec<String> {
        Codeowners::parse(content)
            .owners(path)
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    fn matches(content: &str, path: &str) -> bool {
        !owners_of(content, path).is_empty()
    }

    #[test]
    fn finds_the_first_candidate_in_order() {
        let dir = temp_dir("discovery");
        assert!(Codeowners::discover(&dir).is_none());
        for (candidate, owner) in [
            (".github/CODEOWNERS", "@github"),
            ("CODEOWNERS", "@root"),
            ("docs/CODEOWNERS", "@docs"),
            (".gitlab/CODEOWNERS", "@gitlab"),
        ] {
            let path = dir.join(candidate);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("* {owner}")).unwrap();
        }
        let found = |dir: &Path| Codeowners::discover(dir).unwrap().owners("a").join(" ");
        assert_eq!(found(&dir), "@github");
        std::fs::remove_file(dir.join(".github/CODEOWNERS")).unwrap();
        assert_eq!(found(&dir), "@root");
        std::fs::remove_file(dir.join("CODEOWNERS")).unwrap();
        assert_eq!(found(&dir), "@docs");
        std::fs::remove_file(dir.join("docs/CODEOWNERS")).unwrap();
        assert_eq!(found(&dir), "@gitlab");
        std::fs::remove_file(dir.join(".gitlab/CODEOWNERS")).unwrap();
        assert!(Codeowners::discover(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_a_directory_and_a_file_that_is_too_large() {
        let dir = temp_dir("skipped");
        std::fs::create_dir_all(dir.join(".github/CODEOWNERS")).unwrap();
        std::fs::File::create(dir.join("CODEOWNERS"))
            .unwrap()
            .set_len(MAX_FILE_LEN + 1)
            .unwrap();
        assert!(
            Codeowners::discover(&dir).is_none(),
            "neither candidate is a file to read"
        );

        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/CODEOWNERS"), "* @docs").unwrap();
        assert_eq!(Codeowners::discover(&dir).unwrap().owners("a").join(" "), "@docs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_syntax_of_a_file() {
        let content = "\u{feff}# A comment, and the blank lines around it\r\n\
                       \r\n\
                       *.rs @rs # an inline comment\r\n\
                       docs\\ with\\ spaces/ @docs\r\n\
                       \\#temporary @temporary\r\n\
                       \\*\\?\\[\\] @escaped";
        assert_eq!(owners_of(content, "src/a.rs"), ["@rs"]);
        assert_eq!(owners_of(content, "docs with spaces/a.md"), ["@docs"]);
        assert_eq!(owners_of(content, "#temporary"), ["@temporary"]);
        assert_eq!(owners_of(content, "*?[]"), ["@escaped"]);
        assert!(owners_of(content, "src/a.txt").is_empty());
    }

    #[test]
    fn matches_the_last_rule_that_applies() {
        let content = "*.rs @everywhere\nsrc/a.rs @a\nsrc/a.rs @a @b\n";
        assert_eq!(owners_of(content, "src/a.rs"), ["@a", "@b"]);
        assert_eq!(owners_of(content, "src/b.rs"), ["@everywhere"]);
    }

    #[test]
    fn a_rule_without_owners_clears_the_rules_before_it() {
        let content = "src/a.rs @a\nsrc/a.rs\n";
        let codeowners = Codeowners::parse(content);
        assert!(codeowners.owners("src/a.rs").is_empty());
        assert_eq!(codeowners.owners_tag("src/a.rs"), None);
    }

    #[test]
    fn matches_wildcards_within_a_segment() {
        let any = "* @all";
        assert!(matches(any, "a"));
        assert!(matches(any, "src/a/b.rs"));
        let one = "?c.rs @one";
        assert!(matches(one, "ac.rs"));
        assert!(matches(one, "src/ac.rs"));
        assert!(!matches(one, "abc.rs"));
        let suffixed = "*.rs @suffixed";
        assert!(matches(suffixed, "a/b/c.rs"));
        assert!(!matches(suffixed, "a/b/c.txt"));
    }

    #[test]
    fn an_ownerless_rule_keeps_an_escaped_trailing_space() {
        let codeowners = Codeowners::parse("foo @plain\nfoo\\ \n");
        assert_eq!(codeowners.owners("foo"), ["@plain"], "the rule names `foo `, not `foo`");
        assert!(codeowners.owners("foo ").is_empty());
    }

    #[test]
    fn matches_deep_wildcards_across_segments() {
        let leading = "**/x @x";
        assert!(matches(leading, "x"));
        assert!(matches(leading, "a/x"));
        assert!(matches(leading, "a/b/x"));
        let middle = "a/**/b @b";
        assert!(matches(middle, "a/b"));
        assert!(matches(middle, "a/x/b"));
        assert!(matches(middle, "a/x/y/b"));
        assert!(!matches(middle, "a/x"));
        let trailing = "a/** @a";
        assert!(matches(trailing, "a/b"));
        assert!(matches(trailing, "a/b/c"));
        assert!(
            !matches(trailing, "a"),
            "a trailing ** needs a segment under the directory"
        );
        let directory = "a/**/ @a";
        assert!(matches(directory, "a/sub/file.rs"));
        assert!(
            !matches(directory, "a/file.rs"),
            "a trailing **/ needs a segment under the one it takes"
        );
    }

    #[test]
    fn anchors_a_pattern_that_names_a_directory() {
        assert!(matches("/src/x @x", "src/x"));
        assert!(!matches("/src/x @x", "docs/src/x"));
        assert!(matches("src/x @x", "src/x"));
        assert!(!matches("src/x @x", "docs/src/x"));
        assert!(
            matches("x @x", "docs/x"),
            "a pattern with no slash matches at any depth"
        );
    }

    #[test]
    fn a_directory_pattern_matches_the_paths_inside_it() {
        assert!(matches("docs/ @docs", "docs/a.md"));
        assert!(matches("docs/ @docs", "docs/a/b.md"));
        assert!(
            !matches("docs/ @docs", "docs"),
            "a trailing / needs a path inside the directory"
        );
        assert!(matches("docs @docs", "docs"));
        assert!(matches("docs @docs", "docs/a.md"));
        assert!(matches("/src/foo @foo", "src/foo"));
        assert!(matches("/src/foo @foo", "src/foo/bar.rs"));
        assert!(!matches("/src/foo @foo", "other/src/foo"));
    }

    #[test]
    fn a_wildcard_matches_one_segment_unless_it_is_deep() {
        assert!(matches("src/* @src", "src/a.rs"));
        assert!(
            !matches("src/* @src", "src/sub/b.rs"),
            "a /* matches direct children only"
        );
    }

    #[test]
    fn matches_character_classes() {
        assert!(matches("[a-z]*.rs @lower", "a.rs"));
        assert!(!matches("[a-z]*.rs @lower", "A.rs"));
        assert!(matches("[!a-z]*.rs @upper", "A.rs"));
        assert!(!matches("[!a-z]*.rs @upper", "a.rs"));
        assert!(matches("[^a-z]*.rs @upper", "A.rs"));
        assert!(matches("[abc]x @abc", "bx"));
        assert!(!matches("[abc]x @abc", "dx"));
        assert!(matches("[a-c]x @range", "bx"));
        assert!(matches("[abc @unclosed", "[abc"), "an unclosed [ is a literal");
    }

    #[test]
    fn normalizes_the_path_before_matching() {
        let content = "src/a.rs @a\ndocs @docs";
        for path in ["src/a.rs", "/src/a.rs", "./src/a.rs", "src//a.rs", "src/./a.rs"] {
            assert_eq!(owners_of(content, path), ["@a"], "{path}");
        }
        assert_eq!(owners_of(content, "src\\a.rs"), ["@a"]);
        assert_eq!(owners_of("docs/* @docs", "docs\\a.md"), ["@docs"]);
        for path in ["", "/", "..", "src/../a.rs", "C:/src/a.rs", "c:"].iter() {
            assert!(owners_of(content, path).is_empty(), "{path}");
        }
    }

    #[test]
    fn adds_the_owners_of_every_section_in_order() {
        let content = "[Backend]\nsrc/*.rs @backend\n\n[Frontend]\n*.ts @frontend\n";
        assert_eq!(owners_of(content, "src/a.rs"), ["@backend"]);
        assert_eq!(owners_of(content, "a.ts"), ["@frontend"]);
    }

    #[test]
    fn reads_the_optional_and_counted_section_headers() {
        let content = "^[Docs]\ndocs/* @docs\n\n[Backend][2]\nsrc/*.rs @backend\n";
        assert_eq!(owners_of(content, "docs/a.md"), ["@docs"]);
        assert_eq!(owners_of(content, "src/a.rs"), ["@backend"]);
    }

    #[test]
    fn a_section_gives_its_rules_the_owners_it_declares() {
        let content = "[Backend] @team\nsrc/*\n";
        assert_eq!(owners_of(content, "src/a.rs"), ["@team"]);
        let content = "[Backend]\nsrc/*\n";
        assert!(
            owners_of(content, "src/a.rs").is_empty(),
            "a section may declare no owners"
        );
    }

    #[test]
    fn merges_the_sections_that_differ_in_case() {
        let content = "[One]\n* @one\n\n[Two]\n* @two\n\n[ONE]\ndocs/* @docs\n";
        assert_eq!(
            owners_of(content, "docs/a.md"),
            ["@docs", "@two"],
            "the section keeps the place it was first declared in"
        );
        assert_eq!(owners_of(content, "a.md"), ["@one", "@two"]);
    }

    #[test]
    fn a_reopened_section_replaces_its_default_owners() {
        let content = "[Backend] @first\nsrc/*\n[Backend] @second\nsrc/*\n";
        assert_eq!(owners_of(content, "src/a.rs"), ["@second"]);
        let content = "[Backend]\nsrc/*\n[Backend] @second\nsrc/*\n";
        assert_eq!(
            owners_of(content, "src/a.rs"),
            ["@second"],
            "rules of one section still apply"
        );
    }

    #[test]
    fn an_exclusion_takes_the_path_out_of_its_section() {
        let content = "[Backend]\nsrc/* @backend\n!src/secret.rs\n";
        assert_eq!(owners_of(content, "src/a.rs"), ["@backend"]);
        assert!(owners_of(content, "src/secret.rs").is_empty());
    }

    #[test]
    fn lists_each_owner_once() {
        let content = "* @shared\n\n[Frontend]\n*.ts @frontend @shared\n";
        assert_eq!(owners_of(content, "a.ts"), ["@shared", "@frontend"]);
    }

    #[test]
    fn a_bracketed_glob_is_not_a_section() {
        let content = "[a-z]*.rs @letters\n[abc]/foo.rs @abc\n";
        assert_eq!(owners_of(content, "a.rs"), ["@letters"]);
        assert_eq!(owners_of(content, "b/foo.rs"), ["@abc"]);

        let content = "[a-z]*.rs @letters\n[abc]/foo.rs\n";
        assert!(
            owners_of(content, "b/foo.rs").is_empty(),
            "the first line is a rule, so it opens no section whose owners the second one keeps"
        );
    }

    #[test]
    fn serializes_the_owners_as_json() {
        assert_eq!(format_codeowners_tag(&[]), None);
        let owners = ["@a\"b", "@c\\d"];
        assert_eq!(
            format_codeowners_tag(&owners),
            Some(serde_json::to_string(&owners).unwrap())
        );
        assert_eq!(format_codeowners_tag(&["@team"]), Some("[\"@team\"]".to_string()));
    }

    #[test]
    fn drops_the_owners_that_do_not_fit() {
        let long = "a".repeat(4_996);
        let tag = format_codeowners_tag(&[long.as_str()]).unwrap();
        assert_eq!(tag.encode_utf16().count(), 5_000, "the boundary itself fits");
        let dropped = format_codeowners_tag(&[long.as_str(), "@b"]).unwrap();
        assert_eq!(
            dropped,
            format!("[\"{long}\"]"),
            "the trailing owners go before the JSON is cut"
        );
        assert_eq!(format_codeowners_tag(&["a".repeat(4_997).as_str()]), None);
        assert_eq!(format_codeowners_tag(&["a".repeat(5_000).as_str()]), None);
    }

    #[test]
    fn counts_the_surrogate_pairs_of_an_owner() {
        let fits = "😀".repeat(2_498);
        let tag = format_codeowners_tag(&[fits.as_str()]).unwrap();
        assert_eq!(tag.encode_utf16().count(), 5_000);
        assert!(tag.len() > 5_000, "the characters take two code units and four bytes");
        assert_eq!(format_codeowners_tag(&["😀".repeat(2_499).as_str()]), None);
        assert_eq!(
            format_codeowners_tag(&["😀".repeat(2_498).as_str(), "@b"]),
            Some(format!("[\"{fits}\"]"))
        );
    }

    #[test]
    fn keeps_every_owner_that_fits_and_no_more() {
        let owners: Vec<String> = (0..400).map(|index| format!("@team-{index:04}")).collect();
        let borrowed: Vec<&str> = owners.iter().map(String::as_str).collect();
        let tag = format_codeowners_tag(&borrowed).unwrap();
        assert!(tag.encode_utf16().count() <= MAX_TAG_LEN);
        let kept: Vec<String> = serde_json::from_str(&tag).unwrap();
        assert!(
            kept.len() > 100 && kept.len() < owners.len(),
            "{} of {} owners fit",
            kept.len(),
            owners.len()
        );
        assert_eq!(kept.as_slice(), &owners[..kept.len()]);
        let next = format!(
            "{},{}]",
            &tag[..tag.len() - 1],
            serde_json::to_string(&owners[kept.len()]).unwrap()
        );
        assert!(
            next.encode_utf16().count() > MAX_TAG_LEN,
            "the tag stops at the last owner that fits"
        );
    }
}
