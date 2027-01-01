use std::path::{Component, Path, PathBuf};

/// Confines every file operation to one directory.
#[derive(Clone, Debug)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    pub fn new(workspace: &str) -> anyhow::Result<Self> {
        let expanded = crate::config::expand_tilde(workspace);
        let root = std::fs::canonicalize(&expanded)
            .map_err(|e| anyhow::anyhow!("workspace '{workspace}' is not usable: {e}"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Turn a workspace-relative path into a real path, refusing anything
    /// that could leave the workspace (absolute paths, `..`, symlinks out).
    pub fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute() {
            return Err(format!("'{rel}' is absolute; use a path relative to the workspace"));
        }
        if rel_path.components().any(|c| matches!(c, Component::ParentDir | Component::Prefix(_))) {
            return Err(format!("'{rel}' contains '..'; paths must stay inside the workspace"));
        }
        let joined = self.root.join(rel_path);

        // Canonicalize the deepest ancestor that exists so a symlink inside
        // the workspace cannot point the write somewhere else.
        let mut probe = joined.as_path();
        loop {
            if probe.exists() {
                let real = std::fs::canonicalize(probe).map_err(|e| e.to_string())?;
                if !real.starts_with(&self.root) {
                    return Err(format!("'{rel}' resolves outside the workspace"));
                }
                return Ok(joined);
            }
            match probe.parent() {
                Some(p) => probe = p,
                None => return Err(format!("'{rel}' is not a valid path")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> (Sandbox, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("devagent-sbx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        (Sandbox::new(dir.to_str().unwrap()).unwrap(), dir)
    }

    #[test]
    fn allows_paths_inside() {
        let (sb, _) = sandbox();
        assert!(sb.resolve("src/main.rs").is_ok());
        assert!(sb.resolve("new/deep/file.txt").is_ok());
        assert!(sb.resolve(".").is_ok());
    }

    #[test]
    fn rejects_parent_and_absolute() {
        let (sb, _) = sandbox();
        assert!(sb.resolve("../etc/passwd").is_err());
        assert!(sb.resolve("a/../../b").is_err());
        assert!(sb.resolve("/etc/passwd").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let (sb, dir) = sandbox();
        let link = dir.join("sneaky");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink("/tmp", &link).unwrap();
        assert!(sb.resolve("sneaky/anything.txt").is_err());
    }
}
