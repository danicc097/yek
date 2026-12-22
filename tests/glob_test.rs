use assert_cmd::Command;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use yek::config::YekConfig;
use yek::defaults::DEFAULT_IGNORE_PATTERNS;
use yek::parallel::{is_glob_pattern, parse_glob_pattern};
use yek::serialize_repo;

fn create_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

fn create_bytes(root: &Path, rel: &str, content: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

/// Real filesystem fixture covering root, shallow, nested, double-nested, prefix/suffix,
/// nested `gen/gen/`, spaces, hidden files, binary files, shebang scripts, `!`/`#` names,
/// symlinks (Unix), and default-ignored dirs.
fn build_fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    let r = dir.path();

    let text_files = [
        // Root-level files
        "root.cpp",
        "root_test.cpp",
        "watchlist.go",
        "my_watchlist",
        "my_watchlist_item.go",
        "file1.cpp",
        "file2.cpp",
        "file3.cpp",
        "file10.cpp",
        "fileA.cpp",
        ".watchlist",
        // Filenames starting with gitignore special chars ('!' = negation, '#' = comment)
        "!important.cpp",
        "#temp.txt",
        // Exact filename with no prefix/suffix, inside a non-matching parent dir
        "exact/watchlist",
        // Watchlist directories (nested and non-matching children)
        "watchlist/helper.go",
        "watchlist/watchlist.go",
        "watchlist/nested/deep.go",
        "my_watchlist_dir/inside.cpp",
        "a/watchlist_outer/other.go",
        "a/watchlist_outer/nested_dir/wl_test.cpp",
        "a/watchlist_outer/watchlist_inner/deep_file.go",
        "a/my_watchlist/suffix_dir.go",
        "a/watchlist_prefix/prefix_dir.go",
        "a/b/c/watchlist_deep_test.cpp",
        // Regular source and test files across depths
        "src/main.cpp",
        "src/foo_test.cpp",
        "src/foo_test.cpp.bak_keep",
        "src/foo_test.h",
        "src/file1.cpp",
        "src/file2.cpp",
        "src/file3.cpp",
        "src/file10.cpp",
        "src/sub/bar_test.cpp",
        "src/sub/deep/baz_test.cpp",
        "src/sub/my_watchlist_view.cpp",
        "src/sub/my_watchlist",
        "src/sub/watchlist_store.go",
        "src/sub/other.cpp",
        // Directory literally named like a test file
        "src/fake_test.cpp/not_a_test.h",
        // `gen/` directories: root, nested, 3-deep, gen-inside-gen, and lookalike decoys
        "gen/top.cpp",
        "gen/top.h",
        "gen/top_test.cpp",
        "gen/sub/child.cpp",
        "gen/sub/deep/grandchild.cpp",
        "gen/gen/inner.cpp",
        "gen/gen/sub/too_deep.cpp",
        "gen/sub/gen/inner2.cpp",
        "a/gen/direct.cpp",
        "a/gen/direct.h",
        "a/gen/keep_test.cpp",
        "a/gen/sub/nested.cpp",
        "a/gen/sub/nested_test.cpp",
        "a/gen/sub/deep/very_nested.cpp",
        "a/b/c/gen/deep_direct.cpp",
        "a/mygen/false_positive.cpp",
        "a/gen_extra/false_positive.cpp",
        "a/gen.cpp",
        // `b/` nested under `a/` for multi-segment globs
        "a/b/direct_b.cpp",
        "a/b/sub/nested_b.cpp",
        "a/x/b/direct_xb.cpp",
        "a/x/y/b/sub/deep_xyb.cpp",
        "a/x/other.cpp",
        // Directory and file with spaces
        "my dir/watchlist item.cpp",
        // Hidden directory
        ".hidden/hidden_watchlist.rs",
        // Default-ignored directories
        "build/built_test.cpp",
        "build/keep_test.cpp",
        "build/gen/built_gen.cpp",
        "target/target_test.cpp",
        "node_modules/pkg/nm_test.cpp",
    ];

    for rel in text_files {
        create_file(r, rel, &format!("content of {rel}"));
    }

    // Binary files matching glob patterns (must always be skipped)
    create_bytes(r, "a/watchlist_bin.txt", &[0x00, 0x01, 0x02, 0x03]);
    create_bytes(r, "a/watchlist.bin", b"fake bin ext");

    // Shebang files (must match include glob before bypassing ignore checks)
    create_file(r, "scripts/run_watchlist.sh", "#!/bin/sh\necho ok\n");
    create_file(r, "scripts/other.sh", "#!/bin/sh\necho other\n");

    // Symlink matching `*watchlist*` and `*.cpp` (must be skipped because follow_links(false))
    #[cfg(unix)]
    std::os::unix::fs::symlink(r.join("src/main.cpp"), r.join("watchlist_link.cpp")).unwrap();

    dir
}

fn rel_paths_from_serialize(root: &Path, files: &[yek::models::ProcessedFile]) -> Vec<String> {
    files
        .iter()
        .map(|f| {
            let p = Path::new(&f.rel_path);
            let stripped = p.strip_prefix(root).unwrap_or(p);
            stripped.to_string_lossy().replace('\\', "/")
        })
        .collect()
}

fn assert_exact_set(label: &str, meaning: &str, actual: Vec<String>, expected: &[&str]) {
    let actual_len = actual.len();
    let actual_set: BTreeSet<String> = actual.into_iter().collect();
    let expected_set: BTreeSet<String> = expected.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        actual_len,
        actual_set.len(),
        "case '{label}' ({meaning}) produced duplicate entries: {actual_set:?}"
    );
    assert_eq!(
        actual_set, expected_set,
        "case '{label}' ({meaning}) mismatch\n  actual:   {actual_set:?}\n  expected: {expected_set:?}"
    );
}

fn extract_cli_headers(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix(">>>> "))
        .map(|p| p.trim().replace('\\', "/"))
        .collect()
}

