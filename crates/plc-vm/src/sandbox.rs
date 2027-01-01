//! Sandbox file gate (`docs/ARCHITECTURE_SPEC_V1.md` §5.2).
//!
//! Every file the VM reads or writes goes through the single gate
//! [`check_save_path`]: the path must stay inside the explicitly mounted
//! workspace root, lexically (no `..`, no absolute path outside the root) and
//! physically (no symbolic link leading out of the root).

use plc_ir::{PlcError, PlcErrorCode};
use std::path::{Component, Path, PathBuf};

/// What the caller is about to do with the checked path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccess {
    /// Read an existing file.
    Read,
    /// Create or overwrite a file (missing parent directories may be created
    /// afterwards; they are proven to be inside the root).
    Write,
}

fn violation(path: &str, why: &str) -> PlcError {
    PlcError::new(
        PlcErrorCode::SandboxViolation,
        format!("path `{path}` rejected: {why}"),
    )
    .with_path(path.to_string())
}

fn io_error(path: &Path, e: &std::io::Error) -> PlcError {
    PlcError::new(PlcErrorCode::IoError, e.to_string()).with_path(path.display().to_string())
}

/// The single read / write gate of the sandbox.
///
/// * `root`: mounted workspace root (`None` = no file access at all);
/// * `requested`: path given by the script, relative to `root` (an absolute
///   path is accepted only when it already lies inside the canonical root).
///
/// Rejects (`SANDBOX_VIOLATION`) empty paths, NUL bytes, any `..` component,
/// absolute escapes and symbolic links that resolve outside the root. Returns
/// the absolute path to use.
pub fn check_save_path(
    root: Option<&Path>,
    requested: &str,
    access: PathAccess,
) -> Result<PathBuf, PlcError> {
    let root = root.ok_or_else(|| violation(requested, "no workspace root is mounted"))?;
    if requested.trim().is_empty() {
        return Err(violation(requested, "empty path"));
    }
    if requested.contains('\0') {
        return Err(violation(requested, "NUL byte in path"));
    }
    let canon_root = root.canonicalize().map_err(|e| io_error(root, &e))?;
    let req = Path::new(requested);
    let relative: PathBuf = if req.is_absolute() {
        req.strip_prefix(&canon_root)
            .map(Path::to_path_buf)
            .map_err(|_| violation(requested, "absolute path outside the workspace root"))?
    } else {
        req.to_path_buf()
    };
    let mut clean = PathBuf::new();
    for c in relative.components() {
        match c {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir => return Err(violation(requested, "`..` traversal")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(violation(requested, "absolute path component"))
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(violation(requested, "path names the workspace root itself"));
    }
    let full = canon_root.join(&clean);

    // Physical check: the deepest existing ancestor (or the file itself) must
    // resolve inside the root, so no symlink on the way can escape.
    let mut probe = full.as_path();
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(probe) {
            let resolved = match probe.canonicalize() {
                Ok(r) => r,
                Err(_) if meta.file_type().is_symlink() => {
                    return Err(violation(requested, "dangling symbolic link"))
                }
                Err(e) => return Err(io_error(probe, &e)),
            };
            if !resolved.starts_with(&canon_root) {
                return Err(violation(
                    requested,
                    "symbolic link escapes the workspace root",
                ));
            }
            break;
        }
        match probe.parent() {
            Some(parent) if parent.starts_with(&canon_root) => probe = parent,
            _ => break,
        }
    }
    match access {
        PathAccess::Read => {
            let meta = std::fs::metadata(&full).map_err(|e| io_error(&full, &e))?;
            if !meta.is_file() {
                return Err(violation(requested, "not a regular file"));
            }
        }
        PathAccess::Write => {
            if let Ok(meta) = std::fs::symlink_metadata(&full) {
                if meta.is_dir() {
                    return Err(violation(requested, "is a directory"));
                }
            }
        }
    }
    Ok(full)
}

/// Read a file through [`check_save_path`], refusing files above `max_bytes`.
pub(crate) fn read_checked(
    root: Option<&Path>,
    requested: &str,
    max_bytes: usize,
) -> Result<(PathBuf, Vec<u8>), PlcError> {
    let path = check_save_path(root, requested, PathAccess::Read)?;
    let len = std::fs::metadata(&path)
        .map_err(|e| io_error(&path, &e))?
        .len();
    if usize::try_from(len).map_or(true, |l| l > max_bytes) {
        return Err(PlcError::budget_exceeded(format!(
            "file `{requested}` has {len} bytes, above the {max_bytes}-byte read cap"
        )));
    }
    let bytes = std::fs::read(&path).map_err(|e| io_error(&path, &e))?;
    Ok((path, bytes))
}

/// Write a file through [`check_save_path`]; parent directories (proven to be
/// inside the root) are created. Refuses to replace an existing file unless
/// `overwrite` is set.
pub(crate) fn write_checked(
    root: Option<&Path>,
    requested: &str,
    bytes: &[u8],
    overwrite: bool,
) -> Result<PathBuf, PlcError> {
    let path = check_save_path(root, requested, PathAccess::Write)?;
    if !overwrite && std::fs::symlink_metadata(&path).is_ok() {
        return Err(PlcError::invalid_args(format!(
            "`{requested}` already exists (pass {{ overwrite: true }})"
        ))
        .with_path(requested.to_string()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_error(parent, &e))?;
    }
    // Re-check after directory creation so a concurrently planted link is refused.
    let path = check_save_path(root, requested, PathAccess::Write)?;
    std::fs::write(&path, bytes).map_err(|e| io_error(&path, &e))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(r: Result<PathBuf, PlcError>) -> Option<PlcErrorCode> {
        r.err().map(|e| e.code)
    }

    #[test]
    fn rejects_traversal_absolute_and_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = Some(dir.path());
        let sv = Some(PlcErrorCode::SandboxViolation);
        assert_eq!(
            code(check_save_path(root, "../x.st", PathAccess::Write)),
            sv
        );
        assert_eq!(
            code(check_save_path(root, "a/../../x.st", PathAccess::Write)),
            sv
        );
        assert_eq!(
            code(check_save_path(root, "a/../x.st", PathAccess::Write)),
            sv
        );
        assert_eq!(
            code(check_save_path(root, "/etc/passwd", PathAccess::Read)),
            sv
        );
        assert_eq!(code(check_save_path(root, "", PathAccess::Write)), sv);
        assert_eq!(code(check_save_path(root, ".", PathAccess::Write)), sv);
        assert_eq!(code(check_save_path(root, "a\0b", PathAccess::Write)), sv);
        assert_eq!(code(check_save_path(None, "x.st", PathAccess::Write)), sv);
        assert!(check_save_path(root, "out/x.st", PathAccess::Write).is_ok());
        let canon = dir.path().canonicalize().unwrap();
        let inside = canon.join("y.st");
        assert!(check_save_path(root, inside.to_str().unwrap(), PathAccess::Write).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.st"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.st"), dir.path().join("file.st"))
            .unwrap();
        let root = Some(dir.path());
        let sv = Some(PlcErrorCode::SandboxViolation);
        assert_eq!(
            code(check_save_path(root, "link/secret.st", PathAccess::Read)),
            sv
        );
        assert_eq!(
            code(check_save_path(root, "link/new.st", PathAccess::Write)),
            sv
        );
        assert_eq!(code(check_save_path(root, "file.st", PathAccess::Read)), sv);
        assert_eq!(
            code(check_save_path(root, "file.st", PathAccess::Write)),
            sv
        );
        assert!(write_checked(root, "link/new.st", b"x", true).is_err());
        std::os::unix::fs::symlink(
            outside.path().join("planted.st"),
            dir.path().join("dangling.st"),
        )
        .unwrap();
        assert_eq!(
            code(check_save_path(root, "dangling.st", PathAccess::Write)),
            sv
        );
        assert!(write_checked(root, "dangling.st", b"x", true).is_err());
        assert!(!outside.path().join("planted.st").exists());
        assert!(!outside.path().join("new.st").exists());
    }
}
