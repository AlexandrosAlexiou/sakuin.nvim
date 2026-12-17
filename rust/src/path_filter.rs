use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::Match;

use crate::binary_detect::binary_by_extension;
use crate::types::SakuinConfig;

pub(crate) fn extension_allowed(path: &Path, exts: &[String]) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    exts.iter().any(|e| e.to_lowercase() == ext)
}

pub struct PathFilter {
    project_root: PathBuf,
    include_overrides: Override,
    has_whitelist: bool,
    ignore_patterns: Gitignore,
    repo: Option<git2::Repository>,
    /// Root-level ignore files: `.ignore`, plus `.gitignore` when there is no
    /// repository for git2 to answer from. Empty when gitignore is not respected.
    root_ignores: Gitignore,
    max_file_size: u64,
    include_extensions: Option<Vec<String>>,
}

impl PathFilter {
    pub fn new(project_root: &Path, config: &SakuinConfig) -> Self {
        let mut ib = OverrideBuilder::new(project_root);
        let includes = config.include_patterns.as_deref().unwrap_or(&[]);
        for pat in includes {
            let _ = ib.add(pat);
        }
        let include_overrides = ib.build().unwrap_or_else(|_| Override::empty());

        let mut gib = GitignoreBuilder::new(project_root);
        for pat in &config.ignore_patterns {
            let _ = gib.add_line(None, pat);
        }
        let ignore_patterns = gib.build().unwrap_or_else(|_| Gitignore::empty());

        let repo = config
            .respect_gitignore
            .then(|| git2::Repository::open(project_root).ok())
            .flatten();

        // shortcut: only root-level ignore files are read here; nested ones
        // take effect on the next sync. Read them per directory if that gap
        // shows up.
        let mut rib = GitignoreBuilder::new(project_root);
        if config.respect_gitignore {
            if repo.is_none() {
                let _ = rib.add(project_root.join(".gitignore"));
            }
            // Added last: .ignore outranks .gitignore, as in the walker.
            let _ = rib.add(project_root.join(".ignore"));
        }
        let root_ignores = rib.build().unwrap_or_else(|_| Gitignore::empty());

        Self {
            project_root: project_root.to_path_buf(),
            include_overrides,
            has_whitelist: !includes.is_empty(),
            ignore_patterns,
            repo,
            root_ignores,
            max_file_size: config.max_file_size,
            include_extensions: config.include_extensions.clone(),
        }
    }

    pub fn is_indexable(&self, path: &Path) -> bool {
        let rel = match path.strip_prefix(&self.project_root) {
            Ok(r) => r,
            Err(_) if path.is_absolute() => return false,
            Err(_) => path,
        };

        for c in rel.components() {
            if let std::path::Component::Normal(os) = c {
                if os.to_str().is_some_and(|s| s.starts_with('.')) {
                    return false;
                }
            }
        }

        // A file matching no whitelist glob comes back as Ignore, not None.
        if self.has_whitelist && self.include_overrides.matched(rel, false).is_ignore() {
            return false;
        }

        if self
            .ignore_patterns
            .matched_path_or_any_parents(rel, false)
            .is_ignore()
        {
            return false;
        }

        match self.root_ignores.matched_path_or_any_parents(rel, false) {
            Match::Ignore(_) => return false,
            // A `!pattern` in .ignore re-includes what .gitignore excludes.
            Match::Whitelist(_) => {}
            Match::None => {
                let ignored = |repo: &git2::Repository| repo.is_path_ignored(rel).unwrap_or(false);
                if self.repo.as_ref().is_some_and(ignored) {
                    return false;
                }
            }
        }

        if let Some(exts) = &self.include_extensions {
            if !extension_allowed(path, exts) {
                return false;
            }
        }

        // symlink_metadata so we don't follow symlinks (walk_project doesn't either).
        let Ok(md) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if !md.is_file() || md.len() > self.max_file_size {
            return false;
        }

        // Content sniffing happens in index_file, on the bytes it reads anyway.
        binary_by_extension(path) != Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, contents: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn rejects_gitignored_path_in_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        git2::Repository::init(r).unwrap();
        write(r, ".gitignore", b"/**/target/\n");
        write(r, "src/main.rs", b"fn main() {}");
        write(r, "application/target/site/report.html", b"<html/>");

        let filter = PathFilter::new(
            r,
            &SakuinConfig {
                ignore_patterns: vec![],
                ..Default::default()
            },
        );
        assert!(filter.is_indexable(&r.join("src/main.rs")));
        assert!(!filter.is_indexable(&r.join("application/target/site/report.html")));
    }