#[test]
fn test_is_glob_pattern_table() {
    struct Case<'a> {
        raw: &'a str,
        expected: bool,
        meaning: &'a str,
    }

    let cases = [
        Case {
            raw: "src/main.rs",
            expected: false,
            meaning: "literal file path with no wildcards -> treated as exact path, not a glob",
        },
        Case {
            raw: "dir/",
            expected: false,
            meaning: "literal directory path with trailing slash -> walked directly, not a glob",
        },
        Case {
            raw: "",
            expected: false,
            meaning: "empty string -> not a glob",
        },
        Case {
            raw: "*.cpp",
            expected: true,
            meaning: "'*' wildcard -> detected as glob so missing matches do not warn 'does not exist'",
        },
        Case {
            raw: "**/*watchlist*",
            expected: true,
            meaning: "recursive wildcard file glob -> detected as glob",
        },
        Case {
            raw: "**/*watchlist*/",
            expected: true,
            meaning: "recursive wildcard directory glob -> detected as glob",
        },
        Case {
            raw: "src/file?.cpp",
            expected: true,
            meaning: "'?' single-character wildcard -> detected as glob",
        },
        Case {
            raw: "src/file[12].cpp",
            expected: true,
            meaning: "'[...]' character-class wildcard -> detected as glob",
        },
        Case {
            raw: "**/gen/*.cpp",
            expected: true,
            meaning: "multi-glob for direct .cpp children of any gen/ dir -> detected as glob",
        },
        Case {
            raw: "**/gen/**/*.cpp",
            expected: true,
            meaning: "multi-glob for any .cpp descendant of any gen/ dir -> detected as glob",
        },
    ];

    for c in cases {
        assert_eq!(
            is_glob_pattern(c.raw),
            c.expected,
            "raw='{}' ({})",
            c.raw,
            c.meaning
        );
    }
}

