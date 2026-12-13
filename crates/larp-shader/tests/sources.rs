//! `larp_shader::sources` (part of what identifies the translator, and so
//! of every kept translation's key) holds every source of the crate but the
//! data entries of the rules by hash and the files only tests compile, each
//! exactly once.
//!
//! Here, not in `src/`: `lib.rs` is among the sources, and a test added to
//! it would change the key of every kept translation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// First line of a data-entries file: its hash keys its own programs, not
/// the translator's.
const DATA_ENTRIES: &str = "// The entries of ";

/// Whether `name` (relative to `src`, `/`-separated) is a module its parent
/// declares only for tests: `#[cfg(test)]` on the line before `mod <stem>;`.
/// Such a file is never compiled into the translator, so editing it must not
/// change every kept translation's key. Nothing else is exempt: a file the
/// translator compiles, `#[cfg(test)]` blocks inside it included, stays listed.
fn test_only(src: &Path, name: &str) -> bool {
    let path = Path::new(name);
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let dir = path.parent().unwrap_or(Path::new(""));
    // The parent module: `dir/mod.rs`, or `dir.rs` beside the folder, or
    // `lib.rs` for a file at the top.
    let parents = if dir.as_os_str().is_empty() {
        vec![src.join("lib.rs")]
    } else {
        vec![
            src.join(dir).join("mod.rs"),
            src.join(dir.with_extension("rs")),
        ]
    };
    let decl = format!("#[cfg(test)]\nmod {stem};");
    parents
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .any(|t| {
            t.replace("\r\n", "\n")
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n")
                .contains(&decl)
        })
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn sources_holds_every_source_but_the_data_entries_once() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    files.sort();

    let sources = larp_shader::sources();
    let listed: HashSet<&str> = sources.iter().copied().collect();
    assert_eq!(
        listed.len(),
        sources.len(),
        "duplicate entry in `larp_shader::sources`"
    );

    let mut missing = Vec::new();
    let mut code = 0usize;
    for path in files {
        let name = path
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(&path).unwrap();
        let in_sources = listed.contains(text.as_str());
        if text.starts_with(DATA_ENTRIES)
            || matches!(
                name.as_str(),
                "emit/by_hash/code.rs" | "emit/by_hash/lds_bytes.rs"
            )
        {
            assert!(
                !in_sources,
                "{name}: data entries are not the translator's sources"
            );
        } else if test_only(&src, &name) {
            assert!(
                !in_sources,
                "{name}: only tests compile it; it is not the translator's source"
            );
        } else {
            code += 1;
            if !in_sources {
                missing.push(name);
            }
        }
    }
    assert!(
        missing.is_empty(),
        "add to `larp_shader::sources`: {}",
        missing.join(", ")
    );
    assert_eq!(
        sources.len(),
        code,
        "`larp_shader::sources` holds an entry twice"
    );
}

/// Only a module its parent declares with `#[cfg(test)]` is exempt: test-only
/// submodules are; a module the translator compiles is not, even one that
/// holds `#[cfg(test)]` blocks of its own (`emit/lower.rs`).
#[test]
fn only_modules_declared_for_tests_are_left_out() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert!(test_only(&src, "emit/widen_tests.rs"));
    assert!(test_only(&src, "ir/tests.rs"));
    for name in [
        "emit/lower.rs",
        "emit/mod.rs",
        "lib.rs",
        "emit/bitcode/opt.rs",
    ] {
        assert!(!test_only(&src, name), "{name}");
    }
    let sources = larp_shader::sources();
    for exempt in ["emit/widen_tests.rs", "ir/tests.rs"] {
        let tests = std::fs::read_to_string(src.join(exempt)).unwrap();
        assert!(
            !sources.iter().any(|s| *s == tests),
            "{exempt} must not be in the translator's key"
        );
    }
}
