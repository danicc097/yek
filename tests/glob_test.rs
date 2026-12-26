use assert_cmd::Command;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use yek::config::YekConfig;
use yek::defaults::DEFAULT_IGNORE_PATTERNS;
use yek::parallel::{is_glob_pattern, parse_glob_pattern};
use yek::priority::PriorityRule;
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
        "readlist.go",
        "my_readlist",
        "my_readlist_item.go",
        "file1.cpp",
        "file2.cpp",
        "file3.cpp",
        "file10.cpp",
        "fileA.cpp",
        ".readlist",
        // Filenames starting with gitignore special chars ('!' = negation, '#' = comment)
        "!important.cpp",
        "#temp.txt",
        // Exact filename with no prefix/suffix, inside a non-matching parent dir
        "exact/readlist",
        // readlist directories (nested and non-matching children)
        "readlist/helper.go",
        "readlist/readlist.go",
        "readlist/nested/deep.go",
        "my_readlist_dir/inside.cpp",
        "a/readlist_outer/other.go",
        "a/readlist_outer/nested_dir/wl_test.cpp",
        "a/readlist_outer/readlist_inner/deep_file.go",
        "a/my_readlist/suffix_dir.go",
        "a/readlist_prefix/prefix_dir.go",
        "a/b/c/readlist_deep_test.cpp",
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
        "src/sub/my_readlist_view.cpp",
        "src/sub/my_readlist",
        "src/sub/readlist_store.go",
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
        "my dir/readlist item.cpp",
        // Hidden directory
        ".hidden/hidden_readlist.rs",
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
    create_bytes(r, "a/readlist_bin.txt", &[0x00, 0x01, 0x02, 0x03]);
    create_bytes(r, "a/readlist.bin", b"fake bin ext");

    // Shebang files (still respect ignore rules consistently with .gitignore)
    create_file(r, "scripts/run_readlist.sh", "#!/bin/sh\necho ok\n");
    create_file(r, "scripts/other.sh", "#!/bin/sh\necho other\n");

    // Symlink matching `*readlist*` and `*.cpp` (must be skipped because follow_links(false))
    #[cfg(unix)]
    std::os::unix::fs::symlink(r.join("src/main.cpp"), r.join("readlist_link.cpp")).unwrap();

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
        .map(|p| p.trim_end_matches('\r').replace('\\', "/"))
        .collect()
}