#[test]
fn test_parse_glob_pattern_table() {
    struct Case<'a> {
        raw: &'a str,
        walk_root: &'a str,
        pattern: &'a str,
        is_dir_only: bool,
        meaning: &'a str,
    }

    let cases = [
        Case {
            raw: "*",
            walk_root: ".",
            pattern: "/*",
            is_dir_only: false,
            meaning: "bare '*' is anchored as '/*' so it matches only direct root-level files, preventing recursion into subdirs",
        },
        Case {
            raw: "**",
            walk_root: ".",
            pattern: "/**",
            is_dir_only: false,
            meaning: "bare '**' matches every non-ignored file at root and all nested depths",
        },
        Case {
            raw: "**/",
            walk_root: ".",
            pattern: "/**/",
            is_dir_only: true,
            meaning: "bare '**/' matches every subdirectory and its files, preventing root-level standalone files from matching",
        },
        Case {
            raw: "*.txt",
            walk_root: ".",
            pattern: "/*.txt",
            is_dir_only: false,
            meaning: "single-segment '*.txt' is anchored to '.' as '/*.txt', preventing nested subdir/*.txt matches",
        },
        Case {
            raw: "watchlist*",
            walk_root: ".",
            pattern: "/watchlist*",
            is_dir_only: false,
            meaning: "root-only prefix match on filenames starting with 'watchlist'; prevents nested or prefixed names from matching",
        },
        Case {
            raw: "watchlist*/",
            walk_root: ".",
            pattern: "/watchlist*/",
            is_dir_only: true,
            meaning: "root-only dir prefix match; includes files inside root dirs starting with 'watchlist', prevents standalone files and nested dirs",
        },
        Case {
            raw: "**/*watchlist*",
            walk_root: ".",
            pattern: "**/*watchlist*",
            is_dir_only: false,
            meaning: "recursive substring file glob; matches any file whose name contains 'watchlist' at any depth, prevents unrelated files inside matching dirs",
        },
        Case {
            raw: "**/*watchlist*/",
            walk_root: ".",
            pattern: "**/*watchlist*/",
            is_dir_only: true,
            meaning: "recursive substring dir glob; matches all descendants of any dir containing 'watchlist', prevents standalone files from matching",
        },
        Case {
            raw: "**/*watchlist*///",
            walk_root: ".",
            pattern: "**/*watchlist*/",
            is_dir_only: true,
            meaning: "multiple trailing slashes are normalized to a single '/' while preserving dir-only semantics",
        },
        Case {
            raw: "**/*_test.cpp",
            walk_root: ".",
            pattern: "**/*_test.cpp",
            is_dir_only: false,
            meaning: "recursive suffix match for files ending in '_test.cpp'; prevents dirs named '*_test.cpp' or other extensions like '.h'/'.bak_keep'",
        },
        Case {
            raw: "**/gen/*.cpp",
            walk_root: ".",
            pattern: "**/gen/*.cpp",
            is_dir_only: false,
            meaning: "direct '.cpp' children of any 'gen' dir anywhere in the tree; prevents deeper 'gen/sub/*.cpp' and lookalikes like 'mygen/'",
        },
        Case {
            raw: "**/gen/**/*.cpp",
            walk_root: ".",
            pattern: "**/gen/**/*.cpp",
            is_dir_only: false,
            meaning: "any '.cpp' descendant of any 'gen' dir at any depth (direct or nested); prevents non-.cpp files and lookalikes like 'gen_extra/'",
        },
        Case {
            raw: "**/gen/*/",
            walk_root: ".",
            pattern: "**/gen/*/",
            is_dir_only: true,
            meaning: "all descendants inside any direct subdirectory of any 'gen' dir; prevents direct files sitting directly inside 'gen/'",
        },
        Case {
            raw: "a/**/b/*.cpp",
            walk_root: "a",
            pattern: "**/b/*.cpp",
            is_dir_only: false,
            meaning: "narrows walk_root to concrete prefix 'a', matching direct '.cpp' children of any 'b' dir under 'a' only",
        },
        Case {
            raw: "a/**/b/**/*.cpp",
            walk_root: "a",
            pattern: "**/b/**/*.cpp",
            is_dir_only: false,
            meaning: "narrows walk_root to 'a', matching any '.cpp' descendant of any 'b' dir under 'a' only",
        },
        Case {
            raw: "./src/**/*.cpp",
            walk_root: "./src",
            pattern: "**/*.cpp",
            is_dir_only: false,
            meaning: "leading './' stays in walk_root (cleaned when resolved), matching all '.cpp' files under 'src/'",
        },
        Case {
            raw: "src/sub*/file.cpp",
            walk_root: "src",
            pattern: "sub*/file.cpp",
            is_dir_only: false,
            meaning: "splits before first wildcard segment 'sub*', matching 'file.cpp' directly inside 'src/sub*'",
        },
        Case {
            raw: "src/gen/*.cpp",
            walk_root: "src/gen",
            pattern: "/*.cpp",
            is_dir_only: false,
            meaning: "anchored to concrete dir 'src/gen', matching direct '.cpp' children only (not 'src/gen/sub/*.cpp')",
        },
        Case {
            raw: "src/*watchlist*/",
            walk_root: "src",
            pattern: "/*watchlist*/",
            is_dir_only: true,
            meaning: "anchored dir glob inside 'src', matching descendants of direct 'src/*watchlist*/' subdirs only",
        },
        Case {
            raw: "a/b/**/c/",
            walk_root: "a/b",
            pattern: "**/c/",
            is_dir_only: true,
            meaning: "splits at concrete prefix 'a/b', matching descendants of any 'c/' dir anywhere under 'a/b'",
        },
        Case {
            raw: "/abs/dir/*.txt",
            walk_root: "/abs/dir",
            pattern: "/*.txt",
            is_dir_only: false,
            meaning: "absolute prefix keeps '/abs/dir' as walk_root and anchors '*.txt' to direct children only",
        },
        Case {
            raw: "/abs/dir/**/*.rs",
            walk_root: "/abs/dir",
            pattern: "**/*.rs",
            is_dir_only: false,
            meaning: "absolute prefix with recursive '**/*.rs' under '/abs/dir'",
        },
        Case {
            raw: "/*",
            walk_root: "/",
            pattern: "/*",
            is_dir_only: false,
            meaning: "absolute root single-segment glob preserves walk_root '/' without collapsing to '.'",
        },
        Case {
            raw: "/**",
            walk_root: "/",
            pattern: "/**",
            is_dir_only: false,
            meaning: "absolute root recursive glob preserves walk_root '/'",
        },
        Case {
            raw: "src/file?.cpp",
            walk_root: "src",
            pattern: "/file?.cpp",
            is_dir_only: false,
            meaning: "'?' matches exactly one character (so 'file1.cpp' matches, 'file10.cpp' is prevented)",
        },
        Case {
            raw: "**/file[12].cpp",
            walk_root: ".",
            pattern: "**/file[12].cpp",
            is_dir_only: false,
            meaning: "'[12]' matches either '1' or '2' at any depth (prevents 'file3.cpp' or 'fileA.cpp')",
        },
        Case {
            raw: "**/file[!1].cpp",
            walk_root: ".",
            pattern: "**/file[!1].cpp",
            is_dir_only: false,
            meaning: "'[!1]' matches any single char except '1' (prevents 'file1.cpp' and two-char 'file10.cpp')",
        },
        Case {
            raw: "!foo*.cpp",
            walk_root: ".",
            pattern: "/\\!foo*.cpp",
            is_dir_only: false,
            meaning: "leading '!' means negation in gitignore syntax; escaping to '\\!' forces matching literal filenames starting with '!' instead of negating",
        },
        Case {
            raw: "#temp*.txt",
            walk_root: ".",
            pattern: "/\\#temp*.txt",
            is_dir_only: false,
            meaning: "leading '#' means a comment line in gitignore syntax; escaping to '\\#' forces matching literal filenames starting with '#' instead of ignoring the pattern",
        },
        Case {
            raw: "a/b///*.cpp",
            walk_root: "a/b",
            pattern: "/*.cpp",
            is_dir_only: false,
            meaning: "repeated slashes inside the concrete prefix are trimmed cleanly to walk_root 'a/b'",
        },
    ];

    for c in cases {
        let parsed = parse_glob_pattern(c.raw);
        assert_eq!(
            parsed.walk_root,
            Path::new(c.walk_root),
            "walk_root mismatch for '{}' ({})",
            c.raw,
            c.meaning
        );
        assert_eq!(
            parsed.pattern, c.pattern,
            "pattern mismatch for '{}' ({})",
            c.raw, c.meaning
        );
        assert_eq!(
            parsed.is_dir_only, c.is_dir_only,
            "is_dir_only mismatch for '{}' ({})",
            c.raw, c.meaning
        );
    }
}

