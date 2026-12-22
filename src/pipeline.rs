use crate::{
    models::{
        InputConfig, OutputConfig, ProcessedFile, ProcessingConfig, ProcessingStats, RepositoryInfo,
    },
    parallel::{
        find_common_base, is_glob_pattern, lexically_normalize, parse_glob_with_fs,
        resolve_ignore_roots, resolve_walk_root, IgnoreChain, PathPatternMatcher,
    },
    repository::{FileSystem, RepositoryFactory},
};
use anyhow::{anyhow, Result};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

/// Processing stage trait for the middleware pipeline
pub trait ProcessingStage {
    /// Process a batch of files
    fn process(
        &self,
        files: Vec<ProcessedFile>,
        context: &ProcessingContext,
    ) -> Result<Vec<ProcessedFile>>;

    /// Get stage name for logging and debugging
    fn name(&self) -> &'static str;
}

/// Context passed through the processing pipeline
#[derive(Clone)]
pub struct ProcessingContext {
    pub input_config: Arc<InputConfig>,
    pub output_config: Arc<OutputConfig>,
    pub processing_config: Arc<ProcessingConfig>,
    pub repository_info: Arc<RepositoryInfo>,
    pub stats: Arc<Mutex<ProcessingStats>>,
    pub file_system: Arc<dyn FileSystem + Send + Sync>,
}

impl ProcessingContext {
    pub fn new(
        input_config: InputConfig,
        output_config: OutputConfig,
        processing_config: ProcessingConfig,
        repository_info: RepositoryInfo,
        file_system: Arc<dyn FileSystem + Send + Sync>,
    ) -> Self {
        Self {
            input_config: Arc::new(input_config),
            output_config: Arc::new(output_config),
            processing_config: Arc::new(processing_config),
            repository_info: Arc::new(repository_info),
            stats: Arc::new(Mutex::new(ProcessingStats::new())),
            file_system,
        }
    }
}

/// File discovery stage - finds and filters files to process
pub struct FileDiscoveryStage {
    repository_factory: RepositoryFactory,
}

impl Default for FileDiscoveryStage {
    fn default() -> Self {
        Self::new()
    }
}

impl FileDiscoveryStage {
    pub fn new() -> Self {
        Self {
            repository_factory: RepositoryFactory::new(),
        }
    }
}

impl ProcessingStage for FileDiscoveryStage {
    fn process(
        &self,
        _files: Vec<ProcessedFile>,
        context: &ProcessingContext,
    ) -> Result<Vec<ProcessedFile>> {
        let start_time = Instant::now();
        let mut discovered_files = Vec::new();

        let current_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let norm_cwd = lexically_normalize(&current_dir);

        let base_dir =
            self.calculate_base_directory(&context.input_config.input_paths, context, &norm_cwd);

        let repo_info = self
            .repository_factory
            .create_repository_info(&base_dir, &context.input_config)?;

        for input_path in &context.input_config.input_paths {
            let path = Path::new(input_path);
            let files = self.discover_files_in_path(path, &repo_info, context, &norm_cwd)?;
            discovered_files.extend(files);
        }

        if let Ok(mut stats) = context.stats.lock() {
            stats.processing_time_ms += start_time.elapsed().as_millis();
            stats.files_processed = discovered_files.len();
        }

        Ok(discovered_files)
    }

    fn name(&self) -> &'static str {
        "FileDiscovery"
    }
}

impl FileDiscoveryStage {
    /// Calculate the optimal base directory for mixed inputs
    fn calculate_base_directory(
        &self,
        input_paths: &[String],
        context: &ProcessingContext,
        norm_cwd: &Path,
    ) -> PathBuf {
        if input_paths.is_empty() {
            return norm_cwd.to_path_buf();
        }

        let resolved_bases: Vec<PathBuf> = input_paths
            .iter()
            .map(|path_str| {
                let path = Path::new(path_str);
                let resolved = resolve_walk_root(path, norm_cwd);

                if context.file_system.is_file(&resolved) {
                    return resolved
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new("."))
                        .to_path_buf();
                }
                if context.file_system.is_directory(&resolved) {
                    return resolved;
                }
                if is_glob_pattern(path_str) {
                    let (_, walk_root) =
                        parse_glob_with_fs(path_str, &*context.file_system, norm_cwd);
                    if walk_root.starts_with(norm_cwd) {
                        return norm_cwd.to_path_buf();
                    }
                    return walk_root;
                }
                resolved
            })
            .collect();

