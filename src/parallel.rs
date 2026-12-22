use crate::{
    models::{InputConfig, OutputConfig, ProcessedFile, ProcessingConfig},
    pipeline::ProcessingContext,
};
use anyhow::{anyhow, Result};
use content_inspector::{inspect, ContentType};
use ignore::gitignore::GitignoreBuilder;
use path_slash::PathBufExt;
use rayon::prelude::*;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
use tracing::debug;

/// Returns `true` if `path` contains glob metacharacters (`*`, `?`, or `[`).
pub fn is_glob_pattern(path: &str) -> bool {
    path.contains('*') || path.contains('?') || path.contains('[')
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
    let normalized = if cfg!(windows) {
        raw_pattern.replace('\\', "/")
    } else {
        raw_pattern.to_string()
    };

    let is_dir_only = normalized.ends_with('/');
    let trimmed = normalized.trim_end_matches('/');
    let is_root_abs = trimmed.starts_with('/');
    let segments: Vec<&str> = trimmed.split('/').collect();

    let first_wildcard_idx = segments
        .iter()
        .position(|seg| is_glob_pattern(seg))
        .unwrap_or(segments.len());

    let prefix_segments = &segments[..first_wildcard_idx];
    let pattern_segments = &segments[first_wildcard_idx..];

    let walk_root = if prefix_segments.is_empty()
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
        } else if cfg!(windows) && joined_trimmed.len() == 2 && joined_trimmed.ends_with(':') {
            PathBuf::from(format!("{joined_trimmed}/"))
        } else {
            PathBuf::from(joined_trimmed)
        }
    };

    let mut rel_pattern = pattern_segments.join("/");

    // Escape leading '!' or '#' so gitignore does not interpret them as negation or comments.
    if rel_pattern.starts_with('!') || rel_pattern.starts_with('#') {
        rel_pattern.insert(0, '\\');
    }

    // Anchor single-segment patterns to `walk_root` so e.g. `*.txt` matches only direct children.
    if !rel_pattern.contains('/') && !rel_pattern.is_empty() {
        rel_pattern.insert(0, '/');
    }

    if is_dir_only && !rel_pattern.is_empty() && !rel_pattern.ends_with('/') {
        rel_pattern.push('/');
    }

    ParsedGlob {
        walk_root,
        pattern: rel_pattern,
        is_dir_only,
    }
}

fn resolve_walk_root(walk_root: &Path, current_dir: &Path) -> PathBuf {
    let cleaned: PathBuf = walk_root
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    if cleaned.as_os_str().is_empty() {
        current_dir.to_path_buf()
    } else if cleaned.is_relative() {
        current_dir.join(cleaned)
    } else {
        cleaned
    }
}

/// Resolve the base directory used to evaluate ignore/unignore patterns.
///
/// Using the cwd or enclosing `.git` root (instead of the narrowed `walk_root` or file parent)
/// ensures repo-relative ignore patterns like `build/**` or `src/sub/` still apply when the
/// user passes a subdirectory/file path or a glob rooted inside that directory
/// (e.g. `yek "build/**/*_test.cpp"` or `yek src/foo_test.cpp --ignore-patterns src/foo_test.cpp`).
fn resolve_ignore_root(path: &Path, is_dir: bool) -> PathBuf {
    if path.is_relative() {
        return PathBuf::from(".");
    }

    if let Ok(current_dir) = std::env::current_dir() {
        if path.starts_with(&current_dir) {
            return current_dir;
        }
    }

    let mut dir = if is_dir { Some(path) } else { path.parent() };
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return d.to_path_buf();
        }
        dir = d.parent();
    }

    if is_dir {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    }
}

/// Reusable gitignore-semantics path matcher shared by ignore filtering
/// and recursive input glob matching.
pub struct PathPatternMatcher {
    matcher: ignore::gitignore::Gitignore,
    root: PathBuf,
    match_parents: bool,
}

