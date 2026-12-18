//! Which source files belong to the workspace, and how to show them.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use crate::build::Workspace;
use crate::hash::{FxHashMap, FxHashSet};

pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Which source files belong to the workspace: those whose nearest
/// enclosing package is a workspace member, outside the target directory.
pub struct Locality {
    root: PathBuf,
    members: FxHashSet<PathBuf>,
    target_dir: PathBuf,
    dirs: RefCell<FxHashMap<PathBuf, bool>>,
}

impl Locality {
    pub fn new(ws: &Workspace) -> Locality {
        Locality {
            root: ws.root.clone(),
            members: ws.members.iter().cloned().collect(),
            target_dir: canonical(&ws.target_dir),
            dirs: RefCell::default(),
        }
    }

    pub fn is_local(&self, file: &str) -> bool {
        let file = Path::new(file);
        file.is_absolute()
            && file.parent().is_some_and(|dir| self.is_local_dir(dir))
            && file.exists()
    }

    /// Whether files in a directory belong to the workspace. Many files
    /// share a directory, so each is looked up once.
    fn is_local_dir(&self, dir: &Path) -> bool {
        if let Some(&known) = self.dirs.borrow().get(dir) {
            return known;
        }
        let canonical = canonical(dir);
        // Most files the build mentions are outside every member, which
        // takes no search for the nearest manifest to tell.
        let local = self.members.iter().any(|m| canonical.starts_with(m))
            && !canonical.starts_with(&self.target_dir)
            && canonical
                .ancestors()
                .find(|d| d.join("Cargo.toml").exists())
                .is_some_and(|d| self.members.contains(d));
        self.dirs.borrow_mut().insert(dir.to_path_buf(), local);
        local
    }

    /// A file's path relative to the workspace root when it is under it,
    /// with `/` between components on every platform so that output and
    /// baselines read the same everywhere.
    pub fn show(&self, file: &str) -> String {
        let path = canonical(Path::new(file));
        match path.strip_prefix(&self.root) {
            Ok(relative) => relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            Err(_) if cfg!(windows) => file.replace('\\', "/"),
            Err(_) => file.to_string(),
        }
    }

    /// Every Rust source file under the workspace members' directories,
    /// apart from target directories, so that a directive in a file with
    /// no compiled code is still read.
    pub fn sources(&self) -> Result<Vec<PathBuf>, String> {
        let mut files = Vec::new();
        let mut dirs: Vec<PathBuf> = self.members.iter().cloned().collect();
        let mut seen = FxHashSet::default();
        while let Some(dir) = dirs.pop() {
            if !seen.insert(dir.clone()) || dir.starts_with(&self.target_dir) {
                continue;
            }
            let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            for e in entries {
                let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') || name == "target" {
                    continue;
                }
                let kind = e
                    .file_type()
                    .map_err(|err| format!("{}: {err}", e.path().display()))?;
                if kind.is_dir() {
                    dirs.push(e.path());
                } else if name.ends_with(".rs") {
                    files.push(e.path());
                }
            }
        }
        files.sort();
        Ok(files)
    }
}