    #[test]
    fn rejects_gitignored_path_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, ".gitignore", b"target/\n");
        write(r, "src/main.rs", b"x");
        write(r, "target/out.html", b"<html/>");

        let filter = PathFilter::new(
            r,
            &SakuinConfig {
                ignore_patterns: vec![],
                ..Default::default()
            },
        );
        assert!(filter.is_indexable(&r.join("src/main.rs")));
        assert!(!filter.is_indexable(&r.join("target/out.html")));
    }

    /// The build (walk_project) and the watcher (PathFilter) must pick the
    /// same files, or a save makes a file appear that the next sync removes.
    fn assert_agrees_with_walker(root: &Path, config: &SakuinConfig, want: &[&str]) {
        const FILES: [&str; 6] = [
            "src/main.rs",
            "docs/readme.md",
            "generated/a.rs",
            "out/b.rs",
            "debug.log",
            "keep.log",
        ];
        for f in FILES {
            write(root, f, b"x");
        }
        let mut walked: Vec<String> = crate::walker::walk_project(root, config)
            .iter()
            .map(|(p, _)| crate::index::rel_path(root, p).unwrap())
            .collect();
        walked.sort();
        let filter = PathFilter::new(root, config);
        let mut kept: Vec<&str> = FILES
            .into_iter()
            .filter(|f| filter.is_indexable(&root.join(f)))
            .collect();
        kept.sort();
        assert_eq!(walked, want, "walker");
        assert_eq!(kept, want, "path filter");
    }

    #[test]
    fn agrees_with_walker_on_ignore_files() {
        let config = SakuinConfig {
            ignore_patterns: vec!["docs".into()],
            ..Default::default()
        };
        for git in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let r = dir.path();
            if git {
                git2::Repository::init(r).unwrap();
            }
            write(r, ".gitignore", b"out/\n*.log\n");
            write(r, ".ignore", b"generated/\n!keep.log\n");
            assert_agrees_with_walker(r, &config, &["keep.log", "src/main.rs"]);
        }
    }

    #[test]
    fn agrees_with_walker_on_include_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let config = SakuinConfig {
            ignore_patterns: vec![],
            include_patterns: Some(vec!["src/**".into()]),
            respect_gitignore: false,
            ..Default::default()
        };
        assert_agrees_with_walker(dir.path(), &config, &["src/main.rs"]);
    }

    #[test]
    fn rejects_ignore_pattern_match() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, "src/main.rs", b"x");
        write(r, "node_modules/foo/index.js", b"x");

        let filter = PathFilter::new(r, &SakuinConfig::default());
        assert!(filter.is_indexable(&r.join("src/main.rs")));
        assert!(!filter.is_indexable(&r.join("node_modules/foo/index.js")));
    }

    #[test]
    fn rejects_hidden_paths() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, ".env", b"SECRET=1");
        write(r, ".git/HEAD", b"ref: refs/heads/main");
        write(r, "src/main.rs", b"x");

        let filter = PathFilter::new(r, &SakuinConfig::default());
        assert!(filter.is_indexable(&r.join("src/main.rs")));
        assert!(!filter.is_indexable(&r.join(".env")));
        assert!(!filter.is_indexable(&r.join(".git/HEAD")));
    }

    #[test]
    fn rejects_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, "small.rs", b"x");
        write(r, "big.rs", &[b'x'; 200]);

        let filter = PathFilter::new(
            r,
            &SakuinConfig {
                max_file_size: 100,
                ignore_patterns: vec![],
                respect_gitignore: false,
                ..Default::default()
            },
        );
        assert!(filter.is_indexable(&r.join("small.rs")));
        assert!(!filter.is_indexable(&r.join("big.rs")));
    }

    #[test]
    fn respects_include_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, "src/main.rs", b"x");
        write(r, "src/notes.txt", b"x");

        let filter = PathFilter::new(
            r,
            &SakuinConfig {
                include_extensions: Some(vec!["rs".into()]),
                ignore_patterns: vec![],
                respect_gitignore: false,
                ..Default::default()
            },
        );
        assert!(filter.is_indexable(&r.join("src/main.rs")));
        assert!(!filter.is_indexable(&r.join("src/notes.txt")));
    }

    #[test]
    fn disables_gitignore_when_respect_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, ".gitignore", b"target/\n");
        write(r, "target/keep.rs", b"x");

        let filter = PathFilter::new(
            r,
            &SakuinConfig {
                respect_gitignore: false,
                ignore_patterns: vec![],
                ..Default::default()
            },
        );
        assert!(filter.is_indexable(&r.join("target/keep.rs")));
    }
}
