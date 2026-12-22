use crate::{
    models::{InputConfig, OutputConfig, ProcessedFile, ProcessingConfig},
    pipeline::ProcessingContext,
    repository::FileSystem,
};
use anyhow::{anyhow, Result};
use content_inspector::{inspect, ContentType};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use path_slash::PathBufExt;
use rayon::prelude::*;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchStatus {
    None,
    Ignore,
    Whitelist,
}

/// Split off a Windows verbatim device prefix (`\\?\C:`, `\\?\UNC\server\share`, `\\.\...`)
/// so its `?` is not misinterpreted as a single-character glob wildcard.
fn strip_windows_verbatim_prefix(path: &str, is_windows: bool) -> (&str, &str) {
    if !is_windows {
        return ("", path);
    }
    let is_sep = |b: u8| b == b'\\' || b == b'/';
    let bytes = path.as_bytes();
    if bytes.len() >= 4
        && is_sep(bytes[0])
        && is_sep(bytes[1])
        && (bytes[2] == b'?' || bytes[2] == b'.')
        && is_sep(bytes[3])
    {
        let rest = &path[4..];
        if rest.len() >= 4
            && rest[..3].eq_ignore_ascii_case("UNC")
            && is_sep(rest.as_bytes()[3])
        {
            let after_unc = &rest[4..];
            let mut seps = 0usize;
            let mut end = after_unc.len();
            for (idx, b) in after_unc.bytes().enumerate() {
                if is_sep(b) {
                    seps += 1;
                    if seps == 2 {
                        end = idx;
                        break;
                    }
                }
            }
            let prefix_len = 4 + 4 + end;
            return (&path[..prefix_len], &path[prefix_len..]);
        }
        if rest.len() >= 2
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
        {
            let prefix_len = 4 + 2;
            return (&path[..prefix_len], &path[prefix_len..]);
        }
        return (&path[..4], rest);
    }
    ("", path)
}

/// Returns `true` if `path` contains glob metacharacters (`*`, `?`, `[`, or brace alternation `{...,...}`).
pub fn is_glob_pattern(path: &str) -> bool {
    is_glob_pattern_with_platform(path, cfg!(windows))
}

pub(crate) fn is_glob_pattern_with_platform(path: &str, is_windows: bool) -> bool {
    let (_, tail) = strip_windows_verbatim_prefix(path, is_windows);
    let mut escaped = false;
    let mut brace_depth = 0usize;

    for ch in tail.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !is_windows {
            escaped = true;
            continue;
        }
        match ch {
            '*' | '?' | '[' => return true,
            '{' => brace_depth += 1,
            '}' if brace_depth > 0 => brace_depth -= 1,
            ',' if brace_depth > 0 => return true,
            _ => {}
        }
    }
    false
}

/// Returns `true` if `s` contains an unescaped brace alternation (`{...,...}`) outside `[...]`.
fn has_brace_pattern(s: &str, is_windows: bool) -> bool {
    let mut escaped = false;
    let mut in_class = false;
    let mut class_len = 0usize;
    let mut brace_depth = 0usize;

    for ch in s.chars() {
        if escaped {
            escaped = false;
            if in_class {
                class_len += 1;
            }
            continue;
        }
        if ch == '\\' && !is_windows {
            escaped = true;
            continue;
        }
        if in_class {
            if ch == ']' && class_len > 0 {
                in_class = false;
            } else if class_len == 0 && (ch == '!' || ch == '^') {
                // Negation marker doesn't count as the first character of the class.
            } else {
                class_len += 1;
            }
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                class_len = 0;
            }
            '{' => brace_depth += 1,
            '}' if brace_depth > 0 => brace_depth -= 1,
            ',' if brace_depth > 0 => return true,
            _ => {}
        }
    }
    false
}

fn segment_has_glob(seg: &str, has_brace: bool, is_windows: bool) -> bool {
    let mut escaped = false;
    for ch in seg.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !is_windows {
            escaped = true;
            continue;
        }
        if matches!(ch, '*' | '?' | '[') || (has_brace && ch == '{') {
            return true;
        }
    }
    false
}

/// Escape unescaped trailing ASCII spaces so gitignore parsing does not strip them.
fn escape_trailing_spaces(pattern: &mut String) {
    let trailing = pattern.bytes().rev().take_while(|&b| b == b' ').count();
    if trailing == 0 {
        return;
    }
    let first_space = pattern.len() - trailing;
    let backslashes = pattern.as_bytes()[..first_space]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    let first_is_escaped = backslashes % 2 == 1;
    let mut suffix = String::with_capacity(trailing * 2);
    for idx in 0..trailing {
        if idx == 0 && first_is_escaped {
            suffix.push(' ');
        } else {
            suffix.push_str("\\ ");
        }
    }
    pattern.truncate(first_space);
    pattern.push_str(&suffix);
}

fn finalize_rel_pattern(segments: &[&str], is_dir_only: bool) -> String {
    let mut rel_pattern = segments.join("/");

    // Escape leading '!' or '#' so gitignore does not interpret them as negation or comments.
    if rel_pattern.starts_with('!') || rel_pattern.starts_with('#') {
        rel_pattern.insert(0, '\\');
    }

    escape_trailing_spaces(&mut rel_pattern);

    // Anchor single-segment patterns to `walk_root` so e.g. `*.txt` matches only direct children.
    if !rel_pattern.contains('/') && !rel_pattern.is_empty() {
        rel_pattern.insert(0, '/');
    }

    if is_dir_only && !rel_pattern.is_empty() && !rel_pattern.ends_with('/') {
        rel_pattern.push('/');
    }

    rel_pattern
}

/// A parsed input glob split into a concrete directory to walk and a
/// gitignore-style pattern anchored relative to that directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGlob {
    pub walk_root: PathBuf,
    pub pattern: String,
    pub is_dir_only: bool,
}