#[test]
fn test_serialize_repo_recursive_globs_table() {
    let dir = build_fixture();
    let root = dir.path();
    let root_str = root.to_string_lossy().replace('\\', "/");

    struct Case<'a> {
        name: &'a str,
        raw: &'a str,
        use_defaults: bool,
        meaning: &'a str,
        expected: &'a [&'a str],
    }

    let cases = [
        Case {
            name: "recursive file glob with prefix and suffix",
            raw: "**/*watchlist*",
            use_defaults: true,
            meaning: "matches files at any depth whose filename contains 'watchlist' (incl. dotfiles, spaces, shebang); prevents unrelated files inside '*watchlist*/' dirs, binary files, and symlinks",
            expected: &[
                ".hidden/hidden_watchlist.rs",
                ".watchlist",
                "a/b/c/watchlist_deep_test.cpp",
                "exact/watchlist",
                "my dir/watchlist item.cpp",
                "my_watchlist",
                "my_watchlist_item.go",
                "scripts/run_watchlist.sh",
                "src/sub/my_watchlist",
                "src/sub/my_watchlist_view.cpp",
                "src/sub/watchlist_store.go",
                "watchlist.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "root-only file glob with prefix and suffix",
            raw: "*watchlist*",
            use_defaults: true,
            meaning: "matches only root-level files containing 'watchlist'; prevents nested files, files inside 'watchlist/' dirs, and symlinks",
            expected: &[
                ".watchlist",
                "my_watchlist",
                "my_watchlist_item.go",
                "watchlist.go",
            ],
        },
        Case {
            name: "root-only dir glob with prefix and suffix",
            raw: "*watchlist*/",
            use_defaults: true,
            meaning: "matches all descendants of root-level dirs containing 'watchlist'; prevents root standalone files and nested matching dirs like 'a/my_watchlist/'",
            expected: &[
                "my_watchlist_dir/inside.cpp",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "recursive dir glob includes nested dirs without standalone files or duplicates",
            raw: "**/*watchlist*/",
            use_defaults: true,
            meaning: "matches all descendants of any dir containing 'watchlist' at any depth (once per file even for nested matches like 'watchlist_outer/watchlist_inner/'); prevents standalone files named '*watchlist*'",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "my_watchlist_dir/inside.cpp",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "dir wildcard plus direct .go children",
            raw: "**/*watchlist*/*.go",
            use_defaults: true,
            meaning: "matches '.go' files that are direct children of any '*watchlist*' dir (incl. inner 'watchlist_inner/deep_file.go'); prevents deeper non-direct descendants like 'watchlist/nested/deep.go' and non-.go files",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "watchlist/helper.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "dir wildcard plus any .go descendant",
            raw: "**/*watchlist*/**/*.go",
            use_defaults: true,
            meaning: "matches any '.go' file at any depth inside any '*watchlist*' dir; prevents non-.go files and files outside '*watchlist*' dirs",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "dir wildcard plus recursive suffix file wildcard",
            raw: "**/*watchlist*/**/*_test.cpp",
            use_defaults: true,
            meaning: "combines dir wildcard, recursive '**', and suffix wildcard; matches only '*_test.cpp' inside a '*watchlist*' dir, preventing 'a/b/c/watchlist_deep_test.cpp' and non-test files",
            expected: &["a/watchlist_outer/nested_dir/wl_test.cpp"],
        },
        Case {
            name: "recursive file prefix-only glob",
            raw: "**/watchlist*",
            use_defaults: true,
            meaning: "matches files whose basename starts with 'watchlist' at any depth; prevents prefixed names like 'my_watchlist' or '.watchlist' and files inside 'watchlist/' not starting with 'watchlist'",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "exact/watchlist",
                "my dir/watchlist item.cpp",
                "src/sub/watchlist_store.go",
                "watchlist.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "recursive file suffix-only glob",
            raw: "**/*watchlist",
            use_defaults: true,
            meaning: "matches files whose basename ends with 'watchlist' at any depth; prevents files with extra suffixes like 'watchlist.go' or 'my_watchlist_item.go'",
            expected: &[
                ".watchlist",
                "exact/watchlist",
                "my_watchlist",
                "src/sub/my_watchlist",
            ],
        },
        Case {
            name: "recursive dir prefix-only glob",
            raw: "**/watchlist*/",
            use_defaults: true,
            meaning: "matches descendants of any dir whose name starts with 'watchlist'; prevents prefixed dirs like 'a/my_watchlist/' and 'my_watchlist_dir/'",
            expected: &[
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "recursive dir suffix-only glob",
            raw: "**/*watchlist/",
            use_defaults: true,
            meaning: "matches descendants of any dir whose name ends with 'watchlist'; prevents dirs with extra suffixes like 'my_watchlist_dir/' and 'a/watchlist_outer/'",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "recursive cpp test files respect default ignores",
            raw: "**/*_test.cpp",
            use_defaults: true,
            meaning: "matches only files ending in '_test.cpp' across the tree; prevents dirs named 'fake_test.cpp/', '.h'/'.bak_keep' extensions, and default-ignored dirs (build/, target/, node_modules/)",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "gen/top_test.cpp",
                "root_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "multi glob direct children of any gen dir",
            raw: "**/gen/*.cpp",
            use_defaults: true,
            meaning: "matches '.cpp' files directly inside any 'gen' dir (0-deep, 1-deep, 3-deep, and nested 'gen/gen/' or 'gen/sub/gen/'); prevents deeper children like 'gen/sub/child.cpp', '.h' files, and lookalikes 'mygen/'/'gen_extra/'/'a/gen.cpp'",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/keep_test.cpp",
                "gen/gen/inner.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top_test.cpp",
            ],
        },
        Case {
            name: "multi glob any descendant of any gen dir",
            raw: "**/gen/**/*.cpp",
            use_defaults: true,
            meaning: "matches any '.cpp' descendant of any 'gen' dir (direct or arbitrarily nested, deduplicated inside 'gen/gen/'); prevents non-.cpp files, lookalike dirs, and default-ignored 'build/gen/'",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/inner.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top_test.cpp",
            ],
        },
        Case {
            name: "multi glob brace alternation inside any gen dir",
            raw: "**/gen/**/*.{cpp,h}",
            use_defaults: true,
            meaning: "matches '.cpp' or '.h' descendants of any 'gen' dir using brace alternation; prevents files outside 'gen/' and default-ignored 'build/gen/'",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/direct.h",
                "a/gen/keep_test.cpp",
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/inner.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top.h",
                "gen/top_test.cpp",
            ],
        },
        Case {
            name: "multi glob direct files of any gen dir (any extension)",
            raw: "**/gen/*",
            use_defaults: true,
            meaning: "matches direct child files of any extension inside any 'gen' dir (incl. '.h'); prevents deeper subdir contents like 'gen/sub/child.cpp' and 'gen/gen/sub/too_deep.cpp'",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/direct.h",
                "a/gen/keep_test.cpp",
                "gen/gen/inner.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top.h",
                "gen/top_test.cpp",
            ],
        },
        Case {
            name: "multi glob any descendant file of any gen dir (any extension)",
            raw: "**/gen/**",
            use_defaults: true,
            meaning: "matches every non-ignored descendant file of any extension inside any 'gen' dir; prevents files outside 'gen/' and default-ignored 'build/gen/'",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/direct.h",
                "a/gen/keep_test.cpp",
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/inner.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top.h",
                "gen/top_test.cpp",
            ],
        },
        Case {
            name: "multi glob direct subdirs of any gen dir",
            raw: "**/gen/*/",
            use_defaults: true,
            meaning: "matches all descendants inside any direct subdirectory of any 'gen' dir (incl. nested 'gen/gen/'); prevents direct files sitting directly in 'gen/'",
            expected: &[
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/inner.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
                "gen/sub/gen/inner2.cpp",
            ],
        },
        Case {
            name: "single-segment dir wildcard enforces exact depth",
            raw: "a/*/*.cpp",
            use_defaults: true,
            meaning: "single '*' matches exactly one directory level under 'a/'; prevents shallower 'a/gen.cpp' and deeper 'a/b/sub/nested_b.cpp' or 'a/x/b/direct_xb.cpp'",
            expected: &[
                "a/b/direct_b.cpp",
                "a/gen/direct.cpp",
                "a/gen/keep_test.cpp",
                "a/gen_extra/false_positive.cpp",
                "a/mygen/false_positive.cpp",
                "a/x/other.cpp",
            ],
        },
        Case {
            name: "multi segment glob anchored under a/",
            raw: "a/**/b/*.cpp",
            use_defaults: true,
            meaning: "matches direct '.cpp' children of any 'b' dir under 'a/'; prevents 'a/b/sub/*.cpp' and 'b' outside 'a/'",
            expected: &["a/b/direct_b.cpp", "a/x/b/direct_xb.cpp"],
        },
        Case {
            name: "double recursive glob anchored under a/",
            raw: "a/**/b/**/*.cpp",
            use_defaults: true,
            meaning: "matches any '.cpp' descendant of any 'b' dir under 'a/' (at any depth before and after 'b'); prevents non-.cpp files and files outside 'a/**/b/'",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/b/c/watchlist_deep_test.cpp",
                "a/b/direct_b.cpp",
                "a/b/sub/nested_b.cpp",
                "a/x/b/direct_xb.cpp",
                "a/x/y/b/sub/deep_xyb.cpp",
            ],
        },
        Case {
            name: "single segment glob matches root only",
            raw: "*.cpp",
            use_defaults: true,
            meaning: "matches only root-level '.cpp' files (incl. '!important.cpp'); prevents recursion into subdirs and skips symlinks",
            expected: &[
                "!important.cpp",
                "file1.cpp",
                "file10.cpp",
                "file2.cpp",
                "file3.cpp",
                "fileA.cpp",
                "root.cpp",
                "root_test.cpp",
            ],
        },
        Case {
            name: "anchored root gen direct children",
            raw: "gen/*.cpp",
            use_defaults: true,
            meaning: "matches only direct '.cpp' children of top-level 'gen/'; prevents 'a/gen/*.cpp' and 'gen/sub/*.cpp'",
            expected: &["gen/top.cpp", "gen/top_test.cpp"],
        },
        Case {
            name: "anchored root gen all descendants",
            raw: "gen/**/*.cpp",
            use_defaults: true,
            meaning: "matches all '.cpp' descendants of top-level 'gen/'; prevents 'a/gen/*' and non-.cpp files",
            expected: &[
                "gen/gen/inner.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top_test.cpp",
            ],
        },
        Case {
            name: "single char wildcard question mark",
            raw: "src/file?.cpp",
            use_defaults: true,
            meaning: "'?' matches exactly one char in 'src/file?.cpp'; prevents two-char 'src/file10.cpp' and root 'file1.cpp'",
            expected: &["src/file1.cpp", "src/file2.cpp", "src/file3.cpp"],
        },
        Case {
            name: "bracket character class",
            raw: "**/file[12].cpp",
            use_defaults: true,
            meaning: "'[12]' matches only '1' or '2' at any depth; prevents 'file3.cpp', 'file10.cpp', and 'fileA.cpp'",
            expected: &["file1.cpp", "file2.cpp", "src/file1.cpp", "src/file2.cpp"],
        },
        Case {
            name: "negated bracket character class",
            raw: "**/file[!1].cpp",
            use_defaults: true,
            meaning: "'[!1]' matches any single char except '1'; prevents 'file1.cpp' and two-char 'file10.cpp'",
            expected: &[
                "file2.cpp",
                "file3.cpp",
                "fileA.cpp",
                "src/file2.cpp",
                "src/file3.cpp",
            ],
        },
        Case {
            name: "literal filename starting with '!' (gitignore negation char)",
            raw: "!important*.cpp",
            use_defaults: true,
            meaning: "escapes leading '!' so gitignore matches literal '!important.cpp' instead of treating the pattern as a negation rule",
            expected: &["!important.cpp"],
        },
        Case {
            name: "literal filename starting with '#' (gitignore comment char)",
            raw: "#temp*.txt",
            use_defaults: true,
            meaning: "escapes leading '#' so gitignore matches literal '#temp.txt' instead of dropping the pattern as a comment line",
            expected: &["#temp.txt"],
        },
        Case {
            name: "spaces in directory and file names",
            raw: "my dir/*watchlist*",
            use_defaults: true,
            meaning: "preserves spaces in both concrete walk_root and glob segment to match 'my dir/watchlist item.cpp'",
            expected: &["my dir/watchlist item.cpp"],
        },
        Case {
            name: "leading dot-slash normalized cleanly",
            raw: "./src/**/*_test.cpp",
            use_defaults: true,
            meaning: "strips leading './' during walk_root resolution while matching '*_test.cpp' under 'src/'",
            expected: &[
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "no matches returns empty",
            raw: "**/*does_not_exist*",
            use_defaults: true,
            meaning: "valid glob with zero matching files returns empty list without error",
            expected: &[],
        },
        Case {
            name: "nonexistent walk root returns empty",
            raw: "nonexistent/**/*.cpp",
            use_defaults: true,
            meaning: "missing concrete directory prefix returns empty list without error",
            expected: &[],
        },
        Case {
            name: "without default ignores includes build and target",
            raw: "**/*_test.cpp",
            use_defaults: false,
            meaning: "confirms default ignores (not the glob itself) are what exclude build/, target/, and node_modules/",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "build/built_test.cpp",
                "build/keep_test.cpp",
                "gen/top_test.cpp",
                "node_modules/pkg/nm_test.cpp",
                "root_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
                "target/target_test.cpp",
            ],
        },
    ];

    for c in cases {
        let mut ignore_patterns = if c.use_defaults {
            DEFAULT_IGNORE_PATTERNS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        ignore_patterns.sort();

        let cfg = YekConfig {
            input_paths: vec![format!("{root_str}/{}", c.raw)],
            ignore_patterns,
            stream: true,
            ..YekConfig::default()
        };

        let (_, files) = serialize_repo(&cfg)
            .unwrap_or_else(|e| panic!("case '{}' ({}) failed: {e}", c.name, c.meaning));
        let actual = rel_paths_from_serialize(root, &files);
        assert_exact_set(c.name, c.meaning, actual, c.expected);
    }
}