        resolved_bases
            .into_iter()
            .reduce(|acc, p| find_common_base(&acc, &p))
            .unwrap_or_else(|| norm_cwd.to_path_buf())
    }

    fn build_ignore_chain(
        &self,
        path: &Path,
        is_dir: bool,
        context: &ProcessingContext,
        norm_cwd: &Path,
    ) -> Result<IgnoreChain> {
        let (pattern_root, gitignore_root) =
            resolve_ignore_roots(path, is_dir, norm_cwd, &*context.file_system);
        let patterns: Vec<String> = context
            .input_config
            .ignore_patterns
            .iter()
            .map(|p| p.to_string())
            .collect();
        IgnoreChain::new(
            pattern_root,
            gitignore_root,
            &patterns,
            Arc::clone(&context.file_system),
        )
    }

    fn discover_files_in_path(
        &self,
        path: &Path,
        repo_info: &RepositoryInfo,
        context: &ProcessingContext,
        norm_cwd: &Path,
    ) -> Result<Vec<ProcessedFile>> {
        let mut files = Vec::new();
        let path_str = path.to_string_lossy();
        let resolved = resolve_walk_root(path, norm_cwd);

        // Treat existing literal files/directories literally before glob parsing.
        if context.file_system.is_file(&resolved) {
            let ignore_chain = self.build_ignore_chain(&resolved, false, context, norm_cwd)?;
            if let Ok(processed_file) =
                self.process_single_file(&resolved, repo_info, context, &ignore_chain)
            {
                files.push(processed_file);
            }
        } else if context.file_system.is_directory(&resolved) {
            let ignore_chain = self.build_ignore_chain(&resolved, true, context, norm_cwd)?;
            self.walk_directory(
                &resolved,
                repo_info,
                context,
                &ignore_chain,
                None,
                &mut files,
            )?;
        } else if is_glob_pattern(&path_str) {
            let (parsed, walk_root) =
                parse_glob_with_fs(&path_str, &*context.file_system, norm_cwd);
            let include_matcher = PathPatternMatcher::from_include_glob(&parsed, &walk_root)?;
            if context.file_system.is_directory(&walk_root) {
                let ignore_chain = self.build_ignore_chain(&walk_root, true, context, norm_cwd)?;
                self.walk_directory(
                    &walk_root,
                    repo_info,
                    context,
                    &ignore_chain,
                    Some(&include_matcher),
                    &mut files,
                )?;
            }
        }

        Ok(files)
    }

    fn process_single_file(
        &self,
        file_path: &Path,
        repo_info: &RepositoryInfo,
        context: &ProcessingContext,
        ignore_chain: &IgnoreChain,
    ) -> Result<ProcessedFile> {
        if self.should_ignore_file(file_path, context, ignore_chain) {
            return Err(anyhow!("File ignored: {}", file_path.display()));
        }

        let content =
            crate::repository::convenience::read_file_content_safe(file_path, &*context.file_system)
                .map_err(|e| anyhow!("Failed to read file '{}': {}", file_path.display(), e))?;

        let rel_path =
            crate::repository::convenience::get_relative_path(file_path, &repo_info.root_path)
                .map(|p| p.to_string_lossy().to_string())
                .map_err(|e| {
                    anyhow!(
                        "Failed to create relative path for '{}': {}",
                        file_path.display(),
                        e
                    )
                })?;

        let priority = self.calculate_priority(&rel_path, repo_info, context);

        let (final_content, is_trimmed) = if context.output_config.peek {
            crate::peek::peek_file_with_status(&rel_path, &content)
        } else {
            (content, false)
        };

        let mut file = ProcessedFile::new(rel_path, final_content, priority, 0);
        file.is_trimmed = is_trimmed;
        Ok(file)
    }

    fn should_ignore_file(
        &self,
        path: &Path,
        context: &ProcessingContext,
        ignore_chain: &IgnoreChain,
    ) -> bool {
        if ignore_chain.is_ignored(path, false) {
            return true;
        }

        if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
            if context.input_config.binary_extensions.contains(ext) {
                if crate::defaults::BINARY_FILE_EXTENSIONS.contains(&ext) {
                    return true;
                }
                return !crate::has_shebang(path);
            }
        }

        false
    }

    fn calculate_priority(
        &self,
        rel_path: &str,
        repo_info: &RepositoryInfo,
        context: &ProcessingContext,
    ) -> i32 {
        let mut priority = 0;

        for rule in &context.processing_config.priority_rules {
            if let Ok(regex) = regex::Regex::new(&rule.pattern) {
                if regex.is_match(rel_path) {
                    priority += rule.score;
                }
            }
        }

        if let Some(commit_time) = repo_info.commit_times.get(rel_path) {
            let max_boost = context.input_config.git_boost_max.unwrap_or(100);
            let boost = self.calculate_git_boost(*commit_time, &repo_info.commit_times, max_boost);
            priority += boost;
        }

        priority
    }

    fn calculate_git_boost(
        &self,
        file_time: u64,
        all_times: &std::collections::HashMap<String, u64>,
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

    fn walk_directory(
        &self,
        dir_path: &Path,
        repo_info: &RepositoryInfo,
        context: &ProcessingContext,
        ignore_chain: &IgnoreChain,
        include_matcher: Option<&PathPatternMatcher>,
        files: &mut Vec<ProcessedFile>,
    ) -> Result<()> {
        let entries = context.file_system.read_directory(dir_path)?;

        for entry_path in entries {
            if context.file_system.is_symlink(&entry_path) {
                continue;
            }
            if let Some(name) = entry_path.file_name() {
                if name == ".git" || name == ".gitignore" {
                    continue;
                }
            }

            if context.file_system.is_directory(&entry_path) {
                if ignore_chain.can_prune_dir(&entry_path) {
                    continue;
                }
                self.walk_directory(
                    &entry_path,
                    repo_info,
                    context,
                    ignore_chain,
                    include_matcher,
                    files,
                )?;
            } else if context.file_system.is_file(&entry_path) {
                if let Some(matcher) = include_matcher {
                    if !matcher.is_match(&entry_path, false) {
                        continue;
                    }
                }
                if let Ok(processed_file) =
                    self.process_single_file(&entry_path, repo_info, context, ignore_chain)
                {
                    files.push(processed_file);
                }
            }
        }

        Ok(())
    }
}