/// Parse a raw input glob into its concrete walk root and gitignore-style relative pattern.
///
/// Semantics:
/// - Leading concrete directory segments become `walk_root` (e.g. `src/gen/*.cpp` -> `src/gen`, `/*.cpp`).
/// - Single-segment patterns without `/` are anchored to `walk_root` (e.g. `*.txt` -> `/*.txt`)
///   so they match only direct children; recursive matching uses `**`.
/// - Patterns ending with `/` set `is_dir_only = true` to match directories and their descendants.
/// - Multi-segment recursive globs like `**/*_test.cpp`, `**/gen/*.cpp`, and `**/gen/**/*.cpp`
///   are preserved directly for `ignore::gitignore::Gitignore` (`globset`).
pub fn parse_glob_pattern(raw_pattern: &str) -> ParsedGlob {
    parse_glob_pattern_with_platform(raw_pattern, cfg!(windows))
}

pub(crate) fn parse_glob_pattern_with_platform(
    raw_pattern: &str,
    is_windows: bool,
) -> ParsedGlob {
    let (verbatim_prefix, rest_raw) = strip_windows_verbatim_prefix(raw_pattern, is_windows);

    // Handle Windows drive-relative prefixes like `C:src\*.cpp` or `C:*.cpp`.
    let (drive_rel_prefix, tail_raw) = if is_windows
        && verbatim_prefix.is_empty()
        && rest_raw.len() >= 2
        && rest_raw.as_bytes()[0].is_ascii_alphabetic()
        && rest_raw.as_bytes()[1] == b':'
        && !matches!(rest_raw.as_bytes().get(2), Some(b'\\') | Some(b'/'))
    {
        (&rest_raw[..2], &rest_raw[2..])
    } else {
        ("", rest_raw)
    };

    let normalized_tail = if is_windows {
        tail_raw.replace('\\', "/")
    } else {
        tail_raw.to_string()
    };

    let is_dir_only = normalized_tail.ends_with('/');
    let trimmed = normalized_tail.trim_end_matches('/');
    let is_root_abs =
        verbatim_prefix.is_empty() && drive_rel_prefix.is_empty() && trimmed.starts_with('/');
    let segments: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    };

    let has_brace = has_brace_pattern(&normalized_tail, is_windows);
    let first_wildcard_idx = segments
        .iter()
        .position(|seg| segment_has_glob(seg, has_brace, is_windows))
        .unwrap_or(segments.len());

    let prefix_segments = &segments[..first_wildcard_idx];
    let pattern_segments: Vec<&str> = segments[first_wildcard_idx..]
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();

    let walk_root = if !verbatim_prefix.is_empty() {
        let norm_prefix = verbatim_prefix.replace('/', "\\");
        let sub: Vec<&str> = prefix_segments
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect();
        if sub.is_empty() {
            PathBuf::from(format!("{norm_prefix}\\"))
        } else {
            PathBuf::from(format!("{norm_prefix}\\{}", sub.join("\\")))
        }
    } else if !drive_rel_prefix.is_empty() {
        let sub: Vec<&str> = prefix_segments
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect();
        if sub.is_empty() {
            PathBuf::from(drive_rel_prefix)
        } else {
            PathBuf::from(format!("{drive_rel_prefix}{}", sub.join("/")))
        }
    } else if prefix_segments.is_empty()
        || (prefix_segments.len() == 1 && prefix_segments[0].is_empty())
    {
        if is_root_abs && first_wildcard_idx > 0 {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        let joined = prefix_segments.join("/");
        let joined_trimmed = joined.trim_end_matches('/');
        if joined_trimmed.is_empty() {
            if is_root_abs {
                PathBuf::from("/")
            } else {
                PathBuf::from(".")
            }
        } else if is_windows && joined_trimmed.len() == 2 && joined_trimmed.ends_with(':') {
            PathBuf::from(format!("{joined_trimmed}/"))
        } else {
            PathBuf::from(joined_trimmed)
        }
    };

    let rel_pattern = finalize_rel_pattern(&pattern_segments, is_dir_only);

    ParsedGlob {
        walk_root,
        pattern: rel_pattern,
        is_dir_only,
    }
}

pub(crate) fn parse_glob_with_fs(
    raw_pattern: &str,
    fs: &dyn FileSystem,
    norm_cwd: &Path,
) -> (ParsedGlob, PathBuf) {
    let parsed = parse_glob_pattern(raw_pattern);
    let mut walk_root = resolve_walk_root(&parsed.walk_root, norm_cwd);

    // If leading pattern segments without `*` (e.g., Next.js `[id]` directories) actually
    // exist as directories on disk, advance `walk_root` into them instead of treating them as globs.
    let trimmed_pat = parsed.pattern.trim_start_matches('/').trim_end_matches('/');
    if trimmed_pat.is_empty() {
        return (parsed, walk_root);
    }

    let segs: Vec<&str> = trimmed_pat.split('/').collect();
    let mut idx = 0usize;
    while idx < segs.len() {
        let seg = segs[idx];
        if seg.is_empty() || seg == "**" || seg.contains('*') {
            break;
        }
        let literal_seg = if idx == 0 && (seg.starts_with("\\!") || seg.starts_with("\\#")) {
            &seg[1..]
        } else {
            seg
        };
        let candidate = walk_root.join(literal_seg);
        if fs.is_directory(&candidate) {
            walk_root = lexically_normalize(&candidate);
            idx += 1;
        } else {
            break;
        }
    }

    if idx == 0 {
        return (parsed, walk_root);
    }

    let rel_pattern = finalize_rel_pattern(&segs[idx..], parsed.is_dir_only);
    (
        ParsedGlob {
            walk_root: walk_root.clone(),
            pattern: rel_pattern,
            is_dir_only: parsed.is_dir_only,
        },
        walk_root,
    )
}

/// Normalize `.` and `..` path components lexically without hitting the filesystem.
pub(crate) fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {
                    // `/..` remains `/`
                }
                _ => out.push(comp.as_os_str()),
            },
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub(crate) fn resolve_walk_root(walk_root: &Path, current_dir: &Path) -> PathBuf {
    if walk_root.is_relative() {
        if cfg!(windows)
            && matches!(walk_root.components().next(), Some(Component::Prefix(_)))
        {
            return lexically_normalize(walk_root);
        }
        lexically_normalize(&current_dir.join(walk_root))
    } else {
        lexically_normalize(walk_root)
    }
}