#[test]
fn test_serialize_repo_ignore_priority_over_globs_table() {
    let dir = build_fixture();
    let root = dir.path();
    let root_str = root.to_string_lossy().replace('\\', "/");

    // Add root and nested .gitignore entries
    create_file(root, ".gitignore", "root_test.cpp\n");
    create_file(root, "watchlist/.gitignore", "helper.go\n");

    struct Case<'a> {
        name: &'a str,
        raw: &'a str,
        extra_ignores: &'a [&'a str],
        unignores: &'a [&'a str],
        meaning: &'a str,
        expected: &'a [&'a str],
    }

    let cases = [
        Case {
            name: "gitignore excludes matching file from glob",
            raw: "**/*_test.cpp",
            extra_ignores: &[],
            unignores: &[],
            meaning: "root '.gitignore' entry 'root_test.cpp' takes priority over include glob '**/*_test.cpp'",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "gen/top_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "nested gitignore excludes file inside matched dir glob",
            raw: "**/*watchlist*/",
            extra_ignores: &[],
            unignores: &[],
            meaning: "nested 'watchlist/.gitignore' excluding 'helper.go' still wins inside matched dir glob '**/*watchlist*/'",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "my_watchlist_dir/inside.cpp",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "ignore pattern with globstar excludes subtree",
            raw: "**/*_test.cpp",
            extra_ignores: &["**/gen/**"],
            unignores: &[],
            meaning: "ignore '**/gen/**' strips all tests under any 'gen/' dir while keeping non-gen tests",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "ignore pattern dir-only excludes matching dirs",
            raw: "**/*_test.cpp",
            extra_ignores: &["**/gen/"],
            unignores: &[],
            meaning: "dir-only ignore '**/gen/' prevents any descendant inside any 'gen/' dir from being emitted",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "multi glob include minus direct-child ignore keeps only nested",
            raw: "**/gen/**/*.cpp",
            extra_ignores: &["**/gen/*.cpp"],
            unignores: &[],
            meaning: "includes all '.cpp' descendants under any 'gen/' dir, then excludes direct children of any 'gen/' dir (incl. 'gen/gen/inner.cpp' and 'gen/sub/gen/inner2.cpp'), leaving only nested subdir files",
            expected: &[
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
            ],
        },
        Case {
            name: "unignore overrides custom ignore pattern",
            raw: "**/*_test.cpp",
            extra_ignores: &["**/gen/**"],
            unignores: &["a/gen/keep_test.cpp"],
            meaning: "unignore '!a/gen/keep_test.cpp' re-includes a single file excluded by custom ignore '**/gen/**'",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "unignore overrides default build ignore",
            raw: "**/*_test.cpp",
            extra_ignores: &[],
            unignores: &["build/keep_test.cpp"],
            meaning: "unignore '!build/keep_test.cpp' overrides default 'build/**' ignore while keeping 'build/built_test.cpp' ignored",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "build/keep_test.cpp",
                "gen/top_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "ignore pattern filters matched dir glob",
            raw: "**/*watchlist*/",
            extra_ignores: &["**/*inner*", "my_watchlist_dir/"],
            unignores: &[],
            meaning: "combines substring ignore '**/*inner*' and dir-only ignore 'my_watchlist_dir/' to carve out subtrees from '**/*watchlist*/'",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "a/watchlist_outer/other.go",
                "a/watchlist_prefix/prefix_dir.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
        },
        Case {
            name: "multiple ignore patterns combined with multiple unignores",
            raw: "**/*_test.cpp",
            extra_ignores: &["**/gen/**", "**/sub/**"],
            unignores: &["a/gen/keep_test.cpp", "src/sub/bar_test.cpp"],
            meaning: "multiple ignores remove both gen/ and sub/ subtrees; multiple unignores re-include exactly the two listed files",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
            ],
        },
        Case {
            name: "single explicit file respects basename ignore pattern",
            raw: "src/foo_test.cpp",
            extra_ignores: &["foo_test.cpp"],
            unignores: &[],
            meaning: "explicit single file input still obeys ignore rules matching its basename",
            expected: &[],
        },
    ];

    for c in cases {
        let mut ignore_patterns: Vec<String> = DEFAULT_IGNORE_PATTERNS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        ignore_patterns.extend(c.extra_ignores.iter().map(|s| (*s).to_string()));
        ignore_patterns.extend(c.unignores.iter().map(|s| format!("!{s}")));

        let cfg = YekConfig {
            input_paths: vec![format!("{root_str}/{}", c.raw)],
            ignore_patterns,
            stream: true,
            ..YekConfig::default()
        };

        let (_, files) = serialize_repo(&cfg)
            .unwrap_or_else(|e| panic!("case '{}' ({}) failed: {e}", c.name, c.meaning));
        let actual = rel_paths_from_serialize(root, &files);
        assert_exact_set(c.name, c.meaning, actual, c.expected);
    }
}