impl PathPatternMatcher {
    /// Build an ignore matcher from configured patterns and optional `.gitignore` files.
    ///
    /// Patterns follow gitignore semantics (later `!pattern` entries negate earlier ignores),
    /// and directory patterns ignore all descendants.
    pub fn from_ignore_patterns<S: AsRef<str>>(
        root: &Path,
        patterns: &[S],
        gitignore_files: &[&Path],
    ) -> Result<Self> {
        let mut builder = GitignoreBuilder::new(root);

        for pattern in patterns {
            builder.add_line(None, pattern.as_ref())?;
        }

        for gitignore in gitignore_files {
            if gitignore.exists() {
                let _ = builder.add(gitignore);
            }
        }

        Ok(Self {
            matcher: builder.build()?,
            root: root.to_path_buf(),
            match_parents: true,
        })
    }

    /// Build an include matcher for a parsed input glob.
    ///
    /// File globs (`is_dir_only == false`) match only the entry itself so e.g. `**/*watchlist*`
    /// selects matching files without pulling in unrelated files inside matching directories.
    /// Directory globs ending in `/` (`is_dir_only == true`) match files inside any matching
    /// directory at any nesting depth.
    pub fn from_include_glob(parsed: &ParsedGlob, resolved_root: &Path) -> Result<Self> {
        let mut builder = GitignoreBuilder::new(resolved_root);
        builder.allow_unclosed_class(false);
        builder.add_line(None, &parsed.pattern)?;

        Ok(Self {
            matcher: builder.build()?,
            root: resolved_root.to_path_buf(),
            match_parents: parsed.is_dir_only,
        })
    }