fn find_enclosing_git_root(path: &Path, is_dir: bool, fs: &dyn FileSystem) -> Option<PathBuf> {
    let mut dir = if is_dir { Some(path) } else { path.parent() };
    while let Some(d) = dir {
        if d.as_os_str().is_empty() {
            break;
        }
        if fs.path_exists(&d.join(".git")) {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// Resolve `(pattern_root, gitignore_root)` for evaluating configured ignore patterns and `.gitignore` files.
///
/// Using the cwd or enclosing `.git` root (instead of a narrowed `walk_root` or file parent)
/// ensures repo-relative ignore patterns like `build/**` or `src/sub/` still apply when the
/// user passes a subdirectory/file path or a glob rooted inside that directory.
pub(crate) fn resolve_ignore_roots(
    path: &Path,
    is_dir: bool,
    current_dir: &Path,
    fs: &dyn FileSystem,
) -> (PathBuf, PathBuf) {
    let norm_path = lexically_normalize(path);
    let norm_cwd = lexically_normalize(current_dir);

    let cwd_root = if norm_path.starts_with(&norm_cwd) {
        Some(norm_cwd.clone())
    } else if let Ok(canon_cwd) = std::fs::canonicalize(&norm_cwd) {
        // Handle symlinked cwd (e.g., macOS /var -> /private/var).
        let mut dir = if is_dir {
            Some(norm_path.as_path())
        } else {
            norm_path.parent()
        };
        let mut found = None;
        while let Some(d) = dir {
            if d.as_os_str().is_empty() {
                break;
            }
            if std::fs::canonicalize(d).ok().as_ref() == Some(&canon_cwd) {
                found = Some(d.to_path_buf());
                break;
            }
            dir = d.parent();
        }
        found
    } else {
        None
    };

    let git_root = find_enclosing_git_root(&norm_path, is_dir, fs);

    let fallback = if is_dir {
        norm_path.clone()
    } else {
        norm_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    };

    let pattern_root = cwd_root
        .or_else(|| git_root.clone())
        .unwrap_or_else(|| fallback.clone());

    let gitignore_root = match (git_root, &pattern_root) {
        (Some(g), p) if p.starts_with(&g) => g,
        _ => pattern_root.clone(),
    };

    (pattern_root, gitignore_root)
}

pub(crate) fn find_common_base(path1: &Path, path2: &Path) -> PathBuf {
    let mut common_base = PathBuf::new();

    for (component1, component2) in path1.components().zip(path2.components()) {
        if component1 != component2 {
            break;
        }
        common_base.push(component1.as_os_str());
    }

    if common_base.as_os_str().is_empty() {
        Path::new(".").to_path_buf()
    } else {
        common_base
    }
}

/// Component-aware `strip_prefix` avoiding partial string prefix collisions
/// (e.g., `/tmp/x/foo` vs `/tmp/x/foobar/hit.txt`).
fn strip_root_safely<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    if root == Path::new(".") {
        return Some(path.strip_prefix(".").unwrap_or(path));
    }
    path.strip_prefix(root).ok()
}

fn match_matcher_status(
    matcher: &Gitignore,
    root: &Path,
    path: &Path,
    is_dir: bool,
    match_parents: bool,
) -> MatchStatus {
    let mut current = path;
    let mut current_is_dir = is_dir;
    loop {
        let Some(rel) = strip_root_safely(root, current) else {
            return MatchStatus::None;
        };
        // Do not match the matcher root itself as a parent directory (otherwise e.g. `/**/`
        // matches `""` for root-level files like `root.txt`).
        if current_is_dir && (current == root || rel.as_os_str().is_empty()) {
            return MatchStatus::None;
        }
        match matcher.matched(rel, current_is_dir) {
            ignore::Match::Ignore(_) => return MatchStatus::Ignore,
            ignore::Match::Whitelist(_) => return MatchStatus::Whitelist,
            ignore::Match::None => {}
        }
        if !match_parents {
            return MatchStatus::None;
        }
        let Some(parent) = current.parent() else {
            return MatchStatus::None;
        };
        if parent.as_os_str().is_empty() && root == Path::new(".") {
            return MatchStatus::None;
        }
        current = parent;
        current_is_dir = true;
    }
}

/// Split `DEFAULT_IGNORE_PATTERNS` out from explicit user ignore/unignore patterns so precedence
/// is `default < .gitignore < user` while still letting `.gitignore` allowlist defaults like `!LICENSE`.
fn split_ignore_patterns<S: AsRef<str>>(patterns: &[S]) -> (Vec<String>, Vec<String>) {
    let mut default_remaining: HashMap<&str, usize> = HashMap::new();
    for &pat in crate::defaults::DEFAULT_IGNORE_PATTERNS {
        *default_remaining.entry(pat).or_insert(0) += 1;
    }

    let mut seen_counts: HashMap<&str, usize> = HashMap::new();
    for p in patterns {
        let s = p.as_ref();
        if default_remaining.contains_key(s) {
            *seen_counts.entry(s).or_insert(0) += 1;
        }
    }

    let contains_all_defaults = default_remaining
        .iter()
        .all(|(&pat, &needed)| seen_counts.get(pat).copied().unwrap_or(0) >= needed);

    if !contains_all_defaults {
        return (
            Vec::new(),
            patterns.iter().map(|p| p.as_ref().to_string()).collect(),
        );
    }

    let mut defaults = Vec::with_capacity(crate::defaults::DEFAULT_IGNORE_PATTERNS.len());
    let mut users = Vec::new();
    for p in patterns {
        let s = p.as_ref();
        if let Some(count) = default_remaining.get_mut(s) {
            if *count > 0 {
                *count -= 1;
                defaults.push(s.to_string());
                continue;
            }
        }
        users.push(s.to_string());
    }
    (defaults, users)
}

fn build_pattern_matcher(patterns: &[String]) -> Result<(Gitignore, bool)> {
    let mut builder = GitignoreBuilder::new(".");
    builder.allow_unclosed_class(false);
    let mut has_negation = false;
    for pattern in patterns {
        if pattern.starts_with('!') {
            has_negation = true;
        }
        builder
            .add_line(None, pattern)
            .map_err(|e| anyhow!("ignore_patterns: Invalid pattern '{}': {}", pattern, e))?;
    }
    let matcher = builder
        .build()
        .map_err(|e| anyhow!("ignore_patterns: Invalid pattern: {}", e))?;
    Ok((matcher, has_negation))
}

struct GitignoreEntry {
    matcher: Gitignore,
    has_negation: bool,
}

fn load_gitignore_file(gitignore_path: &Path, fs: &dyn FileSystem) -> Option<GitignoreEntry> {
    if !fs.path_exists(gitignore_path) {
        return None;
    }
    let bytes = fs.read_file(gitignore_path).ok()?;
    let contents = String::from_utf8_lossy(&bytes);
    let mut builder = GitignoreBuilder::new(".");
    let mut has_negation = false;
    for line in contents.lines() {
        if line.starts_with('!') {
            has_negation = true;
        }
        // Ignore individual malformed lines in .gitignore, matching WalkBuilder behavior.
        let _ = builder.add_line(Some(gitignore_path.to_path_buf()), line);
    }
    let matcher = builder.build().ok()?;
    Some(GitignoreEntry {
        matcher,
        has_negation,
    })
}

fn ancestor_dirs(root: &Path, target_dir: &Path) -> Vec<PathBuf> {
    let Some(rel) = strip_root_safely(root, target_dir) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut current = root.to_path_buf();
    dirs.push(current.clone());
    for comp in rel.components() {
        current.push(comp.as_os_str());
        dirs.push(current.clone());
    }
    dirs
}

fn is_blocked_by_parent_dir(matcher: &Gitignore, dir: &Path, path: &Path) -> bool {
    let mut ancestor = path.parent();
    while let Some(a) = ancestor {
        if a == dir {
            break;
        }
        if match_matcher_status(matcher, dir, a, true, false) == MatchStatus::Ignore {
            return true;
        }
        ancestor = a.parent();
    }
    false
}

/// Layered ignore evaluator enforcing `default < per-dir .gitignore < user` precedence
/// with each `.gitignore` anchored to its own directory.
pub(crate) struct IgnoreChain {
    pattern_root: PathBuf,
    gitignore_root: PathBuf,
    default_matcher: Gitignore,
    user_matcher: Gitignore,
    has_user_negation: bool,
    file_system: Arc<dyn FileSystem + Send + Sync>,
    gitignore_cache: Mutex<HashMap<PathBuf, Option<Arc<GitignoreEntry>>>>,
}

impl IgnoreChain {
    pub(crate) fn new<S: AsRef<str>>(
        pattern_root: PathBuf,
        gitignore_root: PathBuf,
        patterns: &[S],
        file_system: Arc<dyn FileSystem + Send + Sync>,
    ) -> Result<Self> {
        let (default_patterns, user_patterns) = split_ignore_patterns(patterns);
        let (default_matcher, _) = build_pattern_matcher(&default_patterns)?;
        let (user_matcher, has_user_negation) = build_pattern_matcher(&user_patterns)?;

        Ok(Self {
            pattern_root,
            gitignore_root,
            default_matcher,
            user_matcher,
            has_user_negation,
            file_system,
            gitignore_cache: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        match match_matcher_status(&self.user_matcher, &self.pattern_root, path, is_dir, true) {
            MatchStatus::Ignore => return true,
            MatchStatus::Whitelist => return false,
            MatchStatus::None => {}
        }

        match self.match_gitignore_chain(path, is_dir) {
            MatchStatus::Ignore => return true,
            MatchStatus::Whitelist => return false,
            MatchStatus::None => {}
        }

        match_matcher_status(
            &self.default_matcher,
            &self.pattern_root,
            path,
            is_dir,
            true,
        ) == MatchStatus::Ignore
    }

    /// Returns `true` if `dir` can be safely pruned during directory traversal without skipping
    /// any file potentially re-included by user or ancestor `.gitignore` negation rules.
    pub(crate) fn can_prune_dir(&self, dir: &Path) -> bool {
        if self.has_user_negation {
            return false;
        }
        if let Some(parent) = dir.parent() {
            for anc in ancestor_dirs(&self.gitignore_root, parent) {
                if let Some(entry) = self.get_gitignore_entry(&anc) {
                    if entry.has_negation {
                        return false;
                    }
                }
            }
        }
        self.is_ignored(dir, true)
    }

    fn get_gitignore_entry(&self, dir: &Path) -> Option<Arc<GitignoreEntry>> {
        if let Ok(cache) = self.gitignore_cache.lock() {
            if let Some(entry) = cache.get(dir) {
                return entry.clone();
            }
        }
        let gitignore_path = dir.join(".gitignore");
        let loaded = load_gitignore_file(&gitignore_path, &*self.file_system).map(Arc::new);
        if let Ok(mut cache) = self.gitignore_cache.lock() {
            cache.insert(dir.to_path_buf(), loaded.clone());
        }
        loaded
    }

    fn match_gitignore_chain(&self, path: &Path, is_dir: bool) -> MatchStatus {
        let target_dir = if is_dir {
            path
        } else {
            match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => return MatchStatus::None,
            }
        };

        let mut result = MatchStatus::None;
        for dir in ancestor_dirs(&self.gitignore_root, target_dir) {
            let Some(entry) = self.get_gitignore_entry(&dir) else {
                continue;
            };
            let status = match_matcher_status(&entry.matcher, &dir, path, is_dir, true);
            if status != MatchStatus::None {
                result = status;
            }
            if status == MatchStatus::Ignore && is_blocked_by_parent_dir(&entry.matcher, &dir, path)
            {
                break;
            }
        }
        result
    }
}

struct ScopedGitignore {
    matcher: Gitignore,
    root: PathBuf,
}

/// Reusable gitignore-semantics path matcher shared by ignore filtering
/// and recursive input glob matching.
pub struct PathPatternMatcher {
    default_matcher: Option<Gitignore>,
    matcher: Gitignore,
    root: PathBuf,
    match_parents: bool,
    extra_gitignores: Vec<ScopedGitignore>,
}

impl PathPatternMatcher {
    /// Build an ignore matcher from configured patterns and optional `.gitignore` files.
    ///
    /// Each `.gitignore` file is anchored to its own parent directory and evaluated top-down
    /// with precedence `default < .gitignore < user`.
    pub fn from_ignore_patterns<S: AsRef<str>>(
        root: &Path,
        patterns: &[S],
        gitignore_files: &[&Path],
    ) -> Result<Self> {
        let real_fs = crate::repository::RealFileSystem;
        let mut extra_gitignores = Vec::new();
        for gitignore in gitignore_files {
            if let Some(entry) = load_gitignore_file(gitignore, &real_fs) {
                let gi_root = gitignore
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(root)
                    .to_path_buf();
                extra_gitignores.push(ScopedGitignore {
                    matcher: entry.matcher,
                    root: gi_root,
                });
            }
        }
        extra_gitignores.sort_by_key(|g| g.root.components().count());

        let (default_matcher, matcher) = if extra_gitignores.is_empty() {
            let owned: Vec<String> = patterns.iter().map(|p| p.as_ref().to_string()).collect();
            let (m, _) = build_pattern_matcher(&owned)?;
            (None, m)
        } else {
            let (defaults, users) = split_ignore_patterns(patterns);
            let (def_m, _) = build_pattern_matcher(&defaults)?;
            let (user_m, _) = build_pattern_matcher(&users)?;
            (Some(def_m), user_m)
        };

        Ok(Self {
            default_matcher,
            matcher,
            root: root.to_path_buf(),
            match_parents: true,
            extra_gitignores,
        })
    }

    /// Build an include matcher for a parsed input glob.
    ///
    /// File globs (`is_dir_only == false`) match only the entry itself so e.g. `**/*watchlist*`
    /// selects matching files without pulling in unrelated files inside matching directories.
    /// Directory globs ending in `/` (`is_dir_only == true`) match files inside any matching
    /// directory at any nesting depth.
    pub fn from_include_glob(parsed: &ParsedGlob, resolved_root: &Path) -> Result<Self> {
        let mut builder = GitignoreBuilder::new(".");
        builder.allow_unclosed_class(false);
        builder.add_line(None, &parsed.pattern)?;

        Ok(Self {
            default_matcher: None,
            matcher: builder.build()?,
            root: resolved_root.to_path_buf(),
            match_parents: parsed.is_dir_only,
            extra_gitignores: Vec::new(),
        })
    }

    /// Returns `true` if `path` matches this matcher's patterns.
    pub fn is_match(&self, path: &Path, is_dir: bool) -> bool {
        match match_matcher_status(&self.matcher, &self.root, path, is_dir, self.match_parents) {
            MatchStatus::Ignore => return true,
            MatchStatus::Whitelist => return false,
            MatchStatus::None => {}
        }

        if !self.extra_gitignores.is_empty() {
            let mut gi_status = MatchStatus::None;
            for gi in &self.extra_gitignores {
                let status =
                    match_matcher_status(&gi.matcher, &gi.root, path, is_dir, self.match_parents);
                if status != MatchStatus::None {
                    gi_status = status;
                }
                if status == MatchStatus::Ignore
                    && is_blocked_by_parent_dir(&gi.matcher, &gi.root, path)
                {
                    break;
                }
            }
            match gi_status {
                MatchStatus::Ignore => return true,
                MatchStatus::Whitelist => return false,
                MatchStatus::None => {}
            }
        }

        if let Some(ref def_m) = self.default_matcher {
            return match_matcher_status(def_m, &self.root, path, is_dir, self.match_parents)
                == MatchStatus::Ignore;
        }

        false
    }
}

/// Thread-safe file processor that fixes race conditions
pub struct ParallelFileProcessor {
    context: Arc<ProcessingContext>,
    file_counter: Arc<Mutex<HashMap<i32, usize>>>,
    raw_ignore_patterns: Option<Vec<String>>,
}

impl ParallelFileProcessor {
    pub fn new(context: ProcessingContext) -> Self {
        Self {
            context: Arc::new(context),
            file_counter: Arc::new(Mutex::new(HashMap::new())),
            raw_ignore_patterns: None,
        }
    }

    pub(crate) fn with_raw_ignore_patterns(
        context: ProcessingContext,
        raw_ignore_patterns: Vec<String>,
    ) -> Self {
        Self {
            context: Arc::new(context),
            file_counter: Arc::new(Mutex::new(HashMap::new())),
            raw_ignore_patterns: Some(raw_ignore_patterns),
        }
    }

    /// Process files in parallel with proper synchronization
    pub fn process_files_parallel(&self, base_path: &Path) -> Result<Vec<ProcessedFile>> {
        let start_time = Instant::now();
        let mut all_processed_files = Vec::new();

        let current_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let norm_cwd = lexically_normalize(&current_dir);
        let path_str = base_path.to_string_lossy();
        let resolved_literal = resolve_walk_root(base_path, &norm_cwd);

        // Check existing literal file/directory before glob parsing so paths like
        // `app/users/[id]/page.tsx` or `\\?\C:\repo\file.txt` are treated literally.
        if self.context.file_system.is_file(&resolved_literal) {
            let base_dir = self.determine_base_dir(&resolved_literal, false, None, &norm_cwd);
            let files = self.process_single_file(&resolved_literal, &base_dir, &norm_cwd)?;
            all_processed_files.extend(files);
        } else if self.context.file_system.is_directory(&resolved_literal) {
            let base_dir = self.determine_base_dir(&resolved_literal, false, None, &norm_cwd);
            let files = self.process_directory(&resolved_literal, &base_dir, None, &norm_cwd)?;
            all_processed_files.extend(files);
        } else if is_glob_pattern(&path_str) {
            let (parsed, walk_root) =
                parse_glob_with_fs(&path_str, &*self.context.file_system, &norm_cwd);
            let base_dir =
                self.determine_base_dir(&resolved_literal, true, Some(&walk_root), &norm_cwd);

            // Validate glob syntax even if walk_root does not exist.
            let include_matcher =
                Arc::new(PathPatternMatcher::from_include_glob(&parsed, &walk_root)?);

            if self.context.file_system.is_directory(&walk_root) {
                let files = self.process_directory(
                    &walk_root,
                    &base_dir,
                    Some(include_matcher),
                    &norm_cwd,
                )?;
                all_processed_files.extend(files);
            }
        }

        // Sort final results by priority (asc) then file_index (asc)
        all_processed_files.par_sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.file_index.cmp(&b.file_index))
        });

        if self.context.processing_config.debug {
            debug!(
                "Processed {} files in parallel for base_path: {} in {:?}",
                all_processed_files.len(),
                base_path.display(),
                start_time.elapsed()
            );
        }

        Ok(all_processed_files)
    }

    /// Determine the base directory for relative path calculations
    fn determine_base_dir(
        &self,
        base_path: &Path,
        is_glob: bool,
        walk_root: Option<&Path>,
        norm_cwd: &Path,
    ) -> PathBuf {
        if let Some(shared_base_dir) = self.calculate_shared_base_dir(norm_cwd) {
            return shared_base_dir;
        }

        if is_glob {
            if let Some(wr) = walk_root {
                if !wr.starts_with(norm_cwd) {
                    if let Some(git_root) =
                        find_enclosing_git_root(wr, true, &*self.context.file_system)
                    {
                        return git_root;
                    }
                }
            }
            norm_cwd.to_path_buf()
        } else if self.context.file_system.is_file(base_path) {
            base_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_path_buf()
        } else {
            base_path.to_path_buf()
        }
    }

    fn calculate_shared_base_dir(&self, norm_cwd: &Path) -> Option<PathBuf> {
        let input_paths = &self.context.input_config.input_paths;
        if input_paths.len() <= 1 {
            return None;
        }

        input_paths
            .iter()
            .map(|input_path| self.resolve_input_base(input_path, norm_cwd))
            .reduce(|base, path| find_common_base(&base, &path))
    }

    fn resolve_input_base(&self, input_path: &str, norm_cwd: &Path) -> PathBuf {
        let path = Path::new(input_path);
        let resolved = resolve_walk_root(path, norm_cwd);

        // Existing literal files/directories take priority over glob parsing (e.g., `app/[id]/page.tsx`).
        if self.context.file_system.is_file(&resolved) {
            return resolved
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_path_buf();
        }
        if self.context.file_system.is_directory(&resolved) {
            return resolved;
        }

        if is_glob_pattern(input_path) {
            let (_, walk_root) =
                parse_glob_with_fs(input_path, &*self.context.file_system, norm_cwd);
            // Keep globs anchored to cwd when under cwd so multi-glob runs preserve subdirs,
            // matching single-glob behavior, category detection, and ^dir/ priority rules.
            if walk_root.starts_with(norm_cwd) {
                norm_cwd.to_path_buf()
            } else if let Some(git_root) =
                find_enclosing_git_root(&walk_root, true, &*self.context.file_system)
            {
                git_root
            } else {
                walk_root
            }
        } else {
            resolved
        }
    }

    /// Process a single file
    fn process_single_file(
        &self,
        file_path: &Path,
        base_dir: &Path,
        norm_cwd: &Path,
    ) -> Result<Vec<ProcessedFile>> {
        let rel_path = self.normalize_path(file_path, base_dir);
        let ignore_chain = self.build_ignore_chain(file_path, false, norm_cwd)?;

        if ignore_chain.is_ignored(file_path, false) {
            debug!("Skipping ignored file: {rel_path}");
            return Ok(Vec::new());
        }

        if self.should_skip_binary_extension(file_path) {
            debug!("Skipping binary file: {rel_path}");
            return Ok(Vec::new());
        }

        match self.context.file_system.read_file(file_path) {
            Ok(content) => {
                if inspect(&content) == ContentType::BINARY
                    && !crate::has_shebang_bytes(&content, file_path)
                {
                    debug!("Skipping binary file: {rel_path}");
                    Ok(Vec::new())
                } else {
                    let processed_file = self.create_processed_file(&rel_path, &content)?;
                    Ok(vec![processed_file])
                }
            }
            Err(e) => {
                debug!("Failed to read {rel_path}: {e}");
                Ok(Vec::new())
            }
        }
    }

    /// Process all files in a directory, optionally filtered by an input glob matcher.
    fn process_directory(
        &self,
        dir_path: &Path,
        base_dir: &Path,
        include_matcher: Option<Arc<PathPatternMatcher>>,
        norm_cwd: &Path,
    ) -> Result<Vec<ProcessedFile>> {
        let mut processed_files = Vec::new();
        let ignore_chain = self.build_ignore_chain(dir_path, true, norm_cwd)?;

        let files_to_process: Vec<_> = self.collect_files_to_process(
            dir_path,
            base_dir,
            &ignore_chain,
            include_matcher.as_ref(),
        )?;

        let results: Vec<Result<ProcessedFile>> = files_to_process
            .par_iter()
            .map(|(path, rel_path)| self.process_file_with_priority(path, rel_path, base_dir))
            .collect();

        processed_files.extend(results.into_iter().filter_map(|r| r.ok()));

        Ok(processed_files)
    }

    /// Collect all files that need to be processed from a directory
    fn collect_files_to_process(
        &self,
        dir_path: &Path,
        base_dir: &Path,
        ignore_chain: &Arc<IgnoreChain>,
        include_matcher: Option<&Arc<PathPatternMatcher>>,
    ) -> Result<Vec<(PathBuf, String)>> {
        let mut files_to_process = Vec::new();

        // Disable WalkBuilder's built-in .gitignore handling so IgnoreChain owns it
        // (enabling `--unignore-patterns` to override `.gitignore` and nested rules to anchor properly).
        let prune_chain = Arc::clone(ignore_chain);
        let mut walk_builder = ignore::WalkBuilder::new(dir_path);
        walk_builder
            .follow_links(false)
            .standard_filters(true)
            .hidden(false)
            .git_ignore(false)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name();
                if name == ".git" || name == ".gitignore" {
                    return false;
                }
                if entry.file_type().is_some_and(|ft| ft.is_dir())
                    && prune_chain.can_prune_dir(entry.path())
                {
                    return false;
                }
                true
            })
            .require_git(false);

        for result in walk_builder.build() {
            let entry = match result {
                Ok(e) => e,
                Err(_) => continue,
            };

            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }

            let path = entry.path().to_path_buf();

            // Apply include glob filter first when the input path is a glob.
            if let Some(matcher) = include_matcher {
                if !matcher.is_match(&path, false) {
                    continue;
                }
            }

            let rel_path = self.normalize_path(&path, base_dir);

            // Ignore rules apply consistently (including to shebang scripts).
            if ignore_chain.is_ignored(&path, false) {
                debug!("Skipping ignored file: {rel_path}");
                continue;
            }

            if self.should_skip_binary_extension(&path) {
                debug!("Skipping binary file: {rel_path}");
                continue;
            }

            files_to_process.push((path, rel_path));
        }

        Ok(files_to_process)
    }

    fn should_skip_binary_extension(&self, file_path: &Path) -> bool {
        let Some(ext) = file_path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        if !self.context.input_config.binary_extensions.contains(ext) {
            return false;
        }
        if crate::defaults::BINARY_FILE_EXTENSIONS.contains(&ext) {
            return true;
        }
        !crate::has_shebang(file_path)
    }

    /// Process a single file with priority calculation and thread-safe index assignment
    fn process_file_with_priority(
        &self,
        file_path: &Path,
        rel_path: &str,
        _base_dir: &Path,
    ) -> Result<ProcessedFile> {
        let content = self.context.file_system.read_file(file_path)?;

        if inspect(&content) == ContentType::BINARY
            && !crate::has_shebang_bytes(&content, file_path)
        {
            return Err(anyhow!("Binary file: {}", rel_path));
        }

        let (priority, category) = self.calculate_priority_with_category(rel_path);
        let file_index = self.get_next_file_index(priority);

        let raw_content = String::from_utf8_lossy(&content);
        let (final_content, is_trimmed) = if self.context.output_config.peek {
            crate::peek::peek_file_with_status(rel_path, &raw_content)
        } else {
            (raw_content.into_owned(), false)
        };

        let mut file = ProcessedFile::new_with_category(
            rel_path.to_string(),
            final_content,
            priority,
            file_index,
            category,
        );
        file.is_trimmed = is_trimmed;
        Ok(file)
    }

    /// Calculate priority for a file (legacy method for backward compatibility)
    #[allow(dead_code)]
    fn calculate_priority(&self, rel_path: &str) -> i32 {
        let mut priority = 0;

        for rule in &self.context.processing_config.priority_rules {
            if let Ok(regex) = regex::Regex::new(&rule.pattern) {
                if regex.is_match(rel_path) {
                    priority += rule.score;
                }
            }
        }

        if let Some(commit_time) = self.context.repository_info.commit_times.get(rel_path) {
            let max_boost = self.context.input_config.git_boost_max.unwrap_or(100);
            priority += self.calculate_git_boost(
                *commit_time,
                &self.context.repository_info.commit_times,
                max_boost,
            );
        }

        priority
    }

    /// Calculate priority for a file including category-based offset
    fn calculate_priority_with_category(
        &self,
        rel_path: &str,
    ) -> (i32, crate::category::FileCategory) {
        use crate::priority::get_file_priority_with_category;

        let (mut priority, category) = get_file_priority_with_category(
            rel_path,
            &self.context.processing_config.priority_rules,
            &self.context.processing_config.category_weights,
        );

        if let Some(commit_time) = self.context.repository_info.commit_times.get(rel_path) {
            let max_boost = self.context.input_config.git_boost_max.unwrap_or(100);
            priority += self.calculate_git_boost(
                *commit_time,
                &self.context.repository_info.commit_times,
                max_boost,
            );
        }

        (priority, category)
    }

    /// Calculate git boost for a file
    fn calculate_git_boost(
        &self,
        file_time: u64,
        all_times: &HashMap<String, u64>,
        max_boost: i32,
    ) -> i32 {
        if all_times.is_empty() {
            return 0;
        }

        let times: Vec<&u64> = all_times.values().collect();
        let min_time = times.iter().min().map_or(file_time, |&&t| t);
        let max_time = times.iter().max().map_or(file_time, |&&t| t);

        if max_time == min_time {
            return 0;
        }

        let normalized = (file_time - min_time) as f64 / (max_time - min_time) as f64;
        (normalized * max_boost as f64).round() as i32
    }

    /// Get next file index for a priority level in a thread-safe manner
    fn get_next_file_index(&self, priority: i32) -> usize {
        let mut counter = self.file_counter.lock().unwrap();
        let next_index = counter.entry(priority).or_insert(0);
        let index = *next_index;
        *next_index += 1;
        index
    }

    fn build_ignore_chain(
        &self,
        path: &Path,
        is_dir: bool,
        norm_cwd: &Path,
    ) -> Result<Arc<IgnoreChain>> {
        let (pattern_root, gitignore_root) =
            resolve_ignore_roots(path, is_dir, norm_cwd, &*self.context.file_system);

        let raw_patterns: Vec<String> = match &self.raw_ignore_patterns {
            Some(raw) => raw.clone(),
            None => self
                .context
                .input_config
                .ignore_patterns
                .iter()
                .map(|p| p.to_string())
                .collect(),
        };

        Ok(Arc::new(IgnoreChain::new(
            pattern_root,
            gitignore_root,
            &raw_patterns,
            Arc::clone(&self.context.file_system),
        )?))
    }

    /// Create a processed file with proper metadata
    fn create_processed_file(&self, rel_path: &str, content: &[u8]) -> Result<ProcessedFile> {
        let (priority, category) = self.calculate_priority_with_category(rel_path);
        let file_index = self.get_next_file_index(priority);

        let raw_content = String::from_utf8_lossy(content);
        let (final_content, is_trimmed) = if self.context.output_config.peek {
            crate::peek::peek_file_with_status(rel_path, &raw_content)
        } else {
            (raw_content.into_owned(), false)
        };

        let mut file = ProcessedFile::new_with_category(
            rel_path.to_string(),
            final_content,
            priority,
            file_index,
            category,
        );
        file.is_trimmed = is_trimmed;
        Ok(file)
    }

    /// Normalize path relative to base directory
    fn normalize_path(&self, path: &Path, base_dir: &Path) -> String {
        normalize_path(path, base_dir)
    }
}

