//! Every relative link in the Markdown files of the repository points to a
//! file in the repository.
//!
//! Tunnel is also checked out inside a larger workspace, where links such as
//! `../../../qubit/plans/x.html` happen to resolve. On GitHub they do not. So
//! a link must stay inside the repository root as well as exist.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// The repository root: two levels above this crate.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate is at crates/<name>")
        .to_path_buf()
}

/// The Markdown files under `dir`, without build output and hidden
/// directories (`.git`, `fpga/*/.build`).
fn markdown_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("the repository is readable") {
        let path = entry.expect("the repository is readable").path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path.is_dir() {
            if !name.starts_with('.') && name != "target" {
                markdown_files(&path, found);
            }
        } else if path.extension().is_some_and(|extension| extension == "md") {
            found.push(path);
        }
    }
}

/// The targets of the inline links `[text](target)` in `text`, outside code
/// blocks and code spans.
fn link_targets(text: &str) -> Vec<&str> {
    let mut targets = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // Odd-numbered pieces between backticks are code spans.
        for prose in line.split('`').step_by(2) {
            let mut rest = prose;
            while let Some(start) = rest.find("](") {
                rest = &rest[start + 2..];
                let end = rest.find(')').unwrap_or(rest.len());
                // A link may have a title: [text](target "title").
                targets.push(rest[..end].split_whitespace().next().unwrap_or(""));
                rest = &rest[end..];
            }
        }
    }
    targets
}

/// Joins `target` to `dir` without touching the file system. `None` when the
/// path climbs above the root.
fn resolve(dir: &Path, target: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for component in dir.join(target).components() {
        match component {
            Component::ParentDir => {
                if !path.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            other => path.push(other),
        }
    }
    Some(path)
}

#[test]
fn relative_links_point_into_the_repository() {
    let root = root();
    let mut files = Vec::new();
    markdown_files(&root, &mut files);
    files.sort();
    assert!(
        files.len() > 10,
        "found only {} Markdown files under {}",
        files.len(),
        root.display()
    );

    let mut broken = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).expect("Markdown files are UTF-8");
        let dir = file
            .parent()
            .expect("a file has a directory")
            .strip_prefix(&root)
            .expect("under the root");
        for target in link_targets(&text) {
            // URLs (https:, mailto:) and anchors in the same page.
            let path = target.split('#').next().unwrap_or("");
            if path.is_empty() || path.contains(':') {
                continue;
            }
            let problem = match resolve(dir, path) {
                None => "leaves the repository",
                Some(resolved) if !root.join(&resolved).exists() => "does not exist",
                Some(_) => continue,
            };
            broken.push(format!(
                "{}: {target} {problem}",
                file.strip_prefix(&root).expect("under the root").display()
            ));
        }
    }
    assert!(
        broken.is_empty(),
        "broken Markdown links:\n  {}\nFix the path. For a document outside this repository, name it in plain text \
         or link its URL: GitHub cannot follow a relative link out of the repository.",
        broken.join("\n  ")
    );
}

#[test]
fn finds_the_links_that_matter() {
    let text = "See [a](a.md), [b](../b.md#part \"title\") and [web](https://example.com).\n\
                `[code](not-a-link.md)` and\n```\n[fenced](not-a-link.md)\n```\n";
    assert_eq!(
        link_targets(text),
        ["a.md", "../b.md#part", "https://example.com"]
    );
    assert_eq!(
        resolve(Path::new("docs/research"), "../../spec/README.md"),
        Some("spec/README.md".into())
    );
    assert_eq!(
        resolve(Path::new("docs/research"), "../../../qubit/plan.html"),
        None
    );
}