#[test]
fn test_cli_recursive_globs_table() {
    let dir = build_fixture();
    let root = dir.path();

    struct CliCase<'a> {
        name: &'a str,
        args: &'a [&'a str],
        meaning: &'a str,
        expected: &'a [&'a str],
        forbid_stderr: Option<&'a str>,
    }

    let cases = [
        CliCase {
            name: "cli **/*watchlist*",
            args: &["--no-config", "**/*watchlist*"],
            meaning: "matches files only containing 'watchlist' anywhere; excludes unrelated files in '*watchlist*/' dirs, binaries, and symlinks",
            expected: &[
                ".hidden/hidden_watchlist.rs",
                ".watchlist",
                "a/b/c/watchlist_deep_test.cpp",
                "exact/watchlist",
                "my dir/watchlist item.cpp",
                "my_watchlist",
                "my_watchlist_item.go",
                "scripts/run_watchlist.sh",
                "src/sub/my_watchlist",
                "src/sub/my_watchlist_view.cpp",
                "src/sub/watchlist_store.go",
                "watchlist.go",
                "watchlist/watchlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli **/*watchlist*/",
            args: &["--no-config", "**/*watchlist*/"],
            meaning: "matches all files inside any '*watchlist*' directory (nested dirs deduplicated); excludes standalone files named '*watchlist*'",
            expected: &[
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "my_watchlist_dir/inside.cpp",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli **/*_test.cpp",
            args: &["--no-config", "**/*_test.cpp"],
            meaning: "matches all '*_test.cpp' files across the tree, respecting default ignores",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "gen/top_test.cpp",
                "root_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli **/gen/*.cpp",
            args: &["--no-config", "**/gen/*.cpp"],
            meaning: "direct '.cpp' children of any 'gen/' dir (incl. nested 'gen/gen/'); prevents deeper children and lookalikes",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/keep_test.cpp",
                "gen/gen/inner.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top_test.cpp",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli **/gen/**/*.cpp",
            args: &["--no-config", "**/gen/**/*.cpp"],
            meaning: "all '.cpp' descendants of any 'gen/' dir at any depth",
            expected: &[
                "a/b/c/gen/deep_direct.cpp",
                "a/gen/direct.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/inner.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
                "gen/sub/gen/inner2.cpp",
                "gen/top.cpp",
                "gen/top_test.cpp",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli multiple disjoint globs",
            args: &["--no-config", "**/*watchlist*", "a/**/b/*.cpp"],
            meaning: "passing multiple glob arguments combines matches from each pattern under a shared base dir",
            expected: &[
                ".hidden/hidden_watchlist.rs",
                ".watchlist",
                "a/b/c/watchlist_deep_test.cpp",
                "a/b/direct_b.cpp",
                "a/x/b/direct_xb.cpp",
                "exact/watchlist",
                "my dir/watchlist item.cpp",
                "my_watchlist",
                "my_watchlist_item.go",
                "scripts/run_watchlist.sh",
                "src/sub/my_watchlist",
                "src/sub/my_watchlist_view.cpp",
                "src/sub/watchlist_store.go",
                "watchlist.go",
                "watchlist/watchlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli multiple overlapping globs are deduplicated",
            args: &["--no-config", "**/*watchlist*", "**/*watchlist*/"],
            meaning: "overlapping globs both match 'watchlist/watchlist.go', which must appear only once in output",
            expected: &[
                ".hidden/hidden_watchlist.rs",
                ".watchlist",
                "a/b/c/watchlist_deep_test.cpp",
                "a/my_watchlist/suffix_dir.go",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "a/watchlist_outer/other.go",
                "a/watchlist_outer/watchlist_inner/deep_file.go",
                "a/watchlist_prefix/prefix_dir.go",
                "exact/watchlist",
                "my dir/watchlist item.cpp",
                "my_watchlist",
                "my_watchlist_dir/inside.cpp",
                "my_watchlist_item.go",
                "scripts/run_watchlist.sh",
                "src/sub/my_watchlist",
                "src/sub/my_watchlist_view.cpp",
                "src/sub/watchlist_store.go",
                "watchlist.go",
                "watchlist/helper.go",
                "watchlist/nested/deep.go",
                "watchlist/watchlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli ignore-patterns overrides **/*_test.cpp",
            args: &["--no-config", "**/*_test.cpp", "--ignore-patterns", "**/gen/"],
            meaning: "dir-only ignore '**/gen/' takes priority over '**/*_test.cpp'",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "root_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli multi glob minus direct-child ignore",
            args: &[
                "--no-config",
                "**/gen/**/*.cpp",
                "--ignore-patterns",
                "**/gen/*.cpp",
            ],
            meaning: "subtracting direct children '**/gen/*.cpp' from '**/gen/**/*.cpp' leaves only nested subdir descendants",
            expected: &[
                "a/gen/sub/deep/very_nested.cpp",
                "a/gen/sub/nested.cpp",
                "a/gen/sub/nested_test.cpp",
                "gen/gen/sub/too_deep.cpp",
                "gen/sub/child.cpp",
                "gen/sub/deep/grandchild.cpp",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli unignore overrides ignore-patterns",
            args: &[
                "--no-config",
                "**/*_test.cpp",
                "--ignore-patterns",
                "**/gen/**",
                "--unignore-patterns",
                "a/gen/keep_test.cpp",
            ],
            meaning: "--unignore-patterns re-includes a file excluded by --ignore-patterns",
            expected: &[
                "a/b/c/watchlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/watchlist_outer/nested_dir/wl_test.cpp",
                "root_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli glob rooted inside default-ignored build/ dir stays ignored",
            args: &["--no-config", "build/**/*_test.cpp"],
            meaning: "regression test for resolve_ignore_root: default ignore 'build/**' must still apply even when walk_root is narrowed to 'build/'",
            expected: &[],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli glob rooted inside default-ignored build/ dir with unignore",
            args: &[
                "--no-config",
                "build/**/*_test.cpp",
                "--unignore-patterns",
                "build/keep_test.cpp",
            ],
            meaning: "when walk_root is 'build/', unignore '!build/keep_test.cpp' still re-includes only that file while keeping 'build/built_test.cpp' ignored",
            expected: &["build/keep_test.cpp"],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli glob rooted inside --ignore-patterns subdir stays ignored",
            args: &[
                "--no-config",
                "src/sub/**/*_test.cpp",
                "--ignore-patterns",
                "src/sub/",
            ],
            meaning: "regression test for resolve_ignore_root: repo-relative '--ignore-patterns src/sub/' must apply even when walk_root is 'src/sub/'",
            expected: &[],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli single explicit file respects repo-relative ignore pattern",
            args: &[
                "--no-config",
                "src/foo_test.cpp",
                "--ignore-patterns",
                "src/foo_test.cpp",
            ],
            meaning: "explicit single file matches repo-relative ignore pattern evaluated from cwd",
            expected: &[],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli single explicit file respects default build ignore",
            args: &["--no-config", "build/keep_test.cpp"],
            meaning: "explicit single file inside default-ignored 'build/' stays excluded",
            expected: &[],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli single explicit file respects unignore over default ignore",
            args: &[
                "--no-config",
                "build/keep_test.cpp",
                "--unignore-patterns",
                "build/keep_test.cpp",
            ],
            meaning: "explicit single file inside 'build/' is included when unignored (single-file header is relative to parent dir 'build/')",
            expected: &["keep_test.cpp"],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli literal '!' filename via glob",
            args: &["--no-config", "!important*.cpp"],
            meaning: "leading '!' is escaped from gitignore negation so literal '!important.cpp' matches",
            expected: &["!important.cpp"],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli literal '#' filename via glob",
            args: &["--no-config", "#temp*.txt"],
            meaning: "leading '#' is escaped from gitignore comment syntax so literal '#temp.txt' matches",
            expected: &["#temp.txt"],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli bracket glob produces no nonexistent warning",
            args: &["--no-config", "**/file[12].cpp"],
            meaning: "'[12]' bracket glob is recognized as a glob and matches only file1.cpp/file2.cpp",
            expected: &["file1.cpp", "file2.cpp", "src/file1.cpp", "src/file2.cpp"],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli nonexistent recursive glob produces no warning and empty output",
            args: &["--no-config", "nonexistent/**/*.cpp"],
            meaning: "missing concrete walk_root emits no 'does not exist' warning and outputs nothing",
            expected: &[],
            forbid_stderr: Some("does not exist"),
        },
    ];

    for c in cases {
        let output = Command::cargo_bin("yek")
            .expect("yek binary not found")
            .current_dir(root)
            .args(c.args)
            .output()
            .expect("failed to execute yek");

        let stdout = String::from_utf8(output.stdout).expect("invalid utf8 stdout");
        let stderr = String::from_utf8(output.stderr).expect("invalid utf8 stderr");

        assert!(
            output.status.success(),
            "case '{}' ({}) failed with status {:?}\nstderr: {stderr}\nstdout: {stdout}",
            c.name,
            c.meaning,
            output.status
        );

        if let Some(forbidden) = c.forbid_stderr {
            assert!(
                !stderr.contains(forbidden),
                "case '{}' ({}) unexpectedly printed '{forbidden}' to stderr:\n{stderr}",
                c.name,
                c.meaning
            );
        }

        assert_exact_set(c.name, c.meaning, extract_cli_headers(&stdout), c.expected);
    }
}

#[test]
fn test_globstar_all_and_dir_only() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for rel in ["root.txt", "sub/a.txt", "sub/deep/b.txt", "build/ignored.txt"] {
        create_file(root, rel, rel);
    }

    let cases = [
        (
            "**",
            "matches every non-ignored file at root and any depth; excludes default-ignored 'build/'",
            &["root.txt", "sub/a.txt", "sub/deep/b.txt"][..],
        ),
        (
            "**/",
            "matches every file inside any subdirectory; excludes root-level 'root.txt' and default-ignored 'build/'",
            &["sub/a.txt", "sub/deep/b.txt"][..],
        ),
    ];

    for (raw, meaning, expected) in cases {
        let output = Command::cargo_bin("yek")
            .expect("yek binary not found")
            .current_dir(root)
            .args(["--no-config", raw])
            .output()
            .expect("failed to execute yek");
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_exact_set(raw, meaning, extract_cli_headers(&stdout), expected);
    }
}

#[test]
fn test_glob_inside_git_repo_from_outside_cwd() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path();
    fs::create_dir(repo.join(".git")).unwrap();
    create_file(repo, "build/built_test.cpp", "built");
    create_file(repo, "build/keep_test.cpp", "keep");
    create_file(repo, "src/ok_test.cpp", "ok");

    let mut ignore_patterns: Vec<String> = DEFAULT_IGNORE_PATTERNS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    ignore_patterns.push("!build/keep_test.cpp".to_string());

    let cfg = YekConfig {
        input_paths: vec![format!(
            "{}/build/**/*_test.cpp",
            repo.to_string_lossy().replace('\\', "/")
        )],
        ignore_patterns,
        stream: true,
        ..YekConfig::default()
    };

    let (_, files) = serialize_repo(&cfg).unwrap();
    assert_exact_set(
        "git repo ignore root from outside cwd",
        "finds enclosing '.git' root so default 'build/**' excludes 'built_test.cpp' while '!build/keep_test.cpp' keeps 'keep_test.cpp'",
        rel_paths_from_serialize(repo, &files),
        &["build/keep_test.cpp"],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_glob_case_sensitivity() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    create_file(root, "watchlist.go", "lower");
    create_file(root, "Watchlist.go", "upper");

    let output = Command::cargo_bin("yek")
        .expect("yek binary not found")
        .current_dir(root)
        .args(["--no-config", "**/*watchlist*"])
        .output()
        .expect("failed to execute yek");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_exact_set(
        "case sensitivity",
        "matches lowercase 'watchlist.go' and prevents matching uppercase 'Watchlist.go'",
        extract_cli_headers(&stdout),
        &["watchlist.go"],
    );
}

#[test]
fn test_invalid_include_glob_returns_error() {
    let dir = TempDir::new().unwrap();
    let cfg = YekConfig {
        input_paths: vec![format!("{}/[unclosed.cpp", dir.path().display())],
        stream: true,
        ..YekConfig::default()
    };
    assert!(serialize_repo(&cfg).is_err());
}