/// Create a relative, slash-normalized path
pub fn normalize_path(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_path_buf()
        .to_slash()
        .unwrap_or_default()
        .to_string()
}

pub(crate) fn process_files_parallel_with_commit_times(
    base_path: &Path,
    config: &crate::config::YekConfig,
    commit_times: &HashMap<String, u64>,
) -> Result<Vec<ProcessedFile>> {
    let mut repo_info =
        crate::models::RepositoryInfo::new(base_path.to_path_buf(), !commit_times.is_empty());
    repo_info.commit_times = commit_times.clone();

    let processor = ParallelFileProcessor::with_raw_ignore_patterns(
        ProcessingContext::new(
            InputConfig {
                input_paths: config.input_paths.clone(),
                ignore_patterns: config
                    .ignore_patterns
                    .iter()
                    .filter_map(|s| glob::Pattern::new(s).ok())
                    .collect(),
                binary_extensions: config.binary_extensions.iter().cloned().collect(),
                max_git_depth: config.max_git_depth,
                git_boost_max: config.git_boost_max,
            },
            OutputConfig {
                peek: config.peek,
                ..OutputConfig::default()
            },
            ProcessingConfig {
                priority_rules: config.priority_rules.clone(),
                category_weights: config.category_weights.clone().unwrap_or_default(),
                debug: config.debug,
                parallel: true,
                max_threads: None,
                memory_limit_mb: None,
                batch_size: 1000,
            },
            repo_info,
            Arc::new(crate::repository::RealFileSystem),
        ),
        config.ignore_patterns.clone(),
    );

    processor.process_files_parallel(base_path)
}

