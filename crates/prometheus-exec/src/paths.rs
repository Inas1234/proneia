use std::path::{Component, Path, PathBuf};

/// Resolve a step path against the workspace and normalize `.`/`..`
/// lexically (the file may not exist yet).
pub fn resolve(workspace: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    };
    normalize(&joined)
}

pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn is_within(root: &Path, p: &Path) -> bool {
    let root = normalize(root);
    let p = normalize(p);
    if cfg!(windows) {
        let lower = |x: &Path| x.to_string_lossy().replace('\\', "/").to_lowercase();
        let (r, q) = (lower(&root), lower(&p));
        q == r || q.starts_with(&format!("{}/", r.trim_end_matches('/')))
    } else {
        p.starts_with(&root)
    }
}

/// Absolute workspace path without Windows verbatim prefixes.
pub fn absolute(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let abs = normalize(&abs);
    let s = abs.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => abs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_workspace() {
        let ws = std::env::temp_dir().join("ws");
        assert!(is_within(&ws, &resolve(&ws, "a/b.txt")));
        assert!(is_within(&ws, &resolve(&ws, "a/../b.txt")));
        assert!(!is_within(&ws, &resolve(&ws, "../other/b.txt")));
        assert!(!is_within(&ws, &ws.with_file_name("ws2").join("x")));
    }
}