/// Content filtering stage - applies size limits and content filtering
pub struct ContentFilteringStage;

impl ProcessingStage for ContentFilteringStage {
    fn process(
        &self,
        files: Vec<ProcessedFile>,
        context: &ProcessingContext,
    ) -> Result<Vec<ProcessedFile>> {
        let start_time = Instant::now();
        let mut filtered_files = Vec::new();
        let mut skipped_count = 0;

        for file in &files {
            let mut file_copy = file.clone();
            if self.should_include_file(&mut file_copy, context) {
                filtered_files.push(file.clone());
            } else {
                skipped_count += 1;
            }
        }

        if let Ok(mut stats) = context.stats.lock() {
            stats.processing_time_ms += start_time.elapsed().as_millis();
            stats.files_skipped = skipped_count;
        }

        Ok(filtered_files)
    }

    fn name(&self) -> &'static str {
        "ContentFiltering"
    }
}

impl ContentFilteringStage {
    fn should_include_file(&self, file: &mut ProcessedFile, context: &ProcessingContext) -> bool {
        if context.output_config.token_mode {
            let token_count = file.get_token_count();
            if let Some(limit) = &context.output_config.token_limit {
                if let Ok(limit_num) = crate::parse_token_limit(limit) {
                    if token_count > limit_num {
                        return false;
                    }
                }
            }
        } else if let Ok(limit) = context.output_config.max_size.parse::<bytesize::ByteSize>() {
            if file.size_bytes > limit.as_u64() as usize {
                return false;
            }
        }

        true
    }
}

/// Output formatting stage - applies templates and formatting
pub struct OutputFormattingStage;

impl ProcessingStage for OutputFormattingStage {
    fn process(
        &self,
        files: Vec<ProcessedFile>,
        context: &ProcessingContext,
    ) -> Result<Vec<ProcessedFile>> {
        let start_time = Instant::now();
        let mut formatted_files = Vec::new();

        for mut file in files {
            self.apply_formatting(&mut file, context);
            formatted_files.push(file);
        }

        if let Ok(mut stats) = context.stats.lock() {
            stats.processing_time_ms += start_time.elapsed().as_millis();
        }

        Ok(formatted_files)
    }

    fn name(&self) -> &'static str {
        "OutputFormatting"
    }
}

impl OutputFormattingStage {
    fn apply_formatting(&self, file: &mut ProcessedFile, context: &ProcessingContext) {
        if context.output_config.line_numbers {
            file.content = self.add_line_numbers(&file.content);
        }
    }

    fn add_line_numbers(&self, content: &str) -> String {
        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();
        let width = if total_lines == 0 {
            3
        } else {
            std::cmp::max(3, total_lines.to_string().len())
        };

        lines
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:width$} | {}", i + 1, line, width = width))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Processing pipeline orchestrator
pub struct ProcessingPipeline {
    stages: Vec<Box<dyn ProcessingStage>>,
    context: ProcessingContext,
}

impl ProcessingPipeline {
    pub fn new(context: ProcessingContext) -> Self {
        let stages: Vec<Box<dyn ProcessingStage>> = vec![
            Box::new(FileDiscoveryStage::new()),
            Box::new(ContentFilteringStage),
            Box::new(OutputFormattingStage),
        ];

        Self { stages, context }
    }

    pub fn add_stage(&mut self, stage: Box<dyn ProcessingStage>) {
        self.stages.push(stage);
    }

    pub fn process(&self) -> Result<Vec<ProcessedFile>> {
        let mut files: Vec<ProcessedFile> = Vec::new();

        for stage in &self.stages {
            files = stage.process(files, &self.context)?;
        }

        files.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.file_index.cmp(&b.file_index))
        });

        Ok(files)
    }

    pub fn get_stats(&self) -> ProcessingStats {
        self.context.stats.lock().unwrap().clone()
    }
}

/// Pipeline builder for fluent configuration
pub struct ProcessingPipelineBuilder {
    context: ProcessingContext,
    stages: Vec<Box<dyn ProcessingStage>>,
}

impl ProcessingPipelineBuilder {
    pub fn new(context: ProcessingContext) -> Self {
        Self {
            context,
            stages: Vec::new(),
        }
    }

    pub fn add_stage(mut self, stage: Box<dyn ProcessingStage>) -> Self {
        self.stages.push(stage);
        self
    }

    pub fn build(self) -> ProcessingPipeline {
        let mut pipeline = ProcessingPipeline::new(self.context);
        for stage in self.stages {
            pipeline.add_stage(stage);
        }
        pipeline
    }
}
