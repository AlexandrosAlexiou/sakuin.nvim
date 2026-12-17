use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use parking_lot::Mutex;

use crate::binary_detect::binary_by_extension;
use crate::types::SakuinConfig;

/// Returns each indexable file with its mtime (see [`crate::index::mtime_nanos`]).
/// Content-based binary detection happens later, on the bytes the indexer reads.
pub fn walk_project(project_root: &Path, config: &SakuinConfig) -> Vec<(PathBuf, u64)> {
    walk_dir(project_root, project_root, config)
}

/// [`walk_project`] limited to `dir`, a directory inside the project. The
/// project's rules still apply: globs stay relative to `project_root`.
pub fn walk_dir(project_root: &Path, dir: &Path, config: &SakuinConfig) -> Vec<(PathBuf, u64)> {
    let mut builder = WalkBuilder::new(dir);

    let use_git = config.respect_gitignore;
    builder
        .hidden(true) // always skip hidden files/dirs (e.g. .git/)
        .git_ignore(use_git)
        .git_global(use_git)
        .git_exclude(use_git)
        .ignore(use_git)
        // .gitignore counts outside a git repository too, as in PathFilter.
        .require_git(false)
        .threads(crate::indexing::io_parallelism());

    let include_patterns = config.include_patterns.as_deref().unwrap_or(&[]);
    if !config.ignore_patterns.is_empty() || !include_patterns.is_empty() {
        let mut overrides = ignore::overrides::OverrideBuilder::new(project_root);
        // Whitelist globs: with any present, the ignore crate prunes files that
        // match none of them. This is vs-chromium's [SearchableFiles.include].
        for pat in include_patterns {
            let _ = overrides.add(pat);
        }
        // Ignore globs are blacklist entries; the crate treats a bare glob as a
        // whitelist, so prefix with ! to invert.
        for pat in &config.ignore_patterns {
            let _ = overrides.add(&format!("!{}", pat));
        }
        if let Ok(ov) = overrides.build() {
            builder.overrides(ov);
        }
    }

    let files: Mutex<Vec<(PathBuf, u64)>> = Mutex::new(Vec::new());
    let max_file_size = config.max_file_size;
    let include_extensions = &config.include_extensions;

    builder.build_parallel().run(|| {
        let files = &files;
        Box::new(move |entry| {
            if crate::indexing::is_cancelled() {
                return ignore::WalkState::Quit;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => return ignore::WalkState::Continue,
            };

            if entry.file_type().is_none_or(|ft| !ft.is_file()) {
                return ignore::WalkState::Continue;
            }

            let path = entry.path();

            if let Some(exts) = include_extensions {
                if !crate::path_filter::extension_allowed(path, exts) {
                    return ignore::WalkState::Continue;
                }
            }

            if binary_by_extension(path) == Some(true) {
                return ignore::WalkState::Continue;
            }

            // The one stat per file; its mtime is reused by the indexer.
            let Ok(metadata) = entry.metadata() else {
                return ignore::WalkState::Continue;
            };
            if metadata.len() > max_file_size {
                return ignore::WalkState::Continue;
            }

            files
                .lock()
                .push((path.to_path_buf(), crate::index::mtime_nanos(&metadata)));
            ignore::WalkState::Continue
        })
    });

    files.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SakuinConfig;

    fn touch(root: &Path, rel: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    fn names(root: &Path, cfg: &SakuinConfig) -> Vec<String> {
        let mut v: Vec<String> = walk_project(root, cfg)
            .iter()
            .map(|(p, _)| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        v.sort();
        v
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        touch(r, "src/main.rs");
        touch(r, "src/util.rs");
        touch(r, "docs/readme.md");
        touch(r, "build/out.rs");
        dir
    }

    #[test]
    fn no_whitelist_indexes_everything() {
        let dir = fixture();
        let cfg = SakuinConfig {
            respect_gitignore: false,
            ignore_patterns: vec![],
            ..Default::default()
        };
        assert_eq!(
            names(dir.path(), &cfg),
            [
                "build/out.rs",
                "docs/readme.md",
                "src/main.rs",
                "src/util.rs"
            ]
        );
    }

    #[test]
    fn include_patterns_whitelist_prunes_non_matching() {
        let dir = fixture();
        let cfg = SakuinConfig {
            respect_gitignore: false,
            ignore_patterns: vec![],
            include_patterns: Some(vec!["src/**".into()]),
            ..Default::default()
        };
        assert_eq!(names(dir.path(), &cfg), ["src/main.rs", "src/util.rs"]);
    }

    #[test]
    fn walk_dir_keeps_project_relative_rules() {
        let dir = fixture();
        touch(dir.path(), "src/sub/deep.rs");
        touch(dir.path(), "src/sub/dist/bundle.rs");
        let cfg = SakuinConfig {
            respect_gitignore: false,
            ignore_patterns: vec!["dist".into()],
            include_patterns: Some(vec!["src/**".into()]),
            ..Default::default()
        };
        let found = walk_dir(dir.path(), &dir.path().join("src/sub"), &cfg);
        assert_eq!(found.len(), 1);
        assert!(found[0].0.ends_with("src/sub/deep.rs"));
        assert!(walk_dir(dir.path(), &dir.path().join("docs"), &cfg).is_empty());
    }

    #[test]
    fn ignore_still_applies_on_top_of_whitelist() {
        let dir = fixture();
        let cfg = SakuinConfig {
            respect_gitignore: false,
            ignore_patterns: vec!["build".into()],
            include_patterns: Some(vec!["*".into()]),
            ..Default::default()
        };
        assert_eq!(
            names(dir.path(), &cfg),
            ["docs/readme.md", "src/main.rs", "src/util.rs"]
        );
    }
}