    /// Returns `true` if `path` matches this matcher's patterns.
    pub fn is_match(&self, path: &Path, is_dir: bool) -> bool {
        if !self.match_parents {
            return self.matcher.matched(path, is_dir).is_ignore();
        }

        let mut current = path;
        let mut current_is_dir = is_dir;
        loop {
            // Do not match the matcher root itself as a parent directory (otherwise e.g. `/**/`
            // matches `""` for root-level files like `root.txt`).
            if current_is_dir && current == self.root {
                return false;
            }
            match self.matcher.matched(current, current_is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
            let Some(parent) = current.parent() else {
                return false;
            };
            if parent.as_os_str().is_empty() && self.root == Path::new(".") {
                return false;
            }
            current = parent;
            current_is_dir = true;
        }
    }
}

/// Thread-safe file processor that fixes race conditions
pub struct ParallelFileProcessor {
    context: Arc<ProcessingContext>,
    file_counter: Arc<Mutex<HashMap<i32, usize>>>,
}

impl ParallelFileProcessor {
    pub fn new(context: ProcessingContext) -> Self {
        Self {
            context: Arc::new(context),
            file_counter: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Process files in parallel with proper synchronization
    pub fn process_files_parallel(&self, base_path: &Path) -> Result<Vec<ProcessedFile>> {
        let start_time = Instant::now();
        let mut all_processed_files = Vec::new();

        // Determine the base directory for relative path calculation
        let base_dir = self.determine_base_dir(base_path);
        let path_str = base_path.to_string_lossy();

        if is_glob_pattern(&path_str) {
            let parsed = parse_glob_pattern(&path_str);
            let current_dir =
                std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
            let walk_root = resolve_walk_root(&parsed.walk_root, &current_dir);

            // Validate glob syntax even if walk_root does not exist
            let include_matcher =
                Arc::new(PathPatternMatcher::from_include_glob(&parsed, &walk_root)?);

            if self.context.file_system.is_directory(&walk_root) {
                let files =
                    self.process_directory(&walk_root, &base_dir, Some(include_matcher))?;
                all_processed_files.extend(files);
            }
        } else if self.context.file_system.is_file(base_path) {
            let files = self.process_single_file(base_path, &base_dir)?;
            all_processed_files.extend(files);
        } else if self.context.file_system.is_directory(base_path) {
            let files = self.process_directory(base_path, &base_dir, None)?;
            all_processed_files.extend(files);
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
    fn determine_base_dir(&self, base_path: &Path) -> PathBuf {
        if let Some(shared_base_dir) = self.calculate_shared_base_dir() {
            return shared_base_dir;
        }

        let path_str = base_path.to_string_lossy();

        if is_glob_pattern(&path_str) {
            // For glob patterns, use current directory to ensure unique paths across different sources
            std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf())
        } else if base_path.is_file() {
            // For single files, use the parent directory
            base_path.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            // For directories, use the directory itself
            base_path.to_path_buf()
        }
    }

    fn calculate_shared_base_dir(&self) -> Option<PathBuf> {
        let input_paths = &self.context.input_config.input_paths;
        if input_paths.len() <= 1 {
            return None;
        }

        let current_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        input_paths
            .iter()
            .map(|input_path| Self::resolve_input_base(input_path, &current_dir))
            .reduce(|base, path| Self::find_common_base(&base, &path))
    }

    fn resolve_input_base(input_path: &str, current_dir: &Path) -> PathBuf {
        let path = Path::new(input_path);

        if is_glob_pattern(input_path) {
            let parsed = parse_glob_pattern(input_path);
            resolve_walk_root(&parsed.walk_root, current_dir)
        } else if path.is_absolute() {
            path.to_path_buf()
        } else {
            current_dir.join(path)
        }
    }

    fn find_common_base(path1: &Path, path2: &Path) -> PathBuf {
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

    /// Process a single file
    fn process_single_file(&self, file_path: &Path, base_dir: &Path) -> Result<Vec<ProcessedFile>> {
        let rel_path = self.normalize_path(file_path, base_dir);
        let ignore_root = resolve_ignore_root(file_path, false);
        let ignore_matcher = self.build_ignore_matcher(&ignore_root, file_path.parent())?;

        // Check if file should be ignored
        if self.should_ignore_file(file_path, &ignore_matcher) {
            debug!("Skipping ignored file: {rel_path}");
            return Ok(Vec::new());
        }

        // Read and process file content
        match self.context.file_system.read_file(file_path) {
            Ok(content) => {
                if inspect(&content) == ContentType::BINARY && !crate::has_shebang(file_path) {
                    debug!("Skipping binary file: {rel_path}");
                    Ok(Vec::new())
                } else {
                    let processed_file = self.create_processed_file(&rel_path, &content)?;
                    Ok(vec![processed_file])
                }
            }
            Err(e) => {
                debug!("Failed to read {rel_path}: {e}");
                // Skip files that can't be read instead of failing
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
    ) -> Result<Vec<ProcessedFile>> {
        let mut processed_files = Vec::new();

        // Build ignore matcher rooted at cwd/.git root so repo-relative ignores apply even
        // when `dir_path` is a subdirectory (e.g. `yek "build/**/*_test.cpp"`).
        let ignore_root = resolve_ignore_root(dir_path, true);
        let extra_gitignore_dir = (dir_path != ignore_root).then_some(dir_path);
        let ignore_matcher = self.build_ignore_matcher(&ignore_root, extra_gitignore_dir)?;

        // Use parallel processing for directory contents
        let files_to_process: Vec<_> = self.collect_files_to_process(
            dir_path,
            base_dir,
            &ignore_matcher,
            include_matcher.as_ref(),
        )?;

        // Process files in parallel with proper synchronization
        let results: Vec<Result<ProcessedFile>> = files_to_process
            .par_iter()
            .map(|(path, rel_path)| self.process_file_with_priority(path, rel_path, base_dir))
            .collect();

        // Filter out errors (e.g., binary files) and collect successful results
        processed_files.extend(results.into_iter().filter_map(|r| r.ok()));

        Ok(processed_files)
    }

    /// Collect all files that need to be processed from a directory
    fn collect_files_to_process(
        &self,
        dir_path: &Path,
        base_dir: &Path,
        ignore_matcher: &Arc<PathPatternMatcher>,
        include_matcher: Option<&Arc<PathPatternMatcher>>,
    ) -> Result<Vec<(PathBuf, String)>> {
        let mut files_to_process = Vec::new();

        // Use ignore's walker for efficient directory traversal
        let mut walk_builder = ignore::WalkBuilder::new(dir_path);
        walk_builder
            .follow_links(false)
            .standard_filters(true)
            .hidden(false)
            .filter_entry(|entry| {
                entry.depth() == 0
                    || (entry.file_name() != ".git" && entry.file_name() != ".gitignore")
            })
            .require_git(false);

        // Use sequential walking instead of parallel to avoid closure issues
        for result in walk_builder.build() {
            let entry = match result {
                Ok(e) => e,
                Err(_) => continue,
            };

            // Only process files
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

            // If it has a shebang, bypass ignore/gitignore checks
            if crate::has_shebang(&path) {
                files_to_process.push((path, rel_path));
                continue;
            }

            // Ignore patterns and .gitignore always take priority over include globs
            if self.should_ignore_file(&path, ignore_matcher) {
                debug!("Skipping ignored file: {rel_path}");
                continue;
            }

            // Send to processing
            files_to_process.push((path, rel_path));
        }

        Ok(files_to_process)
    }

    /// Process a single file with priority calculation and thread-safe index assignment
    fn process_file_with_priority(
        &self,
        file_path: &Path,
        rel_path: &str,
        _base_dir: &Path,
    ) -> Result<ProcessedFile> {
        // Read file content
        let content = self.context.file_system.read_file(file_path)?;

        if inspect(&content) == ContentType::BINARY && !crate::has_shebang(file_path) {
            return Err(anyhow!("Binary file: {}", rel_path));
        }

        // Calculate priority with category
        let (priority, category) = self.calculate_priority_with_category(rel_path);

        // Get thread-safe file index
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

        // Apply priority rules
        for rule in &self.context.processing_config.priority_rules {
            if let Ok(regex) = regex::Regex::new(&rule.pattern) {
                if regex.is_match(rel_path) {
                    priority += rule.score;
                }
            }
        }

        // Apply git boost if available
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

        // Get base priority from rules and category
        let (mut priority, category) = get_file_priority_with_category(
            rel_path,
            &self.context.processing_config.priority_rules,
            &self.context.processing_config.category_weights,
        );

        // Apply git boost if available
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
            return 0; // All files have same timestamp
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

    /// Check if a file should be ignored using the shared `PathPatternMatcher` and binary extensions
    fn should_ignore_file(&self, file_path: &Path, ignore_matcher: &PathPatternMatcher) -> bool {
        // Shebang files are never ignored
        if crate::has_shebang(file_path) {
            return false;
        }

        // Check binary extensions
        let is_binary = file_path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| self.context.input_config.binary_extensions.contains(ext))
            .unwrap_or(false);

        is_binary || ignore_matcher.is_match(file_path, false)
    }

    /// Build reusable ignore matcher rooted at `ignore_root`, optionally also loading
    /// a `.gitignore` file from a nested `extra_gitignore_dir`.
    fn build_ignore_matcher(
        &self,
        ignore_root: &Path,
        extra_gitignore_dir: Option<&Path>,
    ) -> Result<Arc<PathPatternMatcher>> {
        let patterns: Vec<String> = self
            .context
            .input_config
            .ignore_patterns
            .iter()
            .map(|p| p.to_string())
            .collect();

        let mut gitignore_files = Vec::new();
        let root_gitignore = ignore_root.join(".gitignore");
        if self.context.file_system.path_exists(&root_gitignore) {
            gitignore_files.push(root_gitignore);
        }
        if let Some(extra_dir) = extra_gitignore_dir {
            if !extra_dir.as_os_str().is_empty() && extra_dir != ignore_root {
                let extra_gitignore = extra_dir.join(".gitignore");
                if self.context.file_system.path_exists(&extra_gitignore) {
                    gitignore_files.push(extra_gitignore);
                }
            }
        }

        let gitignore_refs: Vec<&Path> = gitignore_files.iter().map(PathBuf::as_path).collect();
        Ok(Arc::new(PathPatternMatcher::from_ignore_patterns(
            ignore_root,
            &patterns,
            &gitignore_refs,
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

/// Legacy function for backward compatibility - delegates to new implementation
pub fn process_files_parallel(
    base_path: &Path,
    config: &crate::config::YekConfig,
    _boost_map: &HashMap<String, i32>,
) -> Result<Vec<ProcessedFile>> {
    // This is a temporary bridge - in the final implementation,
    // this would be replaced with the new pipeline-based approach
    let processor = ParallelFileProcessor::new(ProcessingContext::new(
        InputConfig {
            input_paths: config.input_paths.clone(),
            ignore_patterns: config
                .ignore_patterns
                .iter()
                .map(|s| glob::Pattern::new(s).unwrap())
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
        crate::models::RepositoryInfo::new(base_path.to_path_buf(), false), // TODO: Proper repo info
        Arc::new(crate::repository::RealFileSystem),
    ));

    processor.process_files_parallel(base_path)
}
