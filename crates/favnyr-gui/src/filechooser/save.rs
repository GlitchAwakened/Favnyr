//! Read-only validation of a save destination. The caller owns the actual write.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(super) fn valid_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes != b"."
        && bytes != b".."
        && !bytes.contains(&b'/')
        && !bytes.contains(&0)
}

/// Why a destination was refused: what to tell the user, and what to log.
#[derive(Debug)]
pub(super) struct Issue {
    /// Wording of the refusal, named so every language carries it.
    pub(super) key: &'static str,
    /// The reason itself, for the log alone.
    pub(super) detail: String,
}

impl Issue {
    fn new(key: &'static str, detail: impl Into<String>) -> Self {
        Self {
            key,
            detail: detail.into(),
        }
    }
}

impl From<String> for Issue {
    fn from(detail: String) -> Self {
        Self::new("picker_save_error", detail)
    }
}

pub(super) fn inspect(folder: &Path, name: &OsStr) -> Result<(PathBuf, bool), Issue> {
    if !valid_name(name) {
        return Err(Issue::new("picker_save_error", "Invalid save destination"));
    }
    check_folder(folder)?;
    let path = folder.join(name);
    let exists = match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => true,
        // A folder cannot be written over, and a symlink would redirect the
        // caller's write outside the folder it chose. Both are named to the
        // user: the name looks free, and the refusal has to say why it is not.
        Ok(_) => {
            return Err(Issue::new(
                "picker_save_not_a_file",
                "Save destination is not a regular file",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.to_string().into()),
    };
    Ok((path, exists))
}

fn check_folder(folder: &Path) -> Result<(), String> {
    if !folder.is_absolute()
        || !std::fs::metadata(folder)
            .map_err(|e| e.to_string())?
            .is_dir()
    {
        return Err("Save parent is not an absolute directory".into());
    }
    Ok(())
}

/// Pick destinations without claiming them. The caller must handle later races.
pub(super) fn destinations(folder: &Path, names: &[OsString]) -> Result<Vec<PathBuf>, String> {
    check_folder(folder)?;
    if names.is_empty() || names.len() > 1024 || names.iter().any(|n| !valid_name(n)) {
        return Err("Invalid save filenames".into());
    }
    let requested: HashSet<_> = names.iter().map(|name| folder.join(name)).collect();
    let mut used = HashSet::new();
    let mut next_suffix = HashMap::new();
    let mut paths = Vec::with_capacity(names.len());
    let mut probes = 0;
    let started = std::time::Instant::now();
    for name in names {
        let original = folder.join(name);
        let mut index = next_suffix.get(name).copied().unwrap_or(0);
        loop {
            probes += 1;
            if probes > 10_000 || started.elapsed() > std::time::Duration::from_secs(5) {
                return Err("Save filename search limit reached".into());
            }
            let path = if index == 0 {
                original.clone()
            } else {
                let name = Path::new(name);
                let mut numbered = name.file_stem().unwrap_or(name.as_os_str()).to_owned();
                numbered.push(format!(" ({index})"));
                if let Some(extension) = name.extension() {
                    numbered.push(".");
                    numbered.push(extension);
                }
                folder.join(numbered)
            };
            index += 1;
            // Do not steal a later file's requested name to resolve a collision.
            if used.contains(&path) || (path != original && requested.contains(&path)) {
                continue;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    used.insert(path.clone());
                    next_suffix.insert(name.clone(), index);
                    paths.push(path);
                    break;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    #[test]
    fn batch_destinations_preserve_order_and_do_not_steal_requested_names() {
        let folder = crate::test_support::TestFolder::new();
        std::fs::write(folder.0.join("file01.txt"), b"original").unwrap();
        std::os::unix::fs::symlink("missing", folder.0.join("file01 (2).txt")).unwrap();
        std::fs::create_dir(folder.0.join("file01 (3).txt")).unwrap();
        let native = OsString::from_vec(b"file\xff.txt".to_vec());
        let names = vec![
            "file01.txt".into(),
            "file01 (1).txt".into(),
            "file01.txt".into(),
            native.clone(),
            native,
        ];
        let paths = destinations(&folder.0, &names).unwrap();
        assert_eq!(paths[0], folder.0.join("file01 (4).txt"));
        assert_eq!(paths[1], folder.0.join("file01 (1).txt"));
        assert_eq!(paths[2], folder.0.join("file01 (5).txt"));
        assert_eq!(paths[3].file_name().unwrap().as_bytes(), b"file\xff.txt");
        assert_eq!(
            paths[4].file_name().unwrap().as_bytes(),
            b"file\xff (1).txt"
        );
        assert!(paths.iter().all(|path| !path.exists()));
        assert_eq!(
            std::fs::read(folder.0.join("file01.txt")).unwrap(),
            b"original"
        );
        assert!(destinations(&folder.0, &["../file01".into()]).is_err());
        assert!(destinations(&folder.0.join("missing"), &names).is_err());
    }

    #[test]
    fn destinations_are_native_read_only_and_never_follow_final_symlinks() {
        let folder = crate::test_support::TestFolder::new();
        let name = std::ffi::OsString::from_vec(b"file\xff.txt".to_vec());
        let (path, exists) = inspect(&folder.0, &name).unwrap();
        assert!(!exists);
        assert!(!path.exists());
        std::fs::write(&path, b"original").unwrap();
        assert!(inspect(&folder.0, &name).unwrap().1);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::os::unix::fs::symlink(&path, folder.0.join("link01")).unwrap();
        assert!(inspect(&folder.0, OsStr::new("link01")).is_err());
        std::fs::create_dir(folder.0.join("folder01")).unwrap();
        assert!(inspect(&folder.0, OsStr::new("folder01")).is_err());
        for name in ["", ".", "..", "../file01", "file\0.txt"] {
            assert!(inspect(&folder.0, OsStr::new(name)).is_err());
        }
    }
}