fn run_cli(root: &Path, args: &[&str]) -> (Vec<String>, String) {
    let output = Command::cargo_bin("yek")
        .expect("yek binary not found")
        .current_dir(root)
        .args(args)
        .output()
        .expect("failed to execute yek");
    let stdout = String::from_utf8(output.stdout).expect("invalid utf8 stdout");
    let stderr = String::from_utf8(output.stderr).expect("invalid utf8 stderr");
    assert!(
        output.status.success(),
        "args={args:?} failed with {:?}\nstderr: {stderr}\nstdout: {stdout}",
        output.status
    );
    (extract_cli_headers(&stdout), stderr)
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
            raw: "**/*readlist*",
            expected: true,
            meaning: "recursive wildcard file glob -> detected as glob",
        },
        Case {
            raw: "**/*readlist*/",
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
        Case {
            raw: "src/{main,lib}.rs",
            expected: true,
            meaning: "leaf brace alternation without */?/[ -> still detected as glob so it expands instead of warning 'does not exist'",
        },
        Case {
            raw: "{src,lib}/*.cpp",
            expected: true,
            meaning: "prefix brace alternation -> detected as glob and split before '{src,lib}'",
        },
        Case {
            raw: "src/{a,b",
            expected: true,
            meaning: "unclosed brace containing comma -> detected as glob so glob validation reports an error instead of 'does not exist'",
        },
        Case {
            raw: "src/{a,{b,c}}.rs",
            expected: true,
            meaning: "nested brace alternation -> detected as glob",
        },
        Case {
            raw: "approot/**/*.{h,cpp}",
            expected: true,
            meaning: "concrete dir prefix with recursive brace extension glob -> detected as glob",
        },
        Case {
            raw: "approot/**/{*.h,*.cpp}",
            expected: true,
            meaning: "recursive glob with brace alternation over wildcard filenames -> detected as glob",
        },
        Case {
            raw: "src/file{bar}.rs",
            expected: false,
            meaning: "braces without comma -> not an alternation, treated as literal path",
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

    #[cfg(not(windows))]
    {
        // On Unix, backslash escapes metacharacters so literal filenames are not treated as globs.
        assert!(
            !is_glob_pattern(r"src/file\{a,b\}.rs"),
            "escaped braces on Unix must not be treated as alternation"
        );
        assert!(
            !is_glob_pattern(r"src/file\*.cpp"),
            "escaped '*' on Unix must not be treated as wildcard"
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
            raw: "*/",
            walk_root: ".",
            pattern: "/*/",
            is_dir_only: true,
            meaning: "single-segment '*/' matches every direct subdirectory and its descendants while excluding root-level standalone files",
        },
        Case {
            raw: "*/*",
            walk_root: ".",
            pattern: "*/*",
            is_dir_only: false,
            meaning: "two-segment '*/*' stays anchored to root, matching files at exact depth 2 only",
        },
        Case {
            raw: "*/gen/*.cpp",
            walk_root: ".",
            pattern: "*/gen/*.cpp",
            is_dir_only: false,
            meaning: "single '*' before 'gen' matches direct '.cpp' children of 'gen/' exactly one level below root",
        },
        Case {
            raw: "a/**",
            walk_root: "a",
            pattern: "/**",
            is_dir_only: false,
            meaning: "concrete prefix 'a' with '/**' matches every non-ignored file at any depth under 'a/'",
        },
        Case {
            raw: "**/gen",
            walk_root: ".",
            pattern: "**/gen",
            is_dir_only: false,
            meaning: "without a trailing slash, '**/gen' matches files literally named 'gen' rather than files inside a 'gen/' dir",
        },
        Case {
            raw: "*.txt",
            walk_root: ".",
            pattern: "/*.txt",
            is_dir_only: false,
            meaning: "single-segment '*.txt' is anchored to '.' as '/*.txt', preventing nested subdir/*.txt matches",
        },
        Case {
            raw: "readlist*",
            walk_root: ".",
            pattern: "/readlist*",
            is_dir_only: false,
            meaning: "root-only prefix match on filenames starting with 'readlist'; prevents nested or prefixed names from matching",
        },
        Case {
            raw: "readlist*/",
            walk_root: ".",
            pattern: "/readlist*/",
            is_dir_only: true,
            meaning: "root-only dir prefix match; includes files inside root dirs starting with 'readlist', prevents standalone files and nested dirs",
        },
        Case {
            raw: "**/*readlist*",
            walk_root: ".",
            pattern: "**/*readlist*",
            is_dir_only: false,
            meaning: "recursive substring file glob; matches any file whose name contains 'readlist' at any depth, prevents unrelated files inside matching dirs",
        },
        Case {
            raw: "**/*readlist*/",
            walk_root: ".",
            pattern: "**/*readlist*/",
            is_dir_only: true,
            meaning: "recursive substring dir glob; matches all descendants of any dir containing 'readlist', prevents standalone files from matching",
        },
        Case {
            raw: "**/*readlist*///",
            walk_root: ".",
            pattern: "**/*readlist*/",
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
            raw: "a/**/b//*.cpp",
            walk_root: "a",
            pattern: "**/b/*.cpp",
            is_dir_only: false,
            meaning: "repeated slashes inside pattern segments are collapsed cleanly instead of leaking '//' to globset",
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
            raw: "src/*readlist*/",
            walk_root: "src",
            pattern: "/*readlist*/",
            is_dir_only: true,
            meaning: "anchored dir glob inside 'src', matching descendants of direct 'src/*readlist*/' subdirs only",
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
        Case {
            raw: "{src,lib}/*.cpp",
            walk_root: ".",
            pattern: "{src,lib}/*.cpp",
            is_dir_only: false,
            meaning: "splits before prefix brace segment so walk_root is '.' instead of nonexistent literal '{src,lib}'",
        },
        Case {
            raw: "src/{main,lib}.rs",
            walk_root: "src",
            pattern: "/{main,lib}.rs",
            is_dir_only: false,
            meaning: "anchors single-segment leaf brace alternation inside 'src' so it matches direct children only",
        },
        Case {
            raw: "{src,lib}/",
            walk_root: ".",
            pattern: "/{src,lib}/",
            is_dir_only: true,
            meaning: "prefix brace directory glob preserves dir-only semantics across alternating root directories",
        },
        Case {
            raw: "src/{a/b,c/d}.rs",
            walk_root: "src",
            pattern: "{a/b,c/d}.rs",
            is_dir_only: false,
            meaning: "brace alternation spanning slashes stays in the relative pattern rooted at 'src'",
        },
        Case {
            raw: "approot/**/*.{h,cpp}",
            walk_root: "approot",
            pattern: "**/*.{h,cpp}",
            is_dir_only: false,
            meaning: "narrows walk_root to 'approot' while keeping recursive brace extension glob relative",
        },
        Case {
            raw: "approot/**/*.cpp",
            walk_root: "approot",
            pattern: "**/*.cpp",
            is_dir_only: false,
            meaning: "preserves recursive globstar '**' intact instead of collapsing to '*/*'",
        },
        Case {
            raw: "approot/*/*.cpp",
            walk_root: "approot",
            pattern: "*/*.cpp",
            is_dir_only: false,
            meaning: "single '*' matches exact depth 2 under 'approot/' only, distinct from '**/*.cpp'",
        },
        Case {
            raw: "approot/*.cpp",
            walk_root: "approot",
            pattern: "/*.cpp",
            is_dir_only: false,
            meaning: "anchors single-segment '*.cpp' to direct children of 'approot/' only",
        },
        Case {
            raw: "approot/*.{h,cpp}",
            walk_root: "approot",
            pattern: "/*.{h,cpp}",
            is_dir_only: false,
            meaning: "anchors single-segment brace extension glob to direct children of 'approot' only",
        },
        Case {
            raw: "{approot,libs}/**/*.{h,cpp}",
            walk_root: ".",
            pattern: "{approot,libs}/**/*.{h,cpp}",
            is_dir_only: false,
            meaning: "splits before leading brace dir alternation and keeps recursive brace extension intact",
        },
        Case {
            raw: "approot/{src,tests}/**/*.{h,cpp}",
            walk_root: "approot",
            pattern: "{src,tests}/**/*.{h,cpp}",
            is_dir_only: false,
            meaning: "narrows walk_root to 'approot' before nested brace dir alternation and recursive extension glob",
        },
        Case {
            raw: "approot/**/{*.h,*.cpp}",
            walk_root: "approot",
            pattern: "**/{*.h,*.cpp}",
            is_dir_only: false,
            meaning: "narrows walk_root to 'approot' while keeping recursive alternation of wildcard filenames",
        },
        Case {
            raw: "dir/*.cpp ",
            walk_root: "dir",
            pattern: "/*.cpp\\ ",
            is_dir_only: false,
            meaning: "escapes unescaped trailing space so gitignore parsing does not silently strip it",
        },
        Case {
            raw: r"dir/*.cpp\ ",
            walk_root: "dir",
            pattern: r"/*.cpp\ ",
            is_dir_only: false,
            meaning: "already-escaped trailing space is preserved without double-escaping",
        },
        Case {
            raw: r"dir/*.cpp\\ ",
            walk_root: "dir",
            pattern: r"/*.cpp\\\ ",
            is_dir_only: false,
            meaning: "literal backslash before trailing space (even backslash count) still escapes the space",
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
            raw: "**/*readlist*",
            use_defaults: true,
            meaning: "matches files at any depth whose filename contains 'readlist' (incl. dotfiles, spaces, shebang); prevents unrelated files inside '*readlist*/' dirs, binary files, and symlinks",
            expected: &[
                ".hidden/hidden_readlist.rs",
                ".readlist",
                "a/b/c/readlist_deep_test.cpp",
                "exact/readlist",
                "my dir/readlist item.cpp",
                "my_readlist",
                "my_readlist_item.go",
                "scripts/run_readlist.sh",
                "src/sub/my_readlist",
                "src/sub/my_readlist_view.cpp",
                "src/sub/readlist_store.go",
                "readlist.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "root-only file glob with prefix and suffix",
            raw: "*readlist*",
            use_defaults: true,
            meaning: "matches only root-level files containing 'readlist'; prevents nested files, files inside 'readlist/' dirs, and symlinks",
            expected: &[
                ".readlist",
                "my_readlist",
                "my_readlist_item.go",
                "readlist.go",
            ],
        },
        Case {
            name: "root-only dir glob with prefix and suffix",
            raw: "*readlist*/",
            use_defaults: true,
            meaning: "matches all descendants of root-level dirs containing 'readlist'; prevents root standalone files and nested matching dirs like 'a/my_readlist/'",
            expected: &[
                "my_readlist_dir/inside.cpp",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "recursive dir glob includes nested dirs without standalone files or duplicates",
            raw: "**/*readlist*/",
            use_defaults: true,
            meaning: "matches all descendants of any dir containing 'readlist' at any depth (once per file even for nested matches like 'readlist_outer/readlist_inner/'); prevents standalone files named '*readlist*'",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "my_readlist_dir/inside.cpp",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "dir wildcard plus direct .go children",
            raw: "**/*readlist*/*.go",
            use_defaults: true,
            meaning: "matches '.go' files that are direct children of any '*readlist*' dir (incl. inner 'readlist_inner/deep_file.go'); prevents deeper non-direct descendants like 'readlist/nested/deep.go' and non-.go files",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "readlist/helper.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "dir wildcard plus any .go descendant",
            raw: "**/*readlist*/**/*.go",
            use_defaults: true,
            meaning: "matches any '.go' file at any depth inside any '*readlist*' dir; prevents non-.go files and files outside '*readlist*' dirs",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "dir wildcard plus recursive suffix file wildcard",
            raw: "**/*readlist*/**/*_test.cpp",
            use_defaults: true,
            meaning: "combines dir wildcard, recursive '**', and suffix wildcard; matches only '*_test.cpp' inside a '*readlist*' dir, preventing 'a/b/c/readlist_deep_test.cpp' and non-test files",
            expected: &["a/readlist_outer/nested_dir/wl_test.cpp"],
        },
        Case {
            name: "recursive file prefix-only glob",
            raw: "**/readlist*",
            use_defaults: true,
            meaning: "matches files whose basename starts with 'readlist' at any depth; prevents prefixed names like 'my_readlist' or '.readlist' and files inside 'readlist/' not starting with 'readlist'",
            expected: &[
                "a/b/c/readlist_deep_test.cpp",
                "exact/readlist",
                "my dir/readlist item.cpp",
                "src/sub/readlist_store.go",
                "readlist.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "recursive file suffix-only glob",
            raw: "**/*readlist",
            use_defaults: true,
            meaning: "matches files whose basename ends with 'readlist' at any depth; prevents files with extra suffixes like 'readlist.go' or 'my_readlist_item.go'",
            expected: &[
                ".readlist",
                "exact/readlist",
                "my_readlist",
                "src/sub/my_readlist",
            ],
        },
        Case {
            name: "recursive dir prefix-only glob",
            raw: "**/readlist*/",
            use_defaults: true,
            meaning: "matches descendants of any dir whose name starts with 'readlist'; prevents prefixed dirs like 'a/my_readlist/' and 'my_readlist_dir/'",
            expected: &[
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "recursive dir suffix-only glob",
            raw: "**/*readlist/",
            use_defaults: true,
            meaning: "matches descendants of any dir whose name ends with 'readlist'; prevents dirs with extra suffixes like 'my_readlist_dir/' and 'a/readlist_outer/'",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "recursive cpp test files respect default ignores",
            raw: "**/*_test.cpp",
            use_defaults: true,
            meaning: "matches only files ending in '_test.cpp' across the tree; prevents dirs named 'fake_test.cpp/', '.h'/'.bak_keep' extensions, and default-ignored dirs (build/, target/, node_modules/)",
            expected: &[
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
                "a/b/c/readlist_deep_test.cpp",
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
            raw: "my dir/*readlist*",
            use_defaults: true,
            meaning: "preserves spaces in both concrete walk_root and glob segment to match 'my dir/readlist item.cpp'",
            expected: &["my dir/readlist item.cpp"],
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
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
    create_file(root, "readlist/.gitignore", "helper.go\n");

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
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "gen/top_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "nested gitignore excludes file inside matched dir glob",
            raw: "**/*readlist*/",
            extra_ignores: &[],
            unignores: &[],
            meaning: "nested 'readlist/.gitignore' excluding 'helper.go' still wins inside matched dir glob '**/*readlist*/'",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "my_readlist_dir/inside.cpp",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "ignore pattern with globstar excludes subtree",
            raw: "**/*_test.cpp",
            extra_ignores: &["**/gen/**"],
            unignores: &[],
            meaning: "ignore '**/gen/**' strips all tests under any 'gen/' dir while keeping non-gen tests",
            expected: &[
                "a/b/c/readlist_deep_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
                "a/b/c/readlist_deep_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "build/keep_test.cpp",
                "gen/top_test.cpp",
                "src/foo_test.cpp",
                "src/sub/bar_test.cpp",
                "src/sub/deep/baz_test.cpp",
            ],
        },
        Case {
            name: "ignore pattern filters matched dir glob",
            raw: "**/*readlist*/",
            extra_ignores: &["**/*inner*", "my_readlist_dir/"],
            unignores: &[],
            meaning: "combines substring ignore '**/*inner*' and dir-only ignore 'my_readlist_dir/' to carve out subtrees from '**/*readlist*/'",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "a/readlist_outer/other.go",
                "a/readlist_prefix/prefix_dir.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
        },
        Case {
            name: "multiple ignore patterns combined with multiple unignores",
            raw: "**/*_test.cpp",
            extra_ignores: &["**/gen/**", "**/sub/**"],
            unignores: &["a/gen/keep_test.cpp", "src/sub/bar_test.cpp"],
            meaning: "multiple ignores remove both gen/ and sub/ subtrees; multiple unignores re-include exactly the two listed files",
            expected: &[
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
            name: "cli **/*readlist*",
            args: &["--no-config", "**/*readlist*"],
            meaning: "matches files only containing 'readlist' anywhere; excludes unrelated files in '*readlist*/' dirs, binaries, and symlinks",
            expected: &[
                ".hidden/hidden_readlist.rs",
                ".readlist",
                "a/b/c/readlist_deep_test.cpp",
                "exact/readlist",
                "my dir/readlist item.cpp",
                "my_readlist",
                "my_readlist_item.go",
                "scripts/run_readlist.sh",
                "src/sub/my_readlist",
                "src/sub/my_readlist_view.cpp",
                "src/sub/readlist_store.go",
                "readlist.go",
                "readlist/readlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli **/*readlist*/",
            args: &["--no-config", "**/*readlist*/"],
            meaning: "matches all files inside any '*readlist*' directory (nested dirs deduplicated); excludes standalone files named '*readlist*'",
            expected: &[
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "my_readlist_dir/inside.cpp",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli **/*_test.cpp",
            args: &["--no-config", "**/*_test.cpp"],
            meaning: "matches all '*_test.cpp' files across the tree, respecting default ignores",
            expected: &[
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/gen/sub/nested_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
            args: &["--no-config", "**/*readlist*", "a/**/b/*.cpp"],
            meaning: "passing multiple glob arguments combines matches from each pattern under a shared base dir",
            expected: &[
                ".hidden/hidden_readlist.rs",
                ".readlist",
                "a/b/c/readlist_deep_test.cpp",
                "a/b/direct_b.cpp",
                "a/x/b/direct_xb.cpp",
                "exact/readlist",
                "my dir/readlist item.cpp",
                "my_readlist",
                "my_readlist_item.go",
                "scripts/run_readlist.sh",
                "src/sub/my_readlist",
                "src/sub/my_readlist_view.cpp",
                "src/sub/readlist_store.go",
                "readlist.go",
                "readlist/readlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli multiple overlapping globs are deduplicated",
            args: &["--no-config", "**/*readlist*", "**/*readlist*/"],
            meaning: "overlapping globs both match 'readlist/readlist.go', which must appear only once in output",
            expected: &[
                ".hidden/hidden_readlist.rs",
                ".readlist",
                "a/b/c/readlist_deep_test.cpp",
                "a/my_readlist/suffix_dir.go",
                "a/readlist_outer/nested_dir/wl_test.cpp",
                "a/readlist_outer/other.go",
                "a/readlist_outer/readlist_inner/deep_file.go",
                "a/readlist_prefix/prefix_dir.go",
                "exact/readlist",
                "my dir/readlist item.cpp",
                "my_readlist",
                "my_readlist_dir/inside.cpp",
                "my_readlist_item.go",
                "scripts/run_readlist.sh",
                "src/sub/my_readlist",
                "src/sub/my_readlist_view.cpp",
                "src/sub/readlist_store.go",
                "readlist.go",
                "readlist/helper.go",
                "readlist/nested/deep.go",
                "readlist/readlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
        CliCase {
            name: "cli ignore-patterns overrides **/*_test.cpp",
            args: &["--no-config", "**/*_test.cpp", "--ignore-patterns", "**/gen/"],
            meaning: "dir-only ignore '**/gen/' takes priority over '**/*_test.cpp'",
            expected: &[
                "a/b/c/readlist_deep_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
                "a/b/c/readlist_deep_test.cpp",
                "a/gen/keep_test.cpp",
                "a/readlist_outer/nested_dir/wl_test.cpp",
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
            meaning: "regression test for resolve_ignore_roots: default ignore 'build/**' must still apply even when walk_root is narrowed to 'build/'",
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
            meaning: "regression test for resolve_ignore_roots: repo-relative '--ignore-patterns src/sub/' must apply even when walk_root is 'src/sub/'",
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
        CliCase {
            name: "cli shebang respects ignore-patterns",
            args: &["--no-config", "**/*readlist*", "--ignore-patterns", "scripts/"],
            meaning: "shebang script 'scripts/run_readlist.sh' obeys explicit '--ignore-patterns scripts/' consistently with '.gitignore'",
            expected: &[
                ".hidden/hidden_readlist.rs",
                ".readlist",
                "a/b/c/readlist_deep_test.cpp",
                "exact/readlist",
                "my dir/readlist item.cpp",
                "my_readlist",
                "my_readlist_item.go",
                "src/sub/my_readlist",
                "src/sub/my_readlist_view.cpp",
                "src/sub/readlist_store.go",
                "readlist.go",
                "readlist/readlist.go",
            ],
            forbid_stderr: Some("does not exist"),
        },
    ];

    for c in cases {
        let (headers, stderr) = run_cli(root, c.args);
        if let Some(forbidden) = c.forbid_stderr {
            assert!(
                !stderr.contains(forbidden),
                "case '{}' ({}) unexpectedly printed '{forbidden}' to stderr:\n{stderr}",
                c.name,
                c.meaning
            );
        }
        assert_exact_set(c.name, c.meaning, headers, c.expected);
    }
}

#[test]
fn test_brace_alternation_end_to_end() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for rel in [
        "src/main.cpp",
        "src/util.cpp",
        "src/a.cpp",
        "src/b.cpp",
        "src/c.cpp",
        "lib/lib.cpp",
        "lib/sub/deep.cpp",
        "other/x.cpp",
        "readlist/w.go",
    ] {
        create_file(root, rel, rel);
    }

    let cases: &[(&str, &[&str], &str, &[&str])] = &[
        (
            "prefix brace",
            &["--no-config", "{src,lib}/*.cpp"],
            "expands prefix brace alternation before walking so direct '.cpp' children of 'src/' and 'lib/' match (excludes 'other/' and nested 'lib/sub/')",
            &["lib/lib.cpp", "src/a.cpp", "src/b.cpp", "src/c.cpp", "src/main.cpp", "src/util.cpp"],
        ),
        (
            "leaf brace only",
            &["--no-config", "src/{main,util}.cpp"],
            "recognizes brace alternation even without '*', '?', or '[' and emits no 'does not exist' warning",
            &["src/main.cpp", "src/util.cpp"],
        ),
        (
            "dir brace",
            &["--no-config", "{lib,readlist}/"],
            "directory-only brace alternation matches all descendants inside each listed directory",
            &["lib/lib.cpp", "lib/sub/deep.cpp", "readlist/w.go"],
        ),
        (
            "nested brace",
            &["--no-config", "src/{a,{b,c}}.cpp"],
            "supports nested brace alternation inside a concrete directory",
            &["src/a.cpp", "src/b.cpp", "src/c.cpp"],
        ),
    ];

    for &(name, args, meaning, expected) in cases {
        let (headers, stderr) = run_cli(root, args);
        assert!(
            !stderr.contains("does not exist"),
            "case '{name}' ({meaning}) unexpectedly warned 'does not exist': {stderr}"
        );
        assert_exact_set(name, meaning, headers, expected);
    }

    // Unclosed brace alternation must fail glob validation instead of silently returning empty.
    let bad_cfg = YekConfig {
        input_paths: vec![format!("{}/src/{{a,b", root.display())],
        stream: true,
        ..YekConfig::default()
    };
    assert!(serialize_repo(&bad_cfg).is_err());
}

#[test]
fn test_literal_paths_with_glob_metacharacters() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for rel in [
        "app/users/[id]/page.tsx",
        "app/users/[id]/layout.tsx",
        "app/users/i/decoy.tsx",
        "app/users/d/decoy.tsx",
        "my[proj]/src/main.cpp",
        "my1/src/decoy.cpp",
    ] {
        create_file(root, rel, rel);
    }

    let (h1, err1) = run_cli(root, &["--no-config", "app/users/[id]/page.tsx"]);
    assert!(!err1.contains("does not exist"));
    assert_exact_set(
        "literal file with brackets",
        "existing file containing '[id]' is treated literally instead of as a character class matching 'i' or 'd'",
        h1,
        &["page.tsx"],
    );

    let (h2, _) = run_cli(root, &["--no-config", "app/users/[id]/*.tsx"]);
    assert_exact_set(
        "dir with brackets + glob",
        "advances walk_root into existing literal directory 'app/users/[id]' so decoys 'i/' and 'd/' are excluded",
        h2,
        &["app/users/[id]/layout.tsx", "app/users/[id]/page.tsx"],
    );

    let abs_glob = format!("{}/my[proj]/src/*.cpp", root.to_string_lossy().replace('\\', "/"));
    let (h3, _) = run_cli(root, &["--no-config", &abs_glob]);
    assert_exact_set(
        "abs dir with brackets",
        "absolute path under an existing directory containing '[' advances walk_root past 'my[proj]' instead of matching 'my1/'",
        h3,
        &["my[proj]/src/main.cpp"],
    );
}

#[test]
fn test_parent_dir_traversal_globs() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    create_file(root, ".gitignore", "gitignored.cpp\n");
    for rel in [
        "root.cpp",
        "gitignored.cpp",
        "build/ignored.cpp",
        "sub/a.cpp",
        "sub/b.cpp",
    ] {
        create_file(root, rel, rel);
    }

    let (h1, _) = run_cli(&root.join("sub"), &["--no-config", "../*.cpp"]);
    assert_exact_set(
        "parent direct glob",
        "normalizes '..' to parent repo root so direct '.cpp' children obey root '.gitignore' (excluding 'gitignored.cpp')",
        h1,
        &["root.cpp"],
    );

    let (h2, _) = run_cli(&root.join("sub"), &["--no-config", "../**/*.cpp"]);
    assert_exact_set(
        "parent recursive glob keeps root ignores",
        "normalizes '..' before resolve_ignore_roots so default 'build/**' and root '.gitignore' still apply from inside 'sub/'",
        h2,
        &["root.cpp", "sub/a.cpp", "sub/b.cpp"],
    );

    let (h3, _) = run_cli(root, &["--no-config", "sub/../sub/*.cpp", "sub/*.cpp"]);
    assert_exact_set(
        "parent normalized dedup",
        "normalizes 'sub/../sub' to 'sub' so overlapping inputs produce identical rel_paths and deduplicate cleanly",
        h3,
        &["sub/a.cpp", "sub/b.cpp"],
    );

    let (h4, _) = run_cli(root, &["--no-config", "sub/../*.cpp"]);
    assert_exact_set(
        "sub/.. normalized rel_path",
        "emits 'root.cpp' instead of unnormalized 'sub/../root.cpp'",
        h4,
        &["root.cpp"],
    );
}

#[test]
fn test_nested_and_intermediate_gitignore() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    create_file(root, ".gitignore", "gitignored_dir/\n!allow_me.cpp\n");
    create_file(root, "src/gen/.gitignore", "/direct.cpp\n");
    create_file(root, "neg/.gitignore", "*.cpp\n");
    create_file(root, "neg/sub/.gitignore", "!/keep.cpp\n");
    create_file(root, "mid/.gitignore", "deep/skip.cpp\n");
    create_file(root, "dotignore/.ignore", "skipped.cpp\n");

    for rel in [
        "src/gen/direct.cpp",
        "src/gen/sub/direct.cpp",
        "neg/sub/keep.cpp",
        "neg/sub/drop.cpp",
        "neg/sub/inner/keep.cpp",
        "mid/deep/skip.cpp",
        "gitignored_dir/keep.cpp",
        "gitignored_dir/drop.cpp",
        "allow_me.cpp",
        "build/keep/a.cpp",
        "build/keep/sub/b.cpp",
        "build/drop.cpp",
        "dotignore/skipped.cpp",
        "dotignore/kept.cpp",
    ] {
        create_file(root, rel, rel);
    }

    let (h1, _) = run_cli(root, &["--no-config", "src/gen/**/*.cpp"]);
    assert_exact_set(
        "nested anchored ignore glob",
        "anchors '/direct.cpp' in 'src/gen/.gitignore' to 'src/gen/' (excludes direct child, keeps 'src/gen/sub/direct.cpp')",
        h1,
        &["src/gen/sub/direct.cpp"],
    );
    let (h2, _) = run_cli(root, &["--no-config", "src/gen/direct.cpp"]);
    assert_exact_set(
        "nested anchored ignore single file",
        "explicit single file 'src/gen/direct.cpp' obeys '/direct.cpp' anchored to 'src/gen/.gitignore'",
        h2,
        &[],
    );
    let (h3, _) = run_cli(root, &["--no-config", "src/gen/sub/direct.cpp"]);
    assert_exact_set(
        "nested anchored ignore keeps deeper",
        "explicit deeper file 'src/gen/sub/direct.cpp' is not matched by '/direct.cpp' in 'src/gen/.gitignore'",
        h3,
        &["direct.cpp"],
    );

    let (h4, _) = run_cli(root, &["--no-config", "neg/**/*.cpp"]);
    assert_exact_set(
        "nested negation overrides parent",
        "anchored negation '!/keep.cpp' in 'neg/sub/.gitignore' overrides parent 'neg/.gitignore' '*.cpp' for direct child only",
        h4,
        &["neg/sub/keep.cpp"],
    );

    let (h5, _) = run_cli(root, &["--no-config", "mid/deep/skip.cpp"]);
    assert_exact_set(
        "intermediate gitignore single file",
        "loads intermediate 'mid/.gitignore' when checking explicit single file 'mid/deep/skip.cpp'",
        h5,
        &[],
    );

    let (h6, _) = run_cli(
        root,
        &[
            "--no-config",
            "gitignored_dir/**/*.cpp",
            "--unignore-patterns",
            "gitignored_dir/keep.cpp",
        ],
    );
    assert_exact_set(
        "unignore overrides gitignore",
        "explicit '--unignore-patterns gitignored_dir/keep.cpp' takes precedence over '.gitignore' ignoring 'gitignored_dir/'",
        h6,
        &["gitignored_dir/keep.cpp"],
    );

    let (h7, _) = run_cli(
        root,
        &["--no-config", "allow_me.cpp", "--ignore-patterns", "allow_me.cpp"],
    );
    assert_exact_set(
        "CLI ignore overrides gitignore allowlist",
        "explicit '--ignore-patterns allow_me.cpp' takes precedence over '!allow_me.cpp' in '.gitignore'",
        h7,
        &[],
    );

    let (h8, _) = run_cli(
        root,
        &["--no-config", "build/**/*.cpp", "--unignore-patterns", "build/keep/"],
    );
    assert_exact_set(
        "dir-only unignore overrides default build/**",
        "user dir-only unignore '!build/keep/' overrides default-layer 'build/**' for descendants of 'build/keep/'",
        h8,
        &["build/keep/a.cpp", "build/keep/sub/b.cpp"],
    );

    let (h9, _) = run_cli(root, &["--no-config", "dotignore/**/*.cpp"]);
    assert_exact_set(
        ".ignore file respected",
        "WalkBuilder standard filters still exclude entries listed in '.ignore'",
        h9,
        &["dotignore/kept.cpp"],
    );
}

#[test]
fn test_multi_input_base_dir_and_dedup() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for rel in ["src/foo.cpp", "src/sub/a.cpp", "src/sub/b.go", "gen/g.cpp", "root.cpp"] {
        create_file(root, rel, rel);
    }

    let (h1, _) = run_cli(root, &["--no-config", "src/foo.cpp", "src/foo.cpp"]);
    assert_exact_set(
        "duplicate literal file",
        "uses parent dir instead of file itself as shared base so duplicate file emits 'foo.cpp' once instead of an empty header",
        h1,
        &["foo.cpp"],
    );

    let (h2, _) = run_cli(root, &["--no-config", "src/sub/*.cpp", "src/sub/*.go"]);
    assert_exact_set(
        "two globs in same subdir keep prefix",
        "keeps globs under cwd anchored to cwd so 'src/sub/' prefix is preserved across multi-glob runs",
        h2,
        &["src/sub/a.cpp", "src/sub/b.go"],
    );

    // Verify ^src/sub/ priority rules still match in multi-glob runs anchored via enclosing .git root.
    let git_dir = TempDir::new().unwrap();
    let git_root = git_dir.path();
    fs::create_dir(git_root.join(".git")).unwrap();
    create_file(git_root, "src/sub/a.cpp", "a");
    create_file(git_root, "src/sub/b.go", "b");
    let cfg = YekConfig {
        input_paths: vec![
            format!("{}/src/sub/*.cpp", git_root.to_string_lossy().replace('\\', "/")),
            format!("{}/src/sub/*.go", git_root.to_string_lossy().replace('\\', "/")),
        ],
        ignore_patterns: DEFAULT_IGNORE_PATTERNS.iter().map(|s| (*s).to_string()).collect(),
        priority_rules: vec![PriorityRule {
            pattern: r"^src/sub/".to_string(),
            score: 100,
        }],
        stream: true,
        ..YekConfig::default()
    };
    let (_, files) = serialize_repo(&cfg).unwrap();
    assert!(
        files
            .iter()
            .any(|f| f.rel_path.replace('\\', "/") == "src/sub/a.cpp" && f.priority == 120),
        "expected src/sub/a.cpp with priority 120 (100 rule + 20 source), got: {:?}",
        files.iter().map(|f| (&f.rel_path, f.priority)).collect::<Vec<_>>()
    );

    let (h3, _) = run_cli(root, &["--no-config", "gen/", "root.cpp", "**/a.cpp"]);
    assert_exact_set(
        "mixed dir + file + glob",
        "combines literal directory, literal file, and recursive glob under common root",
        h3,
        &["gen/g.cpp", "root.cpp", "src/sub/a.cpp"],
    );

    let abs_foo = root.join("src/foo.cpp").to_string_lossy().to_string();
    let (h4, _) = run_cli(root, &["--no-config", "src/foo.cpp", &abs_foo]);
    assert_exact_set(
        "relative + absolute same file",
        "relative and absolute inputs pointing to the same file resolve to identical rel_path and deduplicate",
        h4,
        &["foo.cpp"],
    );

    // Two disjoint tempdirs outside cwd without .git must produce distinct rel_paths.
    let d1 = TempDir::new().unwrap();
    let d2 = TempDir::new().unwrap();
    create_file(d1.path(), "same.cpp", "one");
    create_file(d2.path(), "same.cpp", "two");
    let cfg_disjoint = YekConfig {
        input_paths: vec![
            format!("{}/*.cpp", d1.path().to_string_lossy().replace('\\', "/")),
            format!("{}/*.cpp", d2.path().to_string_lossy().replace('\\', "/")),
        ],
        stream: true,
        ..YekConfig::default()
    };
    let (_, disjoint_files) = serialize_repo(&cfg_disjoint).unwrap();
    assert_eq!(disjoint_files.len(), 2);
    assert_ne!(disjoint_files[0].rel_path, disjoint_files[1].rel_path);
}

#[test]
fn test_extra_pattern_syntax_cases() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for rel in [
        "top.cpp",
        "d1/one.cpp",
        "d1/nested/two.cpp",
        "a/root_a.cpp",
        "a/b/direct.cpp",
        "a/x/b/deep.cpp",
        "a/b/sub/too_deep.cpp",
        "exact/gen",
        "gen/top.cpp",
        "gen/sub/gen/inner.cpp",
        "!bangdir/f.cpp",
        "#hashdir/f.cpp",
        "文档/文件😀.cpp",
        "trail .cpp",
        "trail.cpp",
    ] {
        create_file(root, rel, rel);
    }

    let cases: &[(&str, &str, &[&str])] = &[
        (
            "*/",
            "matches every file inside direct subdirectories while excluding root-level 'top.cpp', 'trail .cpp', and 'trail.cpp'",
            &[
                "a/b/direct.cpp",
                "a/b/sub/too_deep.cpp",
                "a/root_a.cpp",
                "a/x/b/deep.cpp",
                "d1/nested/two.cpp",
                "d1/one.cpp",
                "exact/gen",
                "gen/sub/gen/inner.cpp",
                "gen/top.cpp",
                "!bangdir/f.cpp",
                "#hashdir/f.cpp",
                "文档/文件😀.cpp",
            ],
        ),
        (
            "*/*",
            "matches files at exact depth 2 from root only (excludes root files and depth 3+ descendants)",
            &[
                "a/root_a.cpp",
                "d1/one.cpp",
                "exact/gen",
                "gen/top.cpp",
                "!bangdir/f.cpp",
                "#hashdir/f.cpp",
                "文档/文件😀.cpp",
            ],
        ),
        (
            "a/**",
            "matches every non-ignored descendant under 'a/' (same coverage as 'a/**/*')",
            &["a/b/direct.cpp", "a/b/sub/too_deep.cpp", "a/root_a.cpp", "a/x/b/deep.cpp"],
        ),
        (
            "a/**/*",
            "explicit recursive wildcard under 'a/' matches direct and nested files identically to 'a/**'",
            &["a/b/direct.cpp", "a/b/sub/too_deep.cpp", "a/root_a.cpp", "a/x/b/deep.cpp"],
        ),
        (
            "**/gen",
            "without trailing '/', matches only the file literally named 'gen' ('exact/gen') and not files inside 'gen/' dirs",
            &["exact/gen"],
        ),
        (
            "a/**/**/b/*.cpp",
            "repeated consecutive '**' behaves identically to a single '**' and excludes 'a/b/sub/too_deep.cpp'",
            &["a/b/direct.cpp", "a/x/b/deep.cpp"],
        ),
        (
            "a/**/b//*.cpp",
            "double slashes inside pattern segments are collapsed cleanly so direct children of 'a/**/b' still match",
            &["a/b/direct.cpp", "a/x/b/deep.cpp"],
        ),
        (
            "!bangdir*/",
            "leading '!' on a directory glob is escaped so literal '!bangdir/' descendants match",
            &["!bangdir/f.cpp"],
        ),
        (
            "#hashdir*/",
            "leading '#' on a directory glob is escaped so literal '#hashdir/' descendants match",
            &["#hashdir/f.cpp"],
        ),
        (
            "文档/*😀*.cpp",
            "Unicode directory names and emoji characters inside glob patterns match accurately",
            &["文档/文件😀.cpp"],
        ),
        (
            "* .cpp",
            "space inside filename glob matches 'trail .cpp' without matching 'trail.cpp'",
            &["trail .cpp"],
        ),
    ];

    for &(raw, meaning, expected) in cases {
        let (headers, _) = run_cli(root, &["--no-config", raw]);
        assert_exact_set(raw, meaning, headers, expected);
    }

    // cwd literally named `gen` running `**/gen/*.cpp` must not treat cwd itself as a matching `gen/` segment.
    let (gen_headers, _) = run_cli(&root.join("gen"), &["--no-config", "**/gen/*.cpp"]);
    assert_exact_set(
        "cwd named gen",
        "must not match top-level 'top.cpp' inside cwd 'gen/', only nested 'sub/gen/inner.cpp'",
        gen_headers,
        &["sub/gen/inner.cpp"],
    );

    #[cfg(unix)]
    {
        // NTFS forbids trailing spaces in filenames, so test literal trailing-space matching on Unix only.
        create_file(root, "endspace ", "space");
        create_file(root, "endspace_no", "no");
        let (space_headers, _) = run_cli(root, &["--no-config", "endspace* "]);
        assert_exact_set(
            "trailing space pattern",
            "escaped trailing space matches only 'endspace ' and prevents matching 'endspace_no'",
            space_headers,
            &["endspace "],
        );
    }
}

#[test]
fn test_globs_with_config_stdin_and_cli_flags() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    create_file(root, "first.cpp", "void first() { int x = 1; }\n");
    create_file(root, "second.cpp", "void second() { int y = 2; }\n");
    create_file(root, "drop_me.cpp", "void drop() {}\n");
    // clap-config-file 0.6.0 reads config keys in kebab-case.
    create_file(
        root,
        "yek.yaml",
        "ignore-patterns:\n  - \"drop_me.cpp\"\npriority-rules:\n  - pattern: \"^first\\\\.cpp$\"\n    score: 100\n  - pattern: \"^second\\\\.cpp$\"\n    score: 10\n",
    );

    let (headers, _) = run_cli(root, &["*.cpp"]);
    assert_eq!(
        headers,
        vec!["second.cpp", "first.cpp"],
        "yek.yaml should drop 'drop_me.cpp' and order higher-priority 'first.cpp' last"
    );

    // Input path piped via stdin
    let stdin_out = Command::cargo_bin("yek")
        .unwrap()
        .current_dir(root)
        .args(["--no-config"])
        .write_stdin("first.cpp\n")
        .output()
        .unwrap();
    assert!(stdin_out.status.success());
    let stdin_stdout = String::from_utf8(stdin_out.stdout).unwrap();
    assert_exact_set(
        "glob stdin",
        "reads piped input path from stdin when no positional args are passed",
        extract_cli_headers(&stdin_stdout),
        &["first.cpp"],
    );

    // --tree-header with glob includes tree and file contents
    let th = Command::cargo_bin("yek")
        .unwrap()
        .current_dir(root)
        .args(["--no-config", "--tree-header", "*.cpp"])
        .output()
        .unwrap();
    assert!(th.status.success());
    let th_out = String::from_utf8(th.stdout).unwrap();
    assert!(th_out.contains("Directory structure:") && th_out.contains("first.cpp"));

    // --tree-only with glob emits tree without file sections
    let to = Command::cargo_bin("yek")
        .unwrap()
        .current_dir(root)
        .args(["--no-config", "--tree-only", "*.cpp"])
        .output()
        .unwrap();
    assert!(to.status.success());
    let to_out = String::from_utf8(to.stdout).unwrap();
    assert!(to_out.contains("Directory structure:") && !to_out.contains(">>>>"));

    // --json with glob produces valid JSON array
    let js = Command::cargo_bin("yek")
        .unwrap()
        .current_dir(root)
        .args(["--no-config", "--json", "first.cpp"])
        .output()
        .unwrap();
    assert!(js.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&js.stdout).unwrap();
    assert_eq!(parsed.as_array().unwrap().len(), 1);

    // --peek with glob strips C++ function body while keeping signature
    let pk = Command::cargo_bin("yek")
        .unwrap()
        .current_dir(root)
        .args(["--no-config", "--peek", "first.cpp"])
        .output()
        .unwrap();
    assert!(pk.status.success());
    let pk_out = String::from_utf8(pk.stdout).unwrap();
    assert!(pk_out.contains("void first();") && !pk_out.contains("int x = 1"));

    // --tokens and --max-size work cleanly with glob inputs
    let (tk, _) = run_cli(root, &["--no-config", "--tokens", "500", "first.cpp"]);
    assert_exact_set("--tokens", "respects token cap on glob selection", tk, &["first.cpp"]);

    let (ms, _) = run_cli(root, &["--no-config", "--max-size", "10KB", "first.cpp"]);
    assert_exact_set("--max-size", "respects byte cap on glob selection", ms, &["first.cpp"]);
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
        let (headers, _) = run_cli(root, &["--no-config", raw]);
        assert_exact_set(raw, meaning, headers, expected);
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
    // Assert raw f.rel_path directly (no strip_prefix masking).
    let raw_paths: Vec<String> = files.iter().map(|f| f.rel_path.replace('\\', "/")).collect();
    assert_exact_set(
        "git repo ignore root from outside cwd",
        "finds enclosing '.git' root so default 'build/**' excludes 'built_test.cpp', '!build/keep_test.cpp' keeps 'keep_test.cpp', and rel_path is repo-relative",
        raw_paths,
        &["build/keep_test.cpp"],
    );
}

#[test]
fn test_glob_raw_rel_path_outside_cwd_without_git() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    create_file(root, "keep.cpp", "keep");

    let cfg = YekConfig {
        input_paths: vec![format!("{}/*.cpp", root.to_string_lossy().replace('\\', "/"))],
        stream: true,
        ..YekConfig::default()
    };

    let (_, files) = serialize_repo(&cfg).unwrap();
    assert_eq!(files.len(), 1);
    let expected = root.join("keep.cpp").to_string_lossy().replace('\\', "/");
    // Outside cwd with no enclosing .git root, glob rel_path falls back to the full path.
    assert_eq!(files[0].rel_path.replace('\\', "/"), expected);
}

#[cfg(unix)]
#[test]
fn test_symlinked_dir_broken_link_and_symlinked_cwd() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("real");
    create_file(&root, "real_dir/a.cpp", "a");
    create_file(&root, "build/built_test.cpp", "built");
    create_file(&root, "build/keep_test.cpp", "keep");

    std::os::unix::fs::symlink(root.join("real_dir"), root.join("readlist_link_dir")).unwrap();
    std::os::unix::fs::symlink(root.join("missing_target"), root.join("readlist_broken.cpp"))
        .unwrap();

    let (h1, _) = run_cli(&root, &["--no-config", "**/*readlist*/"]);
    assert_exact_set(
        "symlinked dir skipped",
        "follow_links(false) prevents descending into symlinked dir matching '*readlist*'",
        h1,
        &[],
    );
    let (h2, _) = run_cli(&root, &["--no-config", "**/*readlist*"]);
    assert_exact_set(
        "broken symlink skipped",
        "dangling symlink matching '*readlist*' is ignored without error",
        h2,
        &[],
    );

    let link_cwd = dir.path().join("link_cwd");
    std::os::unix::fs::symlink(&root, &link_cwd).unwrap();
    let (h3, _) = run_cli(&link_cwd, &["--no-config", "build/**/*_test.cpp"]);
    assert_exact_set(
        "symlinked cwd respects default ignore",
        "canonical cwd fallback ensures 'build/**' still ignores files when run via a symlinked cwd",
        h3,
        &[],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_glob_case_sensitivity() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    create_file(root, "readlist.go", "lower");
    create_file(root, "readlist.go", "upper");

    let (headers, _) = run_cli(root, &["--no-config", "**/*readlist*"]);
    assert_exact_set(
        "case sensitivity",
        "matches lowercase 'readlist.go' and prevents matching uppercase 'readlist.go'",
        headers,
        &["readlist.go"],
    );
}

#[test]
fn test_invalid_include_and_ignore_globs_return_error_without_panic() {
    let dir = TempDir::new().unwrap();

    // Unclosed character class in include glob must return Err even when walk_root is empty.
    let cfg_inc = YekConfig {
        input_paths: vec![format!("{}/[unclosed.cpp", dir.path().display())],
        stream: true,
        ..YekConfig::default()
    };
    assert!(serialize_repo(&cfg_inc).is_err());

    // Unclosed brace alternation in ignore_patterns must fail validate() and serialize_repo() without panicking.
    let cfg_ign_bad = YekConfig {
        input_paths: vec![dir.path().to_string_lossy().to_string()],
        ignore_patterns: vec!["*.{cpp,h".to_string()],
        stream: true,
        ..YekConfig::default()
    };
    assert!(cfg_ign_bad.validate().is_err());
    assert!(serialize_repo(&cfg_ign_bad).is_err());

    // globset accepts `a**b` even though glob::Pattern rejects it; validate() and serialize_repo() must agree.
    let cfg_ign_globstar = YekConfig {
        input_paths: vec![dir.path().to_string_lossy().to_string()],
        ignore_patterns: vec!["a**b".to_string()],
        stream: true,
        ..YekConfig::default()
    };
    assert!(cfg_ign_globstar.validate().is_ok());
    assert!(serialize_repo(&cfg_ign_globstar).is_ok());
}

#[test]
fn test_recursive_brace_ext_glob_with_explicit_file_and_peek() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();

    for rel in [
        "approot/top.h",
        "approot/top.cpp",
        "approot/cmake/sources.cmake",
        "approot/docs/tag-integration.md",
        "approot/src/api/readlistapicall.h",
        "approot/src/api/readlistcache.h",
        "approot/src/api/readlistcache.cpp",
        "approot/src/app/extra.hpp",
        "approot/src/tags/import/tagcandidates.h",
        "approot/src/tags/import/tagcandidates.cpp",
        "approot/src/readlist/view/panelwidget.h",
        "approot/src/readlist/view/panelwidget.cpp",
        "approot/tests/tags_test.cpp",
        "approot/tests/read_order_test.cpp",
        "approot/tests/readlist_widget_test.cpp",
        "approot/tests/api_sanity_checks.py",
        "approot/tests/fixtures/tvmaze_future_season.json",
        "approot/tests/fuzz/fuzz_sandbox.h",
        "approot/tests/fuzz/fuzz_json_contracts.cpp",
        "approot/tests/support/test_support.h",
        "approot/tests/support/test_support.cpp",
        "build/generated.cpp",
        "libs/ui/API.md",
        "libs/ui/helper.h",
        "libs/ui/helper.cpp",
        "other/ignored.cpp",
    ] {
        let body = if rel.ends_with(".cpp") {
            "void helper() { int x = 1; }\n"
        } else {
            "void helper();\n"
        };
        create_file(root, rel, body);
    }
    create_bytes(root, "approot/src/api/binary.cpp", &[0x00, 0x01, 0x02]);
    create_file(root, "approot/.gitignore", "src/api/gitignored.cpp\n");
    create_file(
        root,
        "approot/src/api/gitignored.cpp",
        "void skipped() { int y = 2; }\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        root.join("approot/src/api/readlistcache.cpp"),
        root.join("approot/src/api/symlinked.cpp"),
    )
    .unwrap();

    let all_approot_h_cpp = [
        "approot/src/api/readlistapicall.h",
        "approot/src/api/readlistcache.cpp",
        "approot/src/api/readlistcache.h",
        "approot/src/tags/import/tagcandidates.cpp",
        "approot/src/tags/import/tagcandidates.h",
        "approot/src/readlist/view/panelwidget.cpp",
        "approot/src/readlist/view/panelwidget.h",
        "approot/tests/tags_test.cpp",
        "approot/tests/fuzz/fuzz_json_contracts.cpp",
        "approot/tests/fuzz/fuzz_sandbox.h",
        "approot/tests/support/test_support.cpp",
        "approot/tests/support/test_support.h",
        "approot/tests/read_order_test.cpp",
        "approot/tests/readlist_widget_test.cpp",
        "approot/top.cpp",
        "approot/top.h",
    ];

    let mut expected_with_api = all_approot_h_cpp.to_vec();
    expected_with_api.push("libs/ui/API.md");

    let expected_src_tests: Vec<&str> = all_approot_h_cpp
        .iter()
        .copied()
        .filter(|p| p.starts_with("approot/src/") || p.starts_with("approot/tests/"))
        .collect();

    let mut expected_brace_root = all_approot_h_cpp.to_vec();
    expected_brace_root.extend(["libs/ui/helper.cpp", "libs/ui/helper.h"]);

    let mut expected_unignored = all_approot_h_cpp.to_vec();
    expected_unignored.push("approot/src/api/gitignored.cpp");

    let expected_no_src: Vec<&str> = all_approot_h_cpp
        .iter()
        .copied()
        .filter(|p| !p.starts_with("approot/src/"))
        .collect();

    // Matches what yek receives when a shell with globstar disabled pre-expands
    // `approot/**/*.cpp` into `approot/tests/*.cpp` and leaves `approot/**/*.h` literal.
    let expected_shell_expanded = [
        "libs/ui/API.md",
        "approot/src/api/readlistapicall.h",
        "approot/src/api/readlistcache.h",
        "approot/src/tags/import/tagcandidates.h",
        "approot/src/readlist/view/panelwidget.h",
        "approot/tests/tags_test.cpp",
        "approot/tests/fuzz/fuzz_sandbox.h",
        "approot/tests/support/test_support.h",
        "approot/tests/read_order_test.cpp",
        "approot/tests/readlist_widget_test.cpp",
        "approot/top.h",
    ];

    let cases: &[(&str, &[&str], &str, &[&str])] = &[
        (
            "quoted approot/**/*.{h,cpp}",
            &["--no-config", "approot/**/*.{h,cpp}"],
            "matches all .h and .cpp files across depths 1..=5 under approot/; skips non-matching exts, .hpp, binaries, symlinks, and approot/.gitignore entries",
            &all_approot_h_cpp,
        ),
        (
            "quoted approot/**/*.{h,cpp} + explicit file",
            &["--no-config", "approot/**/*.{h,cpp}", "libs/ui/API.md"],
            "combines recursive brace extension glob with an explicit file outside the glob walk_root while keeping repo-relative paths",
            &expected_with_api,
        ),
        (
            "approot/*.{h,cpp} stays non-recursive",
            &["--no-config", "approot/*.{h,cpp}"],
            "single-segment brace extension glob matches only direct children of approot/",
            &["approot/top.cpp", "approot/top.h"],
        ),
        (
            "approot/**/{*.h,*.cpp}",
            &["--no-config", "approot/**/{*.h,*.cpp}"],
            "recursive alternation over wildcard filenames matches the same .h and .cpp set as approot/**/*.{h,cpp}",
            &all_approot_h_cpp,
        ),
        (
            "approot/{src,tests}/**/*.{h,cpp}",
            &["--no-config", "approot/{src,tests}/**/*.{h,cpp}"],
            "nested brace dir alternation combined with recursive brace extension matches src/ and tests/ only (excluding approot/top.*)",
            &expected_src_tests,
        ),
        (
            "{approot,libs}/**/*.{h,cpp}",
            &["--no-config", "{approot,libs}/**/*.{h,cpp}"],
            "leading brace dir alternation combined with recursive brace extension includes approot/ and libs/ while excluding build/, other/, and .md",
            &expected_brace_root,
        ),
        (
            "unignore overrides nested approot/.gitignore",
            &[
                "--no-config",
                "approot/**/*.{h,cpp}",
                "--unignore-patterns",
                "approot/src/api/gitignored.cpp",
            ],
            "--unignore-patterns re-includes a .cpp file ignored by approot/.gitignore while keeping binary/symlink skipped",
            &expected_unignored,
        ),
        (
            "ignore-patterns carves out approot/src/",
            &[
                "--no-config",
                "approot/**/*.{h,cpp}",
                "--ignore-patterns",
                "approot/src/",
            ],
            "repo-relative --ignore-patterns approot/src/ filters out src/ while keeping top-level and tests/ matches",
            &expected_no_src,
        ),
        (
            "pre-expanded .cpp args plus literal .h glob",
            &[
                "--no-config",
                "approot/**/*.h",
                "approot/tests/tags_test.cpp",
                "approot/tests/readlist_widget_test.cpp",
                "approot/tests/read_order_test.cpp",
                "libs/ui/API.md",
            ],
            "when the shell expands unquoted approot/**/*.cpp before invoking yek, yek returns all .h files plus only the explicit .cpp paths it actually received",
            &expected_shell_expanded,
        ),
    ];

    for &(name, args, meaning, expected) in cases {
        let (headers, stderr) = run_cli(root, args);
        assert!(
            !stderr.contains("does not exist"),
            "case '{name}' ({meaning}) unexpectedly warned 'does not exist':\n{stderr}"
        );
        assert_exact_set(name, meaning, headers, expected);
    }

    // Combine --peek with overlapping explicit file and verify deduplication and peek labels.
    let (peek_headers, peek_stderr) = run_cli(
        root,
        &[
            "--no-config",
            "approot/**/*.{h,cpp}",
            "approot/tests/tags_test.cpp",
            "libs/ui/API.md",
            "--peek",
        ],
    );
    assert!(!peek_stderr.contains("does not exist"));
    assert!(peek_headers
        .iter()
        .any(|h| h == "approot/src/api/readlistcache.cpp (peek)"));
    assert!(peek_headers
        .iter()
        .any(|h| h == "approot/tests/tags_test.cpp (peek)"));
    assert!(peek_headers.iter().any(|h| h == "libs/ui/API.md"));
    assert!(!peek_headers
        .iter()
        .any(|h| h == "libs/ui/API.md (peek)"));
    let normalized_peek: Vec<String> = peek_headers
        .iter()
        .map(|h| h.strip_suffix(" (peek)").unwrap_or(h).to_string())
        .collect();
    assert_exact_set(
        "quoted approot/**/*.{h,cpp} + overlapping explicit file + API.md --peek",
        "includes all .h and .cpp files across all depths once plus API.md with peek labels only on trimmed files",
        normalized_peek,
        &expected_with_api,
    );

    // Running from a subdirectory with ../approot/**/*.{h,cpp} still anchors to the enclosing .git root.
    let (sub_headers, sub_stderr) = run_cli(
        &root.join("libs"),
        &["--no-config", "../approot/**/*.{h,cpp}", "ui/API.md"],
    );
    assert!(!sub_stderr.contains("does not exist"));
    assert_exact_set(
        "../approot/**/*.{h,cpp} from subdir",
        "normalizes parent traversal against enclosing .git root so all rel_paths remain repo-relative",
        sub_headers,
        &expected_with_api,
    );

    // Direct serialize_repo call with absolute paths asserts raw rel_path without strip_prefix masking.
    let root_str = root.to_string_lossy().replace('\\', "/");
    let cfg = YekConfig {
        input_paths: vec![
            format!("{root_str}/approot/**/*.{{h,cpp}}"),
            format!("{root_str}/libs/ui/API.md"),
        ],
        ignore_patterns: DEFAULT_IGNORE_PATTERNS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        stream: true,
        ..YekConfig::default()
    };
    let (_, files) = serialize_repo(&cfg).unwrap();
    let raw_paths: Vec<String> = files
        .iter()
        .map(|f| f.rel_path.replace('\\', "/"))
        .collect();
    assert_exact_set(
        "absolute recursive brace glob + explicit file",
        "resolves enclosing .git root so raw rel_paths stay repo-relative for both glob matches and explicit file",
        raw_paths,
        &expected_with_api,
    );
}

#[test]
fn test_globstar_vs_single_star_and_pipeline() {
    use yek::pipeline::ProcessingStage;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for rel in [
        "approot/top.cpp",
        "approot/tests/tags_test.cpp",
        "approot/src/api/readlistcache.cpp",
        "approot/src/api/readlistcache.h",
        "approot/src/api/readlistcache.hpp",
        "approot/src/tags/import/tagcandidates.cpp",
        "libs/ui/API.md",
    ] {
        create_file(root, rel, rel);
    }

    let root_path = root.join("approot");
    let p_top_cpp = root_path.join("top.cpp");
    let p_test_cpp = root_path.join("tests/tags_test.cpp");
    let p_src_cpp = root_path.join("src/api/readlistcache.cpp");
    let p_deep_cpp = root_path.join("src/tags/import/tagcandidates.cpp");
    let p_src_h = root_path.join("src/api/readlistcache.h");
    let p_src_hpp = root_path.join("src/api/readlistcache.hpp");

    let globstar_matcher = yek::parallel::PathPatternMatcher::from_include_glob(
        &parse_glob_pattern("approot/**/*.cpp"),
        &root_path,
    )
    .unwrap();
    let single_star_matcher = yek::parallel::PathPatternMatcher::from_include_glob(
        &parse_glob_pattern("approot/*/*.cpp"),
        &root_path,
    )
    .unwrap();
    let direct_matcher = yek::parallel::PathPatternMatcher::from_include_glob(
        &parse_glob_pattern("approot/*.cpp"),
        &root_path,
    )
    .unwrap();
    let brace_matcher = yek::parallel::PathPatternMatcher::from_include_glob(
        &parse_glob_pattern("approot/**/*.{h,cpp}"),
        &root_path,
    )
    .unwrap();

    for p in [&p_top_cpp, &p_test_cpp, &p_src_cpp, &p_deep_cpp] {
        assert!(
            globstar_matcher.is_match(p, false),
            "approot/**/*.cpp missed {}",
            p.display()
        );
        assert!(
            brace_matcher.is_match(p, false),
            "approot/**/*.{{h,cpp}} missed {}",
            p.display()
        );
    }
    assert!(brace_matcher.is_match(&p_src_h, false));
    assert!(!brace_matcher.is_match(&p_src_hpp, false));

    assert!(!single_star_matcher.is_match(&p_top_cpp, false));
    assert!(single_star_matcher.is_match(&p_test_cpp, false));
    assert!(!single_star_matcher.is_match(&p_src_cpp, false));
    assert!(!single_star_matcher.is_match(&p_deep_cpp, false));

    assert!(direct_matcher.is_match(&p_top_cpp, false));
    assert!(!direct_matcher.is_match(&p_test_cpp, false));
    assert!(!direct_matcher.is_match(&p_src_cpp, false));

    let all_cpp = [
        "approot/src/api/readlistcache.cpp",
        "approot/src/tags/import/tagcandidates.cpp",
        "approot/tests/tags_test.cpp",
        "approot/top.cpp",
    ];
    let (h_globstar, err1) = run_cli(root, &["--no-config", "approot/**/*.cpp"]);
    assert!(!err1.contains("does not exist"));
    assert_exact_set(
        "cli approot/**/*.cpp",
        "matches .cpp files at depths 1, 2, 3, and 4 instead of collapsing to depth 2",
        h_globstar,
        &all_cpp,
    );

    let (h_single_star, err2) = run_cli(root, &["--no-config", "approot/*/*.cpp"]);
    assert!(!err2.contains("does not exist"));
    assert_exact_set(
        "cli approot/*/*.cpp",
        "matches exact depth-2 .cpp files only",
        h_single_star,
        &["approot/tests/tags_test.cpp"],
    );

    let (h_direct, err3) = run_cli(root, &["--no-config", "approot/*.cpp"]);
    assert!(!err3.contains("does not exist"));
    assert_exact_set(
        "cli approot/*.cpp",
        "matches direct depth-1 .cpp files only",
        h_direct,
        &["approot/top.cpp"],
    );

    // Verify FileDiscoveryStage preserves '**' identically to ParallelFileProcessor.
    let root_str = root.to_string_lossy().replace('\\', "/");
    let context = yek::pipeline::ProcessingContext::new(
        yek::models::InputConfig {
            input_paths: vec![
                format!("{root_str}/approot/**/*.{{h,cpp}}"),
                format!("{root_str}/libs/ui/API.md"),
            ],
            ignore_patterns: Vec::new(),
            binary_extensions: std::collections::HashSet::new(),
            max_git_depth: 100,
            git_boost_max: Some(100),
        },
        yek::models::OutputConfig::default(),
        yek::models::ProcessingConfig::default(),
        yek::models::RepositoryInfo::new(root.to_path_buf(), false),
        std::sync::Arc::new(yek::repository::RealFileSystem),
    );
    let discovered = yek::pipeline::FileDiscoveryStage::new()
        .process(Vec::new(), &context)
        .unwrap();
    let discovered_paths: Vec<String> = discovered
        .into_iter()
        .map(|f| f.rel_path.replace('\\', "/"))
        .collect();
    assert_exact_set(
        "FileDiscoveryStage approot/**/*.{h,cpp} + API.md",
        "pipeline discovery preserves recursive globstar and brace alternation across all depths",
        discovered_paths,
        &[
            "libs/ui/API.md",
            "approot/src/api/readlistcache.cpp",
            "approot/src/api/readlistcache.h",
            "approot/src/tags/import/tagcandidates.cpp",
            "approot/tests/tags_test.cpp",
            "approot/top.cpp",
        ],
    );
}
