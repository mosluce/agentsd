//! store-write-locks D2: every transaction in this crate starts through
//! `begin_write()` (BEGIN IMMEDIATE). A plain `.begin()` is DEFERRED and
//! fails with "database is locked" when its read lock has to be upgraded
//! after another connection wrote.

use std::fs;
use std::path::Path;

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn transactions_start_only_through_begin_write() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(!files.is_empty(), "no sources under {}", src.display());

    let mut offenders = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("read source");
        let is_lib = file.ends_with("lib.rs");
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            let deferred = code.contains(".begin()");
            // The helper itself is the only place allowed to call begin_with.
            let raw = code.contains("begin_with(") && !(is_lib && code.contains("BEGIN IMMEDIATE"));
            if deferred || raw {
                offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "start transactions with crate::begin_write(&pool) (BEGIN IMMEDIATE), not:\n{}",
        offenders.join("\n")
    );
}