/// Legacy function for backward compatibility - delegates to new implementation
pub fn process_files_parallel(
    base_path: &Path,
    config: &crate::config::YekConfig,
    _boost_map: &HashMap<String, i32>,
) -> Result<Vec<ProcessedFile>> {
    let empty_commit_times = HashMap::new();
    process_files_parallel_with_commit_times(base_path, config, &empty_commit_times)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_windows_is_glob_pattern_platform() {
        assert!(!is_glob_pattern_with_platform(
            r"\\?\C:\repo\file.txt",
            true
        ));
        assert!(is_glob_pattern_with_platform(r"\\?\C:\repo\*.cpp", true));
        assert!(is_glob_pattern_with_platform(
            r"\\?\UNC\server\share\*.cpp",
            true
        ));
        assert!(is_glob_pattern_with_platform(r"C:\repo\*.cpp", true));
        assert!(is_glob_pattern_with_platform(r"C:*.cpp", true));
        assert!(is_glob_pattern_with_platform(r"src\*.cpp", true));
        assert!(is_glob_pattern_with_platform(r"src\{main,lib}.rs", true));
        assert!(!is_glob_pattern_with_platform(r"src\file\*.cpp", false));
        assert!(!is_glob_pattern_with_platform(r"src/file\{a,b\}.rs", false));
        assert!(!is_glob_pattern_with_platform(r"src/file{only}.rs", false));
    }

    #[test]
    fn test_windows_parse_glob_pattern_platform() {
        let cases = [
            (r"src\**\*.cpp", "src", "**/*.cpp", false),
            (r"a\b\*.cpp", "a/b", "/*.cpp", false),
            (r"C:\*.cpp", "C:/", "/*.cpp", false),
            (r"C:\repo\src\*.cpp", "C:/repo/src", "/*.cpp", false),
            (
                r"\\server\share\dir\*.cpp",
                "//server/share/dir",
                "/*.cpp",
                false,
            ),
            (r"\\?\C:\repo\*.cpp", r"\\?\C:\repo", "/*.cpp", false),
            (r"\\?\C:\*.cpp", r"\\?\C:\", "/*.cpp", false),
            (
                r"\\?\UNC\server\share\dir\*.cpp",
                r"\\?\UNC\server\share\dir",
                "/*.cpp",
                false,
            ),
            (r"C:*.cpp", "C:", "/*.cpp", false),
            (r"C:src\*.cpp", "C:src", "/*.cpp", false),
            (r"a/b\*.cpp", "a/b", "/*.cpp", false),
        ];

        for (raw, walk_root, pattern, is_dir_only) in cases {
            let parsed = parse_glob_pattern_with_platform(raw, true);
            assert_eq!(parsed.walk_root, Path::new(walk_root), "raw={raw}");
            assert_eq!(parsed.pattern, pattern, "raw={raw}");
            assert_eq!(parsed.is_dir_only, is_dir_only, "raw={raw}");
        }
    }

    #[test]
    fn test_lexically_normalize_cases() {
        assert_eq!(lexically_normalize(Path::new("/repo/src/..")), Path::new("/repo"));
        assert_eq!(
            lexically_normalize(Path::new("/repo/src/../src")),
            Path::new("/repo/src")
        );
        assert_eq!(lexically_normalize(Path::new("/..")), Path::new("/"));
        assert_eq!(lexically_normalize(Path::new("a/..")), Path::new("."));
        assert_eq!(lexically_normalize(Path::new("../foo")), Path::new("../foo"));
        assert_eq!(lexically_normalize(Path::new("./src/../a")), Path::new("a"));
        assert_eq!(lexically_normalize(Path::new("")), Path::new("."));
    }

    #[test]
    fn test_escape_trailing_spaces_cases() {
        let cases = [
            ("/*.cpp ", r"/*.cpp\ "),
            ("/*.cpp  ", r"/*.cpp\ \ "),
            (r"/*.cpp\ ", r"/*.cpp\ "),
            (r"/*.cpp\\ ", r"/*.cpp\\\ "),
            (r"/*.cpp\  ", r"/*.cpp\ \ "),
        ];
        for (input, expected) in cases {
            let mut s = input.to_string();
            escape_trailing_spaces(&mut s);
            assert_eq!(s, expected, "input={input:?}");
        }
    }

    #[test]
    fn test_strip_root_safely_partial_prefix() {
        assert_eq!(
            strip_root_safely(Path::new("/tmp/x/foo"), Path::new("/tmp/x/foobar/hit.txt")),
            None
        );
        assert_eq!(
            strip_root_safely(Path::new("/tmp/x/foo"), Path::new("/tmp/x/foo/bar.txt")),
            Some(Path::new("bar.txt"))
        );
        assert_eq!(
            strip_root_safely(Path::new("."), Path::new("./src/a.rs")),
            Some(Path::new("src/a.rs"))
        );
        assert_eq!(
            strip_root_safely(Path::new("/"), Path::new("/src/a.rs")),
            Some(Path::new("src/a.rs"))
        );
    }
}
