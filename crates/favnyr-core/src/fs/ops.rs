//! File and folder operations.
//!
//! Covers:
//!   - copy / move (recursive for folders),
//!   - in-place rename,
//!   - duplication (generates a unique suffix `name (1).ext`, `name (2).ext`, …),
//!   - **cross-platform** trashing via the `trash` crate (FreeDesktop
//!     on Linux, Recycle Bin via `IFileOperation` on Windows),
//!   - permanent deletion (recursive, be careful),
//!   - reading detailed properties (size, dates, permissions).
//!
//! Error policy: returns `Result<…, std::io::Error>` when possible,
//! otherwise an `Error::Workspace` (see `crate::error::Error`). Operations
//! are intentionally **simple and synchronous**: the bridge layer decides
//! whether to push them onto a background thread (`std::thread`).

#[cfg(not(windows))]
use std::io::Read;
#[cfg(not(any(windows, target_os = "linux")))]
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::error::Error;

/// Status of a long-running, cancellable operation (see [`copy_tree_progress`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpStatus {
    Done,
    Cancelled,
}

// ---------- Renaming ----------

/// Renames `from` to `new_name` (without changing folder). `new_name` must
/// be a **file name**, not a path (safety: any path component is rejected
/// to avoid unintended moves).
///
/// **Both** separators `/` and `\` are rejected regardless of OS: on
/// Windows `MAIN_SEPARATOR` is `\`, but `/` is also a valid separator there
/// → testing only `MAIN_SEPARATOR` would let `foo/bar` through (a move).
pub fn rename_in_place(from: &Path, new_name: &str) -> Result<PathBuf> {
    if let Err(reason) = check_file_name(new_name) {
        return Err(Error::Workspace(format!(
            "invalid new name: {new_name:?} ({reason:?})"
        )));
    }
    let parent = from
        .parent()
        .ok_or_else(|| Error::Workspace(format!("no parent for {}", from.display())))?;
    let to = parent.join(new_name);
    std::fs::rename(from, &to)?;
    Ok(to)
}

/// Renames `from`, replacing the existing **file** of the same name.
///
/// The replacement is deliberately limited to files (and links treated as
/// files): recursively merging/replacing two folders under the guise of a
/// simple rename would be a far more ambiguous and destructive operation. The
/// replacement is delegated to the OS's atomic primitive (`rename` on Unix /
/// `MoveFileExW` on Windows), never the dangerous `remove_file` then `rename`
/// sequence.
pub fn rename_in_place_replacing_file(from: &Path, new_name: &str) -> Result<PathBuf> {
    if let Err(reason) = check_file_name(new_name) {
        return Err(Error::Workspace(format!(
            "invalid new name: {new_name:?} ({reason:?})"
        )));
    }
    let parent = from
        .parent()
        .ok_or_else(|| Error::Workspace(format!("no parent for {}", from.display())))?;
    let to = parent.join(new_name);
    if from == to {
        return Ok(to);
    }

    let source_meta = std::fs::symlink_metadata(from)?;
    let target_meta = std::fs::symlink_metadata(&to)?;
    if source_meta.is_dir() || target_meta.is_dir() {
        return Err(Error::Workspace(
            "force replace is limited to files".to_string(),
        ));
    }

    std::fs::rename(from, &to)?;
    Ok(to)
}

/// Universal **name** validator (not a path): non-empty, no `/` or `\`
/// separator (rejected on all OSes, see the note on `rename_in_place`), and
/// different from `.` / `..`. Deliberately independent of the filesystem
/// (does not check existence) → reusable anywhere a name is entered:
/// creating/renaming folders and files, **and** bookmark labels
/// (containers / bookmarks) — see the naming popup. The caller adds an
/// existence check where relevant (e.g. `create_entry`).
pub fn is_valid_entry_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != ".."
}

/// Why a name cannot become a directory entry. Returned instead of a plain
/// `false` so the caller can say *what* is wrong: reporting "already taken" for
/// a name the filesystem simply refuses sends the user hunting for a
/// non-existent duplicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameRejection {
    /// Empty, or nothing but whitespace.
    Empty,
    /// Holds a character the filesystem cannot store — see
    /// [`FORBIDDEN_NAME_CHARS`] and the control characters.
    ForbiddenChar,
    /// `.` or `..`, which already denote the folder and its parent.
    DotEntry,
    /// A name Windows keeps for a device, with or without an extension
    /// (`NUL`, `COM1`, `LPT1.txt`, …). Windows-only.
    ReservedDevice,
    /// Windows silently drops a trailing space or dot, so the entry would not
    /// carry the name that was typed. Windows-only.
    TrailingDotOrSpace,
}

/// Characters no entry name may contain on the running platform, as a
/// display-ready list. Every OS rejects its own separators; Windows adds the
/// set reserved by the Win32 naming rules.
///
/// Single source of truth: [`check_file_name`] tests against these very
/// characters, and the interface quotes the same string back to the user.
#[cfg(windows)]
pub const FORBIDDEN_NAME_CHARS: &str = "\\ / : * ? \" < > |";
#[cfg(not(windows))]
pub const FORBIDDEN_NAME_CHARS: &str = "/";

/// The characters above, in matchable form. `\` stays rejected everywhere for
/// the reason given on [`rename_in_place`]: a name is never a path.
const FORBIDDEN_CHARS: &[char] = if cfg!(windows) {
    &['/', '\\', ':', '*', '?', '"', '<', '>', '|']
} else {
    &['/', '\\']
};

/// Names Windows resolves to a device rather than a file, whatever the folder.
/// Creating one fails, or worse, writes to the device.
#[cfg(windows)]
const RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validates a name destined for the **filesystem**, with the running
/// platform's rules.
///
/// Deliberately stricter than [`is_valid_entry_name`], which stays the rule for
/// names that never reach the disk (favourite and container labels): a bookmark
/// may legitimately be called "Draft?" while a file may not.
pub fn check_file_name(name: &str) -> std::result::Result<(), NameRejection> {
    if name.is_empty() {
        return Err(NameRejection::Empty);
    }
    if name == "." || name == ".." {
        return Err(NameRejection::DotEntry);
    }
    // Control characters are unusable on every filesystem and invisible in the
    // field, so they are reported with the other forbidden characters.
    if name.contains(FORBIDDEN_CHARS) || name.contains(|c: char| (c as u32) < 0x20) {
        return Err(NameRejection::ForbiddenChar);
    }
    #[cfg(windows)]
    {
        if name.ends_with(' ') || name.ends_with('.') {
            return Err(NameRejection::TrailingDotOrSpace);
        }
        // The device is matched on the stem: "NUL.txt" is the NUL device too.
        let stem = name.split('.').next().unwrap_or(name);
        if RESERVED_DEVICE_NAMES
            .iter()
            .any(|reserved| stem.eq_ignore_ascii_case(reserved))
        {
            return Err(NameRejection::ReservedDevice);
        }
    }
    Ok(())
}

/// [`check_file_name`] reduced to a yes/no, for the call sites that only gate
/// an operation and have no message to build.
pub fn is_valid_file_name(name: &str) -> bool {
    check_file_name(name).is_ok()
}

/// Creates an entry (a folder if `is_dir`, otherwise an empty file) named `name`
/// in `parent`. Rejects an invalid name ([`check_file_name`]) and a target
/// that **already exists** (never overwrites). Returns the created path.
pub fn create_entry(parent: &Path, name: &str, is_dir: bool) -> Result<PathBuf> {
    if !is_dir {
        return create_file_with_contents(parent, name, &[]);
    }
    let target = free_entry_target(parent, name)?;
    std::fs::create_dir(&target)?;
    Ok(target)
}

/// Creates a file named `name` in `parent` holding `contents`, under the
/// rules of [`create_entry`]: a valid name, nothing already there, never
/// overwritten. A write that fails part-way removes the file it had just
/// created, so no truncated copy is left behind.
pub fn create_file_with_contents(parent: &Path, name: &str, contents: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    let target = free_entry_target(parent, name)?;
    // `create_new` also closes the race window between the check and the
    // creation: a file that appears in the meantime is never truncated, even
    // on a share watched by another application.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)?;
    if let Err(err) = file.write_all(contents) {
        drop(file);
        let _ = std::fs::remove_file(&target);
        return Err(err.into());
    }
    Ok(target)
}

/// Path a new entry named `name` would take in `parent`, once the name is
/// known to be valid and nothing occupies it yet.
fn free_entry_target(parent: &Path, name: &str) -> Result<PathBuf> {
    let name = name.trim();
    if let Err(reason) = check_file_name(name) {
        return Err(Error::Workspace(format!(
            "invalid name: {name:?} ({reason:?})"
        )));
    }
    let target = parent.join(name);
    // `exists()` ignores broken symlinks. `symlink_metadata`, by contrast,
    // treats any directory entry as occupied, which is exactly the rule
    // expected for a creation without replacement.
    match std::fs::symlink_metadata(&target) {
        Ok(_) => Err(Error::Workspace(format!(
            "{} already exists",
            target.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(target),
        Err(err) => Err(err.into()),
    }
}

// ---------- Unique name generation ----------

/// Starting from `original`, finds a free path in the same folder by
/// suffixing `- Copy01`, `- Copy02`, … **after** the name (before a real
/// extension):
///   - `notes.txt`   → `notes - Copy01.txt`, `notes - Copy02.txt`, …
///   - `MyFile 5.7`  → `MyFile 5.7 - Copy01` (`.7` is NOT an extension)
///   - `folder`      → `folder - Copy01`, …
///   - `notes - Copy01.txt` (already a copy) → `notes - Copy02.txt`
///     (suffixes are not stacked `- CopyNN`)
///
/// Returns the **target path** (which does not exist yet at computation time).
/// No anti-race guarantee: to create it, the caller follows up with
/// `copy()` / `rename()` (atomic operations on the OS side).
pub fn unique_sibling(original: &Path) -> PathBuf {
    unique_sibling_where(original, |p| p.exists())
}

/// `unique_sibling` with a caller-supplied notion of an occupied name.
///
/// The default only knows the filesystem, which is not enough when several
/// operations run at once: a name can be free on disk yet already claimed as
/// the destination of a copy still in flight. Callers pass a `taken` that
/// covers those as well, so two concurrent operations never pick the same
/// target.
pub fn unique_sibling_where(original: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let parent = original.parent().unwrap_or(Path::new("."));
    let file_name = original.file_name().and_then(|n| n.to_str()).unwrap_or("");

    // If the original name is already free, keep it as is.
    let candidate = parent.join(file_name);
    if !taken(&candidate) {
        return candidate;
    }

    let (stem, ext) = split_name(file_name);
    let base = strip_copy_suffix(&stem);

    for n in 1..=10_000 {
        let p = parent.join(compose_copy(&base, &ext, n));
        if !taken(&p) {
            return p;
        }
    }
    // Pathological case: 10,000 collisions → timestamped suffix, likely free.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let new_name = if ext.is_empty() {
        format!("{base} - Copy{stamp}")
    } else {
        format!("{base} - Copy{stamp}.{ext}")
    };
    parent.join(new_name)
}

/// Composes `base - CopyNN[.ext]` (NN zero-padded to 2 digits, ≥ 01).
fn compose_copy(base: &str, ext: &str, n: usize) -> String {
    if ext.is_empty() {
        format!("{base} - Copy{n:02}")
    } else {
        format!("{base} - Copy{n:02}.{ext}")
    }
}

/// Strips a trailing `- CopyNN` suffix (NN = digits) to avoid stacking copy
/// markers (`x - Copy01` copied again → `x - Copy02`, not
/// `x - Copy01 - Copy01`).
fn strip_copy_suffix(stem: &str) -> String {
    if let Some(pos) = stem.rfind(" - Copy") {
        let after = &stem[pos + " - Copy".len()..];
        if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
            return stem[..pos].to_string();
        }
    }
    stem.to_string()
}

/// Splits `name` into `(stem, ext)`. Returns `(name, "")` if:
///   - the name starts with `.` (e.g. `.bashrc`),
///   - there is no dot,
///   - or the segment after the last dot contains **no letters**
///     (e.g. `MyFile 5.7`, `data.2024` → `.7`/`.2024` are not extensions).
///
/// So `.jpg`, `.7z`, `.mp3` remain extensions, but not `.7`.
/// Public: reused by the GUI to colorize the extension in the list.
pub fn split_name(name: &str) -> (String, String) {
    if name.starts_with('.') {
        return (name.to_string(), String::new());
    }
    match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.chars().any(|c| c.is_ascii_alphabetic()) => {
            (s.to_string(), e.to_string())
        }
        _ => (name.to_string(), String::new()),
    }
}

/// Extension of a file name FOR TYPING PURPOSES (the "ext" column, sorting by
/// type, filtering by extension), lowercased. Unlike [`split_name`] (dedicated
/// to DISPLAY, which leaves dotfiles whole), treats a dotfile's suffix as an
/// extension: `.gitignore` → `gitignore`, `.config.json` → `json`.
/// Same "at least one letter" guard as `split_name` (`data.2024` → `""`).
/// Empty if there is no dot or the suffix is not relevant.
pub fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, e)) if e.chars().any(|c| c.is_ascii_alphabetic()) => e.to_ascii_lowercase(),
        _ => String::new(),
    }
}

// ---------- Copying ----------

/// **Windows**: attempts to RECREATE the symbolic link `src` → `dst`
/// (`symlink_dir` if the target is a folder, `symlink_file` otherwise), just
/// like the Unix branch. Returns `(recreated, target_is_dir)`. `recreated = false`
/// means creation failed — typically for lack of privilege (Windows symbolic
/// links require developer mode or admin, see `link_into`); the caller must
/// then materialize the target, recursively for a folder.
#[cfg(windows)]
fn try_clone_symlink(src: &Path, dst: &Path) -> (bool, bool) {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    // `metadata` FOLLOWS the link → type of the TARGET (broken link → treated as a file).
    let target_is_dir = std::fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false);
    let created = match std::fs::read_link(src) {
        Ok(target) => {
            if target_is_dir {
                symlink_dir(&target, dst).is_ok()
            } else {
                symlink_file(&target, dst).is_ok()
            }
        }
        Err(_) => false,
    };
    (created, target_is_dir)
}

/// Identity of a directory used to detect loops and self-merges.
///
/// A tree of real directories cannot loop on its own, but two things make one
/// appear: following a directory link that points back up (Windows
/// materialises such a link when it cannot recreate it), and a bind mount that
/// grafts a directory under itself (Linux). Both end as a directory the walk
/// has already entered, so both are caught the same way.
///
/// Unix answers with the device and inode, the identity the filesystem itself
/// uses. Elsewhere the resolved path stands in, which is what `canonicalize`
/// is for.
#[cfg(unix)]
type DirMark = (u64, u64);
#[cfg(not(unix))]
type DirMark = PathBuf;

#[cfg(unix)]
fn dir_mark(path: &Path) -> std::io::Result<DirMark> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|md| (md.dev(), md.ino()))
}

#[cfg(not(unix))]
fn dir_mark(path: &Path) -> std::io::Result<DirMark> {
    std::fs::canonicalize(path)
}

/// Checks whether two existing directory paths resolve to the same directory.
pub fn same_directory(left: &Path, right: &Path) -> std::io::Result<bool> {
    Ok(dir_mark(left)? == dir_mark(right)?)
}

/// The error a walk reports instead of descending into itself for ever.
fn loops_back(path: &Path) -> Error {
    Error::Workspace(format!(
        "{} is already part of this copy; descending into it would never end",
        path.display()
    ))
}

/// Copies a regular file while retaining its modification time. Windows'
/// native copy already preserves it; other platforms restore it explicitly.
fn copy_file_preserving_mtime(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(not(windows))]
    let modified = std::fs::metadata(src)?.modified().ok();
    std::fs::copy(src, dst)?;
    #[cfg(not(windows))]
    match std::fs::File::open(dst) {
        Ok(file) => preserve_modified_time(&file, modified),
        Err(error) => {
            tracing::warn!(%error, "could not open copied file to preserve modification time")
        }
    }
    Ok(())
}

/// Metadata restoration is best-effort: a filesystem that cannot represent
/// the timestamp must not turn a complete copy into a failed content transfer.
#[cfg(not(windows))]
fn preserve_modified_time(file: &std::fs::File, modified: Option<std::time::SystemTime>) {
    if let Some(modified) = modified
        && let Err(error) = file.set_modified(modified)
    {
        tracing::warn!(%error, "could not preserve copied file modification time");
    }
}

/// Recursive copy of `src` to `dst`. `dst` must not exist.
/// For folders, recreates the tree; for files, `std::fs::copy`.
pub fn copy_path(src: &Path, dst: &Path) -> Result<()> {
    // Same reasoning as `copy_tree_progress`: only a followed directory link
    // can make the walk re-enter itself, so the chain of real directories
    // already entered is what stops it.
    let mut entered: Vec<DirMark> = Vec::new();
    copy_path_inner(src, dst, &mut entered)
}

fn copy_path_inner(src: &Path, dst: &Path, entered: &mut Vec<DirMark>) -> Result<()> {
    let metadata = std::fs::symlink_metadata(src)?;
    if metadata.file_type().is_symlink() {
        // Copy the link as-is (re-creation of the link).
        #[cfg(unix)]
        {
            let target = std::fs::read_link(src)?;
            std::os::unix::fs::symlink(target, dst)?;
            return Ok(());
        }
        #[cfg(windows)]
        {
            let (cloned, target_is_dir) = try_clone_symlink(src, dst);
            if cloned {
                return Ok(());
            }
            // Insufficient privilege → materialize the TARGET. For a folder,
            // recursively copy the RESOLVED target (canonicalize → real folder,
            // not a link → no infinite recursion). For a file, `fs::copy`
            // follows `src` and copies the target's content.
            if target_is_dir {
                // Materialising follows the link out of the tree being copied.
                // Where it lands is checked on entry like any other directory.
                return copy_path_inner(&std::fs::canonicalize(src)?, dst, entered);
            }
            copy_file_preserving_mtime(src, dst)?;
            return Ok(());
        }
        #[cfg(not(any(unix, windows)))]
        {
            copy_file_preserving_mtime(src, dst)?;
            return Ok(());
        }
    }

    if metadata.is_dir() {
        let mark = dir_mark(src).ok();
        if let Some(mark) = mark.as_ref()
            && entered.contains(mark)
        {
            return Err(loops_back(src));
        }
        std::fs::create_dir(dst)?;
        // Moved rather than cloned: the mark is a pair of integers on Unix and
        // a path elsewhere, and only one of the two would tolerate a clone.
        let marked = mark.is_some();
        if let Some(mark) = mark {
            entered.push(mark);
        }
        let walk = (|| -> Result<()> {
            for entry in std::fs::read_dir(src)? {
                let entry = entry?;
                let src_child = entry.path();
                let dst_child = dst.join(entry.file_name());
                copy_path_inner(&src_child, &dst_child, entered)?;
            }
            Ok(())
        })();
        if marked {
            entered.pop();
        }
        walk?;
    } else {
        copy_file_preserving_mtime(src, dst)?;
    }
    Ok(())
}

/// Recursive size (bytes) of a file/folder, used to pre-scan for a progress
/// bar. Symbolic links count as 0 (the link is recreated, not its target).
/// Best-effort: any access error counts as 0.
pub fn path_size(path: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if md.file_type().is_symlink() {
        0
    } else if md.is_dir() {
        let mut total = 0;
        if let Ok(rd) = std::fs::read_dir(path) {
            for entry in rd.flatten() {
                total += path_size(&entry.path());
            }
        }
        total
    } else {
        md.len()
    }
}

/// Recursive copy of `src` to `dst` (which must not exist) with:
///   - **byte reporting**: `on_bytes(delta)` is called as writing progresses,
///   - **cooperative cancellation**: `cancel()` is checked at file boundaries
///     AND during the copy of a large file (in chunks, see
///     `COPY_BUF_BYTES`).
///
/// If cancelled while writing a file, the partial file is deleted (a
/// truncated file is never left behind).
/// `on_skipped` is called for each entry the walk could not copy — a file held
/// by another program, one the account may not read. Such an entry is reported
/// and stepped over rather than ending the copy: its siblings have nothing to
/// do with it, and a folder of a thousand files should not be lost to one of
/// them. Only a failure on the root itself is returned as an error, since there
/// is then nothing to continue with.
pub fn copy_tree_progress(
    src: &Path,
    dst: &Path,
    on_bytes: &mut dyn FnMut(u64),
    on_skipped: &mut dyn FnMut(&Path, &crate::Error),
    cancel: &dyn Fn() -> bool,
) -> Result<OpStatus> {
    // The directories this branch has already entered, so it can refuse to
    // enter one of them a second time. See `DirMark`.
    let mut entered: Vec<DirMark> = Vec::new();
    copy_tree_inner(src, dst, on_bytes, on_skipped, cancel, &mut entered)
}

fn copy_tree_inner(
    src: &Path,
    dst: &Path,
    on_bytes: &mut dyn FnMut(u64),
    on_skipped: &mut dyn FnMut(&Path, &crate::Error),
    cancel: &dyn Fn() -> bool,
    entered: &mut Vec<DirMark>,
) -> Result<OpStatus> {
    if cancel() {
        return Ok(OpStatus::Cancelled);
    }
    let md = std::fs::symlink_metadata(src)?;

    if md.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = std::fs::read_link(src)?;
            std::os::unix::fs::symlink(target, dst)?;
        }
        #[cfg(windows)]
        {
            let (cloned, target_is_dir) = try_clone_symlink(src, dst);
            if !cloned {
                // Insufficient privilege: materialize the target with byte
                // tracking and cancellation support. See `copy_path`.
                if target_is_dir {
                    // Materialising follows the link out of the tree being
                    // copied. Where it lands is checked on entry like any
                    // other directory, and a refusal is reported as an entry
                    // the copy could not take — so the rest still lands.
                    return copy_tree_inner(
                        &std::fs::canonicalize(src)?,
                        dst,
                        on_bytes,
                        on_skipped,
                        cancel,
                        entered,
                    );
                }
                return copy_file_progress(src, dst, on_bytes, cancel);
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            copy_file_preserving_mtime(src, dst)?;
        }
        return Ok(OpStatus::Done);
    }

    if md.is_dir() {
        let mark = dir_mark(src).ok();
        if let Some(mark) = mark.as_ref()
            && entered.contains(mark)
        {
            return Err(loops_back(src));
        }
        std::fs::create_dir(dst)?;
        // Moved rather than cloned: the mark is a pair of integers on Unix and
        // a path elsewhere, and only one of the two would tolerate a clone.
        let marked = mark.is_some();
        if let Some(mark) = mark {
            entered.push(mark);
        }
        let walk = (|| -> Result<OpStatus> {
            for entry in std::fs::read_dir(src)? {
                let entry = entry?;
                if cancel() {
                    return Ok(OpStatus::Cancelled);
                }
                let child = entry.path();
                match copy_tree_inner(
                    &child,
                    &dst.join(entry.file_name()),
                    on_bytes,
                    on_skipped,
                    cancel,
                    entered,
                ) {
                    Ok(OpStatus::Cancelled) => return Ok(OpStatus::Cancelled),
                    Ok(OpStatus::Done) => {}
                    // Reported, then stepped over: the rest of the folder is
                    // copied, which is what the user asked for.
                    Err(err) => on_skipped(&child, &err),
                }
            }
            Ok(OpStatus::Done)
        })();
        if marked {
            entered.pop();
        }
        walk
    } else {
        copy_file_progress(src, dst, on_bytes, cancel)
    }
}

/// Merges folder `src` into the existing folder `dst`, as a file manager does
/// when a folder is pasted onto one of the same name:
///   - what `dst` lacks is copied, or moved when `moving` (a rename, the copy
///     taking over when the two sides are on different volumes);
///   - a folder present on both sides is merged in turn;
///   - a file present on both sides is replaced, the old one handed to
///     `discard` first (the trash, for the interface);
///   - a file facing a folder cannot be merged nor replaced without losing
///     one of them: the pasted one lands beside it under a free name.
///
/// Links are never followed into on the destination side: one met there is
/// treated as a file, so a merge never writes outside `dst`. Reporting,
/// skipping and cancellation follow `copy_tree_progress`. A move leaves in
/// `src` what it copied rather than renamed; the caller removes `src` once
/// nothing was skipped, as after a copy across volumes.
/// Each pair of folders must resolve to distinct directories before merging.
pub fn merge_tree_progress(
    src: &Path,
    dst: &Path,
    moving: bool,
    on_bytes: &mut dyn FnMut(u64),
    on_skipped: &mut dyn FnMut(&Path, &crate::Error),
    discard: &mut dyn FnMut(&Path) -> Result<()>,
    cancel: &dyn Fn() -> bool,
) -> Result<OpStatus> {
    let mut entered: Vec<DirMark> = Vec::new();
    let mut merge = Merge {
        moving,
        on_bytes,
        on_skipped,
        discard,
        cancel,
    };
    merge.folder(src, dst, &mut entered)
}

/// What one merge carries down its folders.
struct Merge<'a> {
    moving: bool,
    on_bytes: &'a mut dyn FnMut(u64),
    on_skipped: &'a mut dyn FnMut(&Path, &crate::Error),
    discard: &'a mut dyn FnMut(&Path) -> Result<()>,
    cancel: &'a dyn Fn() -> bool,
}

impl Merge<'_> {
    fn folder(&mut self, src: &Path, dst: &Path, entered: &mut Vec<DirMark>) -> Result<OpStatus> {
        if (self.cancel)() {
            return Ok(OpStatus::Cancelled);
        }
        let mark = dir_mark(src)?;
        if mark == dir_mark(dst)? {
            return Err(Error::Workspace(format!(
                "cannot merge {} into itself",
                src.display()
            )));
        }
        if entered.contains(&mark) {
            return Err(loops_back(src));
        }
        entered.push(mark);
        let walk = (|| -> Result<OpStatus> {
            for entry in std::fs::read_dir(src)? {
                let entry = entry?;
                if (self.cancel)() {
                    return Ok(OpStatus::Cancelled);
                }
                let child = entry.path();
                match self.entry(&child, &dst.join(entry.file_name()), entered) {
                    Ok(OpStatus::Cancelled) => return Ok(OpStatus::Cancelled),
                    Ok(OpStatus::Done) => {}
                    Err(err) => (self.on_skipped)(&child, &err),
                }
            }
            Ok(OpStatus::Done)
        })();
        entered.pop();
        walk
    }

    fn entry(
        &mut self,
        child: &Path,
        target: &Path,
        entered: &mut Vec<DirMark>,
    ) -> Result<OpStatus> {
        let existing = match std::fs::symlink_metadata(target) {
            Ok(existing) => existing,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return self.place(child, target, entered);
            }
            Err(err) => return Err(err.into()),
        };
        let pasted_dir = std::fs::symlink_metadata(child)?.is_dir();
        match (pasted_dir, existing.is_dir()) {
            (true, true) => self.folder(child, target, entered),
            (false, false) => {
                (self.discard)(target)?;
                self.place(child, target, entered)
            }
            _ => {
                let beside = unique_sibling(target);
                self.place(child, &beside, entered)
            }
        }
    }

    /// Puts `child` at `target`, which is free: renamed when moving and the
    /// volume allows it, copied otherwise.
    fn place(
        &mut self,
        child: &Path,
        target: &Path,
        entered: &mut Vec<DirMark>,
    ) -> Result<OpStatus> {
        if self.moving && std::fs::rename(child, target).is_ok() {
            return Ok(OpStatus::Done);
        }
        copy_tree_inner(
            child,
            target,
            self.on_bytes,
            self.on_skipped,
            self.cancel,
            entered,
        )
    }
}

/// Maximum bytes per transfer before checking cancellation and reporting
/// progress again. Large chunks limit per-call overhead on network mounts.
/// Linux can transfer them inside the kernel without allocating this buffer.
/// Windows uses the native copy callback instead.
#[cfg(not(windows))]
const COPY_BUF_BYTES: usize = 4 * 1024 * 1024;

#[cfg(not(windows))]
fn copy_file_progress(
    src: &Path,
    dst: &Path,
    on_bytes: &mut dyn FnMut(u64),
    cancel: &dyn Fn() -> bool,
) -> Result<OpStatus> {
    let mut reader = std::fs::File::open(src)?;
    let source_metadata = reader.metadata()?;
    let mut writer = std::fs::File::create(dst)?;
    #[cfg(not(target_os = "linux"))]
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    let outcome = loop {
        if cancel() {
            break Ok(OpStatus::Cancelled);
        }
        // Keep the concrete File and Take types visible to std::io::copy so
        // Linux can use copy_file_range/sendfile and filesystem acceleration.
        // The standard library falls back when an accelerated path is unavailable.
        #[cfg(target_os = "linux")]
        let transferred = std::io::copy(
            &mut Read::by_ref(&mut reader).take(COPY_BUF_BYTES as u64),
            &mut writer,
        );
        #[cfg(not(target_os = "linux"))]
        let transferred = reader.read(&mut buf).and_then(|n| {
            writer.write_all(&buf[..n])?;
            Ok(n as u64)
        });
        let n = match transferred {
            Ok(0) => break Ok(OpStatus::Done),
            Ok(n) => n,
            Err(err) => break Err(Error::from(err)),
        };
        on_bytes(n);
    };
    // Anything but a clean end of file leaves a truncated destination, which
    // looks exactly like a complete copy. Since the walk now steps over a
    // failing entry and carries on, those remains must not survive to be taken
    // for one: they go before the outcome is reported. Windows needs no
    // equivalent — `CopyFileExW` deletes its own partial target.
    if !matches!(outcome, Ok(OpStatus::Done)) {
        drop(writer);
        let _ = std::fs::remove_file(dst);
        return outcome;
    }
    // Restore the timestamp after the final write, before applying read-only
    // permissions. Capture it before copying so the read cannot affect it.
    preserve_modified_time(&writer, source_metadata.modified().ok());
    let _ = std::fs::set_permissions(dst, source_metadata.permissions());
    Ok(OpStatus::Done)
}

/// Copy of A SINGLE file via `CopyFileExW` — the same engine as Explorer:
/// pipelined I/O (reads/writes in parallel), and on an SMB share, **server-side**
/// copy (`FSCTL_SRV_COPYCHUNK`) when source and target live on the same server.
/// Progress goes through the native callback; `PROGRESS_CANCEL` interrupts the
/// operation and deletes the partial target. Attributes, including read-only,
/// are copied by the API.
#[cfg(windows)]
fn copy_file_progress(
    src: &Path,
    dst: &Path,
    on_bytes: &mut dyn FnMut(u64),
    cancel: &dyn Fn() -> bool,
) -> Result<OpStatus> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CopyFileExW(
            existing: *const u16,
            new: *const u16,
            progress: Option<CopyProgress>,
            data: *mut core::ffi::c_void,
            cancel_flag: *mut i32,
            flags: u32,
        ) -> i32;
    }
    // `LPPROGRESS_ROUTINE` — called for each chunk copied (CALLBACK_CHUNK_FINISHED).
    type CopyProgress = unsafe extern "system" fn(
        total: i64,
        transferred: i64,
        stream_size: i64,
        stream_transferred: i64,
        stream_num: u32,
        reason: u32,
        h_src: isize,
        h_dst: isize,
        data: *mut core::ffi::c_void,
    ) -> u32;
    const PROGRESS_CONTINUE: u32 = 0;
    const PROGRESS_CANCEL: u32 = 1;
    const ERROR_REQUEST_ABORTED: i32 = 1235;

    // The C callback receives the TOTAL transferred; the DELTA is handed to
    // `on_bytes` (existing contract) via this context passed through `data`.
    struct Ctx<'a> {
        on_bytes: &'a mut dyn FnMut(u64),
        cancel: &'a dyn Fn() -> bool,
        last: u64,
    }
    unsafe extern "system" fn progress(
        _total: i64,
        transferred: i64,
        _stream_size: i64,
        _stream_transferred: i64,
        _stream_num: u32,
        _reason: u32,
        _h_src: isize,
        _h_dst: isize,
        data: *mut core::ffi::c_void,
    ) -> u32 {
        unsafe {
            let ctx = &mut *(data as *mut Ctx);
            if (ctx.cancel)() {
                return PROGRESS_CANCEL; // CopyFileExW deletes the partial target
            }
            let done = transferred as u64;
            if done > ctx.last {
                (ctx.on_bytes)(done - ctx.last);
                ctx.last = done;
            }
            PROGRESS_CONTINUE
        }
    }

    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let src_w = wide(src);
    let dst_w = wide(dst);
    let mut ctx = Ctx {
        on_bytes,
        cancel,
        last: 0,
    };
    // flags = 0: overwrites an existing target; the caller has already
    // resolved name conflicts.
    let ok = unsafe {
        CopyFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            Some(progress),
            &mut ctx as *mut Ctx as *mut core::ffi::c_void,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_REQUEST_ABORTED) {
            return Ok(OpStatus::Cancelled); // cancelled via PROGRESS_CANCEL
        }
        return Err(err.into());
    }
    Ok(OpStatus::Done)
}

/// Creates a **link** to `src` in `dst_dir` (unique name on conflict). Cross-OS:
///   - **Linux**: symbolic link (`symlink`), valid for both files AND folders,
///     across filesystems and mounts.
///   - **Windows**: a symbolic link when allowed (Developer Mode / admin — the
///     only Windows link that crosses volumes and network shares), otherwise a
///     hard link for a file or a junction for a folder on the same volume. See
///     `windows_link`.
///
/// Returns the path of the created link.
pub fn link_into(src: &Path, dst_dir: &Path) -> Result<PathBuf> {
    let name = src
        .file_name()
        .ok_or_else(|| Error::Workspace(format!("no file name for {}", src.display())))?;
    let target = unique_sibling(&dst_dir.join(name));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, &target)?;
    }
    #[cfg(windows)]
    {
        windows_link(src, &target)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = &target;
        return Err(Error::Workspace(
            "link_into is not supported on this platform".into(),
        ));
    }
    Ok(target)
}

/// Creates a link at an EXACT path `dst_path` (chosen name) pointing to `src`,
/// with the SAME mechanism as [`link_into`] (Unix symlink; on Windows a symbolic
/// link when allowed, else a hard link / junction on the same volume). Rejects an
/// already-existing target (never overwrites). Used by the "Create shortcut" menu
/// (symlink tab), which targets the current folder with a given name.
pub fn link_as(src: &Path, dst_path: &Path) -> Result<()> {
    if dst_path.exists() {
        return Err(Error::Workspace(format!(
            "{} already exists",
            dst_path.display()
        )));
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst_path)?;
    }
    #[cfg(windows)]
    {
        windows_link(src, dst_path)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        return Err(Error::Workspace(
            "link_as is not supported on this platform".into(),
        ));
    }
    Ok(())
}

/// Creates a symbolic link `link` → `target` through Win32, asking for the
/// unprivileged flag so it also succeeds under **Developer Mode** (no admin).
/// A symbolic link is the only Windows link that spans volumes (USB sticks,
/// network shares) and, like on Unix, covers both files and folders. Windows
/// older than 10 1703 rejects the unprivileged flag with `ERROR_INVALID_PARAMETER`;
/// we retry without it there (an admin token is then required).
#[cfg(windows)]
fn create_symlink_win(link: &Path, target: &Path, is_dir: bool) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateSymbolicLinkW(symlink: *const u16, target: *const u16, flags: u32) -> u8;
    }
    const FLAG_DIRECTORY: u32 = 0x1;
    const FLAG_ALLOW_UNPRIVILEGED_CREATE: u32 = 0x2;
    const ERROR_INVALID_PARAMETER: i32 = 87;

    // Null-terminated UTF-16, byte-exact for non-ASCII paths.
    let to_wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let link_w = to_wide(link);
    let target_w = to_wide(target);
    let base = if is_dir { FLAG_DIRECTORY } else { 0 };

    let attempt = |flags: u32| -> std::io::Result<()> {
        let ok = unsafe { CreateSymbolicLinkW(link_w.as_ptr(), target_w.as_ptr(), flags) };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };

    match attempt(base | FLAG_ALLOW_UNPRIVILEGED_CREATE) {
        Ok(()) => Ok(()),
        // Legacy Windows that doesn't know the unprivileged flag → retry plain.
        Err(e) if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER) => attempt(base),
        Err(e) => Err(e),
    }
}

/// Creates a Windows junction `link` → `src` (folders only, local volume) WITHOUT
/// exposing the paths to `cmd`'s metacharacter parsing. `mklink /J` is a `cmd`
/// built-in, so it must run under `cmd /C`; cmd interprets `& | < > ( ) ^` BEFORE
/// splitting argv, so a folder such as `R&D` would otherwise break the command and
/// a crafted name could inject a second one. Both paths are wrapped in double
/// quotes, built as an `OsString` (so non-ASCII paths stay byte-exact) and passed
/// via `raw_arg` (Rust auto-quotes only args containing spaces); cmd treats a
/// quoted run as one literal token, and Windows paths cannot contain `"`, so the
/// quoting cannot be escaped out of. (`%VAR%` is still expanded by cmd inside
/// quotes, so a folder literally named after a defined variable could mis-target —
/// a wrong link, never code execution.)
#[cfg(windows)]
fn windows_junction(src: &Path, link: &Path) -> Result<()> {
    use std::ffi::OsString;
    use std::os::windows::process::CommandExt;
    let mut cmdline = OsString::from("/C mklink /J \"");
    cmdline.push(link.as_os_str());
    cmdline.push("\" \"");
    cmdline.push(src.as_os_str());
    cmdline.push("\"");
    let status = std::process::Command::new("cmd")
        .raw_arg(&cmdline)
        .status()
        .map_err(|e| Error::Workspace(format!("spawn mklink: {e}")))?;
    if !status.success() {
        return Err(Error::Workspace(format!(
            "mklink /J failed for {}",
            link.display()
        )));
    }
    Ok(())
}

/// Creates a Windows link named `link` pointing at `src`.
///
/// A **symbolic link** is tried first: it matches the Unix behaviour (one kind
/// of link for files and folders), points to a path like a shortcut, and — key
/// here — is the only Windows link that crosses volumes (USB, network shares).
/// It needs Developer Mode or admin. Without that privilege it fails, and we
/// fall back to a link that needs none but is **volume-local**: a hard link for
/// a file, a junction for a folder. If both fail (e.g. a cross-volume drop with
/// no Developer Mode, or a target filesystem without reparse points), the error
/// carries BOTH reasons so the caller can surface a meaningful message.
#[cfg(windows)]
fn windows_link(src: &Path, link: &Path) -> Result<()> {
    let is_dir = src.is_dir();
    let Err(sym_err) = create_symlink_win(link, src, is_dir) else {
        return Ok(());
    };
    let fallback = if is_dir {
        windows_junction(src, link)
    } else {
        std::fs::hard_link(src, link).map_err(Error::Io)
    };
    if let Err(fb_err) = fallback {
        return Err(Error::Operation {
            message: format!(
                "cannot link {} to {}; symbolic link also failed: {sym_err}",
                link.display(),
                src.display()
            ),
            source: Box::new(fb_err),
        });
    }
    Ok(())
}

/// Duplicates `src` in the same location with a unique suffix.
pub fn duplicate(src: &Path) -> Result<PathBuf> {
    let target = unique_sibling(src);
    copy_path(src, &target)?;
    Ok(target)
}

// ---------- Deletion ----------

/// Result of a trash request.
///
/// Windows network shares have no recycle bin: after GUI confirmation, the
/// same route then performs a permanent deletion. This distinction prevents
/// the calling layer from offering a misleading Ctrl+Z.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrashDisposition {
    Trashed,
    PermanentlyDeleted,
}

/// Permanent deletion, recursive for a REAL folder. **No recycle bin.**
///
/// A reparse point — a symlink OR a Windows junction — is removed as a LINK and
/// never recursed into (recursing would delete the TARGET's contents). A
/// *directory* reparse point needs `remove_dir` on Windows: `remove_file` fails
/// on it (the bug this guards against), while `remove_dir_all` would follow it
/// into the target. A file symlink uses `remove_file`. On Unix, `remove_file`
/// unlinks any symlink and `symlink_metadata` never reports a symlink as a dir.
pub fn permanent_delete(path: &Path) -> Result<()> {
    let md = std::fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        let attrs = md.file_attributes();
        let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            // Symlink/junction → drop the link itself, never its target.
            if is_dir {
                std::fs::remove_dir(path)?;
            } else {
                std::fs::remove_file(path)?;
            }
        } else if is_dir {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
    }
    #[cfg(not(windows))]
    {
        if md.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            // Regular file OR any symlink (unlinked, target untouched).
            std::fs::remove_file(path)?;
        }
    }
    forget_trash_info(path);
    Ok(())
}

// ---------- FreeDesktop trash contents ----------
//
// A FreeDesktop trash is a directory holding `files/`, where each trashed item
// lives under a unique name, and `info/`, where `<name>.trashinfo` records its
// original location and deletion date. File managers list the trash from
// `info/`, so an item and its record must leave together. The trash of the
// home volume is `$XDG_DATA_HOME/Trash`; other volumes use `$topdir/.Trash/$uid`
// or `$topdir/.Trash-$uid`. Favnyr can browse these directories like any other,
// which is how an item already in the trash can be selected.

/// Is `dir` the root of a FreeDesktop trash? Decided from its name, then from
/// the presence of its `info` directory, so the disk is only touched for a
/// directory that already carries a trash name.
fn is_trash_root(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let is_uid = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let named = name == "Trash"
        || name.strip_prefix(".Trash-").is_some_and(is_uid)
        || (is_uid(name)
            && dir
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|p| p == ".Trash"));
    named && dir.join("info").is_dir()
}

/// Root of the FreeDesktop trash whose `files` directory is `dir`, if any.
fn trash_root_of_files_dir(dir: &Path) -> Option<&Path> {
    if dir.file_name()? != "files" {
        return None;
    }
    dir.parent().filter(|root| is_trash_root(root))
}

/// Is `path` stored in a FreeDesktop trash, as a trashed item or anywhere
/// inside a trashed folder? Sending such a path to the trash again would only
/// move it within the trash under a new record, so deletion there must be
/// permanent. Lexical walk over the ancestors; see [`is_trash_root`] for the
/// only disk access.
pub fn is_in_trash(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .any(|dir| trash_root_of_files_dir(dir).is_some())
}

/// Record kept by the FreeDesktop trash for `path`, when `path` is a trashed
/// item itself (directly in `files/`). Content inside a trashed folder has no
/// record of its own.
fn trash_info_path(path: &Path) -> Option<PathBuf> {
    let root = trash_root_of_files_dir(path.parent()?)?;
    let mut record = path.file_name()?.to_os_string();
    record.push(".trashinfo");
    Some(root.join("info").join(record))
}

/// Removes the trash record of an item that has just been deleted, so file
/// managers no longer list it. A missing record is not an error. Any other
/// failure is logged only: the item itself is already gone, which is what the
/// caller asked for.
fn forget_trash_info(path: &Path) {
    let Some(record) = trash_info_path(path) else {
        return;
    };
    match std::fs::remove_file(&record) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(error = %err, path = %record.display(), "trash record not removed");
        }
    }
}

/// Sends a file/folder to the trash — **cross-platform** via the `trash`
/// crate:
///   - **Linux**: FreeDesktop spec (`~/.local/share/Trash`, + volume
///     support), without depending on an external tool like `gio`.
///   - **Windows**: Recycle Bin via `IFileOperation`.
///
/// On failure (trash unavailable, volume without a recycle bin…), the error
/// is propagated; the caller can then offer permanent deletion with
/// confirmation.
pub fn trash_with_disposition(path: &Path) -> Result<TrashDisposition> {
    // Windows network volumes have no recycle bin. The GUI therefore confirms
    // permanent deletion before this call. `IFileOperation` is avoided for these
    // paths: verbatim UNC paths are not reliably accepted, and its modal
    // warning cannot be attached to the window from the operation thread.
    #[cfg(windows)]
    if crate::places::is_network_path(path) {
        permanent_delete(path)?;
        return Ok(TrashDisposition::PermanentlyDeleted);
    }
    // Already in a trash: trashing it again would only move it inside the
    // trash under a new record. The GUI confirms permanent deletion first.
    if is_in_trash(path) {
        permanent_delete(path)?;
        return Ok(TrashDisposition::PermanentlyDeleted);
    }
    trash::delete(path)
        .map(|()| TrashDisposition::Trashed)
        .map_err(|source| Error::Trash {
            path: path.to_path_buf(),
            source,
        })
}

/// Legacy variant preserving the old unit signature.
pub fn trash(path: &Path) -> Result<()> {
    trash_with_disposition(path).map(|_| ())
}

/// Failures while restoring an item from the trash. The GUI translates their
/// categories; native details remain available for logging. Restore failures
/// retain the typed source so filesystem refusal categories are preserved.
#[derive(Debug)]
pub enum TrashError {
    /// Could not enumerate the OS trash.
    ListFailed(String),
    /// No trashed item matches the requested original path.
    ItemNotFound,
    /// The OS refused to restore the matched item.
    RestoreFailed(Error),
    /// No implementation for this OS.
    PlatformUnsupported,
}

/// Restores from the trash the most recently deleted item whose original
/// path matches `original_path` exactly.
///
/// `trash::delete` does not return the identifier created by the OS. Favnyr's
/// lightweight history is therefore associated with the original path, and
/// the most recent occurrence is picked here. The operation is available on
/// Windows and on FreeDesktop Linux environments, without an external tool.
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
pub fn restore_from_trash(original_path: &Path) -> std::result::Result<(), TrashError> {
    let items = trash::os_limited::list().map_err(|e| TrashError::ListFailed(e.to_string()))?;
    // The FreeDesktop trash (Linux) records the **canonicalized** original
    // path (symbolic links resolved — e.g. `/home` → `/var/home` on Fedora
    // Atomic), whereas Favnyr recorded the navigation path as-is. A version
    // whose PARENT (which still exists after trashing) has its links resolved
    // is therefore also accepted. The raw match is still tried first
    // (Windows: Recycle Bin already returns the clean path).
    let resolved = resolve_parent_symlinks(original_path);
    let item = items
        .into_iter()
        .filter(|item| {
            let ip = item.original_path();
            paths_equal(&ip, original_path) || paths_equal(&ip, &resolved)
        })
        .max_by_key(|item| item.time_deleted)
        .ok_or(TrashError::ItemNotFound)?;
    trash::os_limited::restore_all(std::iter::once(item)).map_err(|source| {
        TrashError::RestoreFailed(Error::Trash {
            path: original_path.to_path_buf(),
            source,
        })
    })
}

/// Resolves the symbolic links of `p`'s **parent** (which still exists even
/// if `p` has been trashed) then rejoins the file name. Used to match the
/// canonicalized original path stored by the trash. If the parent is
/// missing/unresolvable, returns `p` unchanged (safe fallback).
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
fn resolve_parent_symlinks(p: &Path) -> PathBuf {
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            std::fs::canonicalize(parent)
                .map(|cp| cp.join(name))
                .unwrap_or_else(|_| p.to_path_buf())
        }
        _ => p.to_path_buf(),
    }
}

/// Lexical comparison following the platform's usual rules, without
/// `canonicalize` or disk access (hence safe on a slow network share).
pub fn paths_equal(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Is `path` `ancestor` itself, or somewhere inside it? Compares component by
/// component, so a shared spelling prefix is never mistaken for containment
/// (`/ab/c` is not inside `/a`), and follows the platform's case rules like
/// [`paths_equal`]. Lexical: no `canonicalize`, hence safe on a slow share.
///
/// The rule an operation needs before copying or moving an item: a destination
/// inside its own source makes the walk keep meeting the copy it has just
/// created, and recurse until the path length or the disk gives out.
pub fn is_within(path: &Path, ancestor: &Path) -> bool {
    let mut here = path.components();
    for expected in ancestor.components() {
        let Some(actual) = here.next() else {
            return false; // `path` is shorter: it cannot contain `ancestor`
        };
        #[cfg(windows)]
        let same = actual
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.as_os_str().to_string_lossy());
        #[cfg(not(windows))]
        let same = actual == expected;
        if !same {
            return false;
        }
    }
    true
}

/// Rewrites `path` from one tree root to another, preserving its relative
/// suffix. The comparison follows [`is_within`], including Windows' usual
/// case-insensitivity, and performs no filesystem access.
pub fn relocated_path(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    if !is_within(path, from) {
        return None;
    }
    let suffix = path
        .components()
        .skip(from.components().count())
        .collect::<PathBuf>();
    Some(if suffix.as_os_str().is_empty() {
        to.to_path_buf()
    } else {
        to.join(suffix)
    })
}

/// Platforms without a restore API exposed by `trash::os_limited`.
#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
pub fn restore_from_trash(_original_path: &Path) -> std::result::Result<(), TrashError> {
    Err(TrashError::PlatformUnsupported)
}

/// Empties the trash (**permanent** deletion of all its contents).
/// Cross-OS via `trash::os_limited` (FreeDesktop on Linux, Recycle Bin on
/// Windows). **Destructive**: the caller must confirm before calling.
/// Log-only failure (never shown in the UI as-is): the message stays in
/// English on purpose (`favnyr-core` has no i18n of its own).
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
pub fn empty_trash() -> Result<()> {
    let items = trash::os_limited::list()
        .map_err(|e| Error::Workspace(format!("listing the trash: {e}")))?;
    trash::os_limited::purge_all(items)
        .map_err(|e| Error::Workspace(format!("emptying the trash: {e}")))
}

/// Platforms without `os_limited` support (e.g. macOS): not implemented.
#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
pub fn empty_trash() -> Result<()> {
    Err(Error::Workspace(
        "empty_trash is not supported on this platform".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tempdir() -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "favnyr-ops-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn path_equality_follows_platform_case_rules_without_io() {
        #[cfg(windows)]
        assert!(paths_equal(
            Path::new(r"C:\Users\User\Pictures"),
            Path::new(r"c:\users\user\pictures")
        ));
        #[cfg(not(windows))]
        assert!(!paths_equal(
            Path::new("/home/User/Pictures"),
            Path::new("/home/user/pictures")
        ));
    }

    #[test]
    fn relocated_path_rewrites_only_the_selected_tree() {
        let source = Path::new("root").join("directory_a");
        let destination = Path::new("root").join("directory_b");
        assert_eq!(
            relocated_path(&source, &source, &destination),
            Some(destination.clone())
        );
        assert_eq!(
            relocated_path(&source.join("nested/my_file.txt"), &source, &destination),
            Some(destination.join("nested/my_file.txt"))
        );
        assert_eq!(
            relocated_path(Path::new("root/directory_ab"), &source, &destination),
            None
        );
    }

    fn write_file(p: &Path, content: &[u8]) {
        let mut f = std::fs::File::create(p).unwrap();
        f.write_all(content).unwrap();
    }

    #[test]
    fn copy_path_handles_directory_symlink() {
        // Depending on link-creation privilege, the copy produces either a
        // link or materialized content. In both cases, `dst` must be an
        // existing folder containing the target file.
        let dir = tempdir();
        let real = dir.join("realdir");
        std::fs::create_dir_all(&real).unwrap();
        write_file(&real.join("a.txt"), b"hello");
        let link = dir.join("linkdir");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&real, &link).is_ok();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(&real, &link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let made = false;
        if made {
            let dst = dir.join("copied");
            copy_path(&link, &dst).expect("copying a directory link must not fail");
            // `dst` exists and behaves like a folder (link followed or copied).
            assert!(dst.exists(), "the copy must exist");
            assert!(std::fs::metadata(&dst).map(|m| m.is_dir()).unwrap_or(false));
            assert!(
                dst.join("a.txt").exists(),
                "the target's contents must be reachable"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Builds `<root>/files/<name>` and its `<root>/info/<name>.trashinfo`.
    fn trashed_item(root: &Path, name: &str, is_dir: bool) -> (PathBuf, PathBuf) {
        std::fs::create_dir_all(root.join("files")).unwrap();
        std::fs::create_dir_all(root.join("info")).unwrap();
        let item = root.join("files").join(name);
        if is_dir {
            std::fs::create_dir_all(item.join("folder02")).unwrap();
            std::fs::write(item.join("folder02").join("inner.txt"), b"x").unwrap();
        } else {
            std::fs::write(&item, b"x").unwrap();
        }
        let record = root.join("info").join(format!("{name}.trashinfo"));
        std::fs::write(
            &record,
            "[Trash Info]\nPath=/folder00/item\nDeletionDate=2020-01-01T00:00:00\n",
        )
        .unwrap();
        (item, record)
    }

    #[test]
    fn trash_contents_are_recognized_by_layout() {
        let base = tempdir();
        let layouts = [
            base.join("data").join("Trash"),
            base.join("volume01").join(".Trash-1000"),
            base.join("volume02").join(".Trash").join("1000"),
        ];
        for root in &layouts {
            let (item, _) = trashed_item(root, "folder01", true);
            assert!(is_in_trash(&item), "{}", item.display());
            assert!(is_in_trash(&item.join("folder02").join("inner.txt")));
            assert!(!is_in_trash(&root.join("files")), "the container itself");
            assert!(!is_in_trash(root));
        }
        // Same names without the `info` directory, or with a different root
        // name, are ordinary folders.
        let plain = base.join("plain").join("Trash").join("files");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(!is_in_trash(&plain.join("my_file.txt")));
        for name in [".Trash-", ".Trash-x1", "Bin"] {
            let root = base.join("other").join(name);
            let (item, _) = trashed_item(&root, "my_file.txt", false);
            assert!(!is_in_trash(&item), "{}", item.display());
        }
        let (item, _) = trashed_item(&base.join("other").join("1000"), "my_file.txt", false);
        assert!(
            !is_in_trash(&item),
            "a digit-only root needs a `.Trash` parent"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn deleting_a_trashed_item_removes_its_record() {
        let base = tempdir();
        let root = base.join("Trash");
        let (file, file_record) = trashed_item(&root, "my_file.txt", false);
        let (folder, folder_record) = trashed_item(&root, "folder01", true);
        assert!(is_in_trash(&file) && is_in_trash(&folder));

        // Content inside a trashed folder has no record: the folder keeps its own.
        permanent_delete(&folder.join("folder02")).unwrap();
        assert!(folder.exists() && folder_record.exists());

        permanent_delete(&file).unwrap();
        assert!(!file.exists() && !file_record.exists());

        // Trashing an item that is already in a trash deletes it for good
        // instead of moving it inside the trash again.
        assert_eq!(
            trash_with_disposition(&folder).unwrap(),
            TrashDisposition::PermanentlyDeleted
        );
        assert!(!folder.exists() && !folder_record.exists());
        assert_eq!(std::fs::read_dir(root.join("files")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(root.join("info")).unwrap().count(), 0);

        // A record already gone is not an error.
        let (file, file_record) = trashed_item(&root, "my_file.txt", false);
        std::fs::remove_file(&file_record).unwrap();
        permanent_delete(&file).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn permanent_delete_removes_a_directory_symlink_without_touching_its_target() {
        // A folder symlink/junction must be deleted as a LINK: the link goes, the
        // target and its contents stay. Guards both the Windows error (remove_file
        // on a directory symlink) and the data-loss trap (recursing into the
        // target). Skipped where link creation needs a privilege we don't have.
        let dir = tempdir();
        let real = dir.join("realdir");
        std::fs::create_dir_all(&real).unwrap();
        write_file(&real.join("keep.txt"), b"keep");
        let link = dir.join("linkdir");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&real, &link).is_ok();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(&real, &link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let made = false;
        if made {
            permanent_delete(&link).expect("deleting a folder symlink must succeed");
            assert!(
                std::fs::symlink_metadata(&link).is_err(),
                "the symlink itself must be gone"
            );
            assert!(
                real.join("keep.txt").exists(),
                "the target's contents must be untouched"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_name_handles_dotfiles_and_extensions() {
        assert_eq!(split_name("notes.txt"), ("notes".into(), "txt".into()));
        assert_eq!(
            split_name("archive.tar.gz"),
            ("archive.tar".into(), "gz".into())
        );
        assert_eq!(split_name(".bashrc"), (".bashrc".into(), "".into()));
        assert_eq!(split_name("no_ext"), ("no_ext".into(), "".into()));
        // A purely numeric suffix is not an extension.
        assert_eq!(split_name("MyFile 5.7"), ("MyFile 5.7".into(), "".into()));
        assert_eq!(split_name("data.2024"), ("data.2024".into(), "".into()));
        // But a suffix containing a letter remains an extension.
        assert_eq!(split_name("archive.7z"), ("archive".into(), "7z".into()));
    }

    #[test]
    fn ext_of_types_dotfiles_and_lowercases() {
        // Typing (column/sort/filter): a dotfile's suffix IS an extension.
        assert_eq!(ext_of(".gitignore"), "gitignore");
        assert_eq!(ext_of(".config.json"), "json");
        assert_eq!(ext_of("Photo.JPG"), "jpg"); // lowercased
        assert_eq!(ext_of("archive.tar.gz"), "gz");
        // Consistent with split_name: purely numeric suffix / no dot → empty.
        assert_eq!(ext_of("data.2024"), "");
        assert_eq!(ext_of("README"), "");
        assert_eq!(ext_of("archive."), "");
    }

    #[test]
    fn strip_copy_suffix_removes_trailing_marker() {
        assert_eq!(strip_copy_suffix("notes"), "notes");
        assert_eq!(strip_copy_suffix("notes - Copy01"), "notes");
        assert_eq!(strip_copy_suffix("notes - Copy12"), "notes");
        // Not a valid marker → unchanged.
        assert_eq!(strip_copy_suffix("notes - Copy"), "notes - Copy");
        assert_eq!(strip_copy_suffix("my - Copyright"), "my - Copyright");
    }

    #[test]
    fn unique_sibling_uses_copy_scheme() {
        let dir = tempdir();
        let orig = dir.join("notes.txt");
        // Not created yet → returns the path unchanged.
        assert_eq!(unique_sibling(&orig), orig);
        write_file(&orig, b"hello");

        let p1 = unique_sibling(&orig);
        assert_eq!(p1.file_name().unwrap(), "notes - Copy01.txt");
        write_file(&p1, b"copy1");

        let p2 = unique_sibling(&orig);
        assert_eq!(p2.file_name().unwrap(), "notes - Copy02.txt");

        // Copying a copy again does not stack suffixes.
        let p3 = unique_sibling(&p1);
        assert_eq!(p3.file_name().unwrap(), "notes - Copy02.txt");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_sibling_numeric_suffix_not_extension() {
        let dir = tempdir();
        let orig = dir.join("MyFile 5.7");
        write_file(&orig, b"x");
        let p1 = unique_sibling(&orig);
        assert_eq!(p1.file_name().unwrap(), "MyFile 5.7 - Copy01");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_path_file_and_dir_recursive() {
        let dir = tempdir();
        let src_dir = dir.join("src");
        std::fs::create_dir(&src_dir).unwrap();
        write_file(&src_dir.join("a.txt"), b"A");
        std::fs::create_dir(src_dir.join("sub")).unwrap();
        write_file(&src_dir.join("sub").join("b.txt"), b"B");

        let dst_dir = dir.join("dst");
        copy_path(&src_dir, &dst_dir).unwrap();

        assert_eq!(std::fs::read(dst_dir.join("a.txt")).unwrap(), b"A");
        assert_eq!(
            std::fs::read(dst_dir.join("sub").join("b.txt")).unwrap(),
            b"B"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_folder_pasted_onto_one_of_the_same_name_is_merged_into_it() {
        for moving in [false, true] {
            let dir = tempdir();
            // Pasted: folder01/{subfolder01/a.txt, same.txt, clash}.
            let pasted = dir.join("pasted").join("folder01");
            std::fs::create_dir_all(pasted.join("subfolder01")).unwrap();
            write_file(&pasted.join("subfolder01").join("a.txt"), b"A");
            write_file(&pasted.join("same.txt"), b"new");
            write_file(&pasted.join("clash"), b"file");
            // Already there: folder01/{subfolder02/b.txt, same.txt, clash/}.
            let existing = dir.join("folder01");
            std::fs::create_dir_all(existing.join("subfolder02")).unwrap();
            std::fs::create_dir(existing.join("clash")).unwrap();
            write_file(&existing.join("subfolder02").join("b.txt"), b"B");
            write_file(&existing.join("same.txt"), b"old");

            let mut discarded = Vec::new();
            let status = merge_tree_progress(
                &pasted,
                &existing,
                moving,
                &mut |_| {},
                &mut |path, err| panic!("{} skipped: {err}", path.display()),
                &mut |path| {
                    discarded.push(path.to_path_buf());
                    std::fs::remove_file(path).map_err(Into::into)
                },
                &|| false,
            )
            .unwrap();
            assert_eq!(status, OpStatus::Done);
            // Both subfolders, the newer file, and the file beside the folder.
            assert_eq!(
                std::fs::read(existing.join("subfolder01").join("a.txt")).unwrap(),
                b"A"
            );
            assert_eq!(
                std::fs::read(existing.join("subfolder02").join("b.txt")).unwrap(),
                b"B"
            );
            assert_eq!(std::fs::read(existing.join("same.txt")).unwrap(), b"new");
            assert_eq!(discarded, [existing.join("same.txt")]);
            assert!(existing.join("clash").is_dir());
            assert_eq!(
                std::fs::read(existing.join("clash - Copy01")).unwrap(),
                b"file"
            );
            // A move renames what was missing out of the source.
            assert_eq!(pasted.join("subfolder01").exists(), !moving);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[cfg(unix)]
    #[test]
    fn merge_refuses_the_same_directory_through_a_symlinked_parent() {
        let dir = tempdir();
        let real = dir.join("real");
        let alias = dir.join("alias");
        let source = real.join("docs");
        let target = alias.join("docs");
        std::fs::create_dir_all(&source).unwrap();
        write_file(&source.join("item.txt"), b"original");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        for moving in [false, true] {
            let result = merge_tree_progress(
                &source,
                &target,
                moving,
                &mut |_| panic!("self-merge transferred bytes"),
                &mut |path, err| panic!("{} skipped: {err}", path.display()),
                &mut |path| panic!("self-merge tried to discard {}", path.display()),
                &|| false,
            );
            assert!(result.is_err());
            assert_eq!(std::fs::read(source.join("item.txt")).unwrap(), b"original");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn path_size_sums_recursively() {
        let dir = tempdir();
        let sub = dir.join("d");
        std::fs::create_dir(&sub).unwrap();
        write_file(&dir.join("a.bin"), &[0u8; 100]);
        write_file(&sub.join("b.bin"), &[0u8; 250]);
        assert_eq!(path_size(&dir), 350);
        assert_eq!(path_size(&dir.join("a.bin")), 100);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn is_within_matches_only_real_containment() {
        let root = Path::new("/folder01");
        assert!(is_within(Path::new("/folder01"), root), "itself counts");
        assert!(is_within(Path::new("/folder01/sub"), root));
        assert!(is_within(Path::new("/folder01/sub/deep"), root));
        // A shared spelling prefix is not containment: this is the case a
        // plain string comparison gets wrong.
        assert!(!is_within(Path::new("/folder0123"), root));
        assert!(!is_within(Path::new("/folder02"), root));
        // The other way round, and unrelated branches.
        assert!(!is_within(root, Path::new("/folder01/sub")));
        assert!(!is_within(Path::new("/other"), root));
    }

    #[cfg(windows)]
    #[test]
    fn is_within_ignores_case_on_windows() {
        // Paths reaching an operation can come from another application's
        // clipboard, which spells them however it likes.
        assert!(is_within(
            Path::new(r"C:\Folder01\Sub"),
            Path::new(r"c:\folder01")
        ));
    }

    /// A directory link pointing back into the tree being copied used to make
    /// the walk re-enter itself forever, each turn adding one level to the
    /// destination. Windows only: there, a link that cannot be recreated is
    /// materialised by following it, which is what opens the cycle. Unix
    /// recreates the link and never walks through it.
    ///
    /// The junction is built with the system tool, because `symlink_dir` needs
    /// a privilege that depends on the account: an administrator or a machine
    /// in developer mode has it, a plain account does not. Both outcomes are
    /// correct and the test asserts whichever one applies — with the
    /// privilege the link is recreated and the cycle never opens; without it
    /// the copy materialises the target and must catch itself.
    #[cfg(windows)]
    #[test]
    fn copy_refuses_a_directory_link_that_loops_back() {
        let dir = tempdir();
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        write_file(&src.join("a.bin"), &[7u8; 10]);

        let loop_link = src.join("sub").join("back");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&loop_link)
            .arg(&src)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !made {
            std::fs::remove_dir_all(&dir).ok();
            return; // junctions unavailable (filesystem without reparse points)
        }

        // Which branch of the copy this account reaches. The probe is the very
        // call the copy makes, so it cannot disagree with it.
        let probe = dir.join("probe");
        let recreates_links = std::os::windows::fs::symlink_dir(&src, &probe).is_ok();
        std::fs::remove_dir(&probe).ok(); // a directory link, never its target

        let mut skipped: Vec<String> = Vec::new();
        let status = copy_tree_progress(
            &src,
            &dir.join("dst"),
            &mut |_| {},
            &mut |path, _| skipped.push(path.file_name().unwrap().to_string_lossy().into_owned()),
            &|| false,
        )
        .unwrap();

        assert_eq!(status, OpStatus::Done);
        assert_eq!(
            std::fs::read(dir.join("dst").join("a.bin")).unwrap().len(),
            10,
            "everything outside the loop is still copied"
        );

        let copied_link = dir.join("dst").join("sub").join("back");
        if recreates_links {
            // The link is put back as a link, so nothing is ever walked
            // through and nothing is lost.
            assert!(skipped.is_empty(), "a recreated link costs nothing");
            assert!(
                std::fs::symlink_metadata(&copied_link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link is recreated, not materialised"
            );
            assert!(copy_path(&src, &dir.join("dst2")).is_ok());
        } else {
            assert_eq!(skipped, ["back"], "the looping link is the only casualty");
            // The strict variant has no way to report, so it refuses outright
            // rather than walking forever.
            assert!(copy_path(&src, &dir.join("dst2")).is_err());
        }

        // Every reparse point is removed as a link before the tree goes, so a
        // deletion can never reach through one to the source.
        for link in [
            loop_link,
            copied_link,
            dir.join("dst2").join("sub").join("back"),
        ] {
            std::fs::remove_dir(&link).ok();
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copying_files_preserves_modification_dates_in_both_copy_paths() {
        use std::time::{Duration, UNIX_EPOCH};
        let root = tempdir();
        let source = root.join("folder01");
        std::fs::create_dir(&source).unwrap();
        let file = source.join("my_file.txt");
        std::fs::write(&file, b"data").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        let expected = std::fs::metadata(&file).unwrap().modified().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        let plain = root.join("folder02");
        copy_path(&source, &plain).unwrap();
        let progress = root.join("folder03");
        let mut bytes = 0;
        let result = copy_tree_progress(
            &source,
            &progress,
            &mut |count| bytes += count,
            &mut |_, error| panic!("unexpected skipped file: {error}"),
            &|| false,
        )
        .unwrap();
        assert_eq!(result, OpStatus::Done);
        assert_eq!(bytes, 4);
        for directory in [&plain, &progress] {
            let copied = directory.join("my_file.txt");
            assert_eq!(std::fs::read(&copied).unwrap(), b"data");
            assert_eq!(
                std::fs::metadata(&copied).unwrap().modified().unwrap(),
                expected
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&copied).unwrap().permissions().mode(),
                    std::fs::metadata(&file).unwrap().permissions().mode()
                );
            }
            assert_eq!(
                crate::fs::recursive_max_mtime(directory, 1),
                Some(1_000_000_000)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folder_date_tracks_replacement_with_an_older_image() {
        use std::time::{Duration, UNIX_EPOCH};
        let root = tempdir();
        let source = root.join("folder01");
        let target = root.join("folder02");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&target).unwrap();
        for progress in [false, true] {
            // Each pass starts empty, then replaces a recent text file with
            // an older image. Directory dates must not prevent moving back.
            assert_eq!(
                crate::fs::recursive_max_mtime(&target, 1),
                crate::fs::recursive_max_mtime(&target, 0)
            );
            for (name, timestamp) in [
                ("my_file.txt", 1_200_000_000),
                ("my_image.jpg", 1_000_000_000),
                ("my_image.png", 1_100_000_000),
            ] {
                let file = source.join(name);
                std::fs::write(&file, b"data").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(timestamp))
                    .unwrap();
                let destination = target.join(name);
                if progress {
                    assert_eq!(
                        copy_tree_progress(
                            &file,
                            &destination,
                            &mut |_| {},
                            &mut |_, error| panic!("unexpected skipped file: {error}"),
                            &|| false,
                        )
                        .unwrap(),
                        OpStatus::Done
                    );
                } else {
                    copy_path(&file, &destination).unwrap();
                }
                assert_eq!(
                    crate::fs::recursive_max_mtime(&target, 1),
                    Some(timestamp as i64),
                    "unexpected folder date after copying {name}"
                );
                std::fs::remove_file(destination).unwrap();
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_tree_progress_reports_bytes() {
        let dir = tempdir();
        let src = dir.join("src");
        std::fs::create_dir(&src).unwrap();
        write_file(&src.join("a.bin"), &[7u8; 500]);
        write_file(&src.join("b.bin"), &[7u8; 300]);

        let dst = dir.join("dst");
        let mut total = 0u64;
        let status =
            copy_tree_progress(&src, &dst, &mut |d| total += d, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(status, OpStatus::Done);
        assert_eq!(total, 800);
        assert_eq!(std::fs::read(dst.join("a.bin")).unwrap().len(), 500);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The point of the skip callback: one file another program holds must
    /// cost that file alone. Windows only, because only there can the
    /// condition be staged — opening a handle with no sharing is exactly what
    /// a service doing the same to a user's file produces. Elsewhere an open
    /// file stays perfectly copyable, so there is nothing to reproduce.
    #[cfg(windows)]
    #[test]
    fn copy_tree_progress_skips_a_held_file_and_keeps_going() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempdir();
        let src = dir.join("src");
        std::fs::create_dir(&src).unwrap();
        write_file(&src.join("a.bin"), &[7u8; 40]);
        let held = src.join("held.bin");
        write_file(&held, &[7u8; 50]);
        write_file(&src.join("z.bin"), &[7u8; 60]);

        // `share_mode(0)` = no other open is granted, the way a program that
        // keeps a file for itself leaves it.
        let _handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&held)
            .unwrap();

        let dst = dir.join("dst");
        let mut skipped: Vec<String> = Vec::new();
        let status = copy_tree_progress(
            &src,
            &dst,
            &mut |_| {},
            &mut |path, _| skipped.push(path.file_name().unwrap().to_string_lossy().into_owned()),
            &|| false,
        )
        .unwrap();

        assert_eq!(status, OpStatus::Done);
        assert_eq!(skipped, ["held.bin"], "only the held file is reported");
        // Read order is not guaranteed, so both siblings are checked: whichever
        // side of the held file they fell on, they went through.
        assert_eq!(std::fs::read(dst.join("a.bin")).unwrap().len(), 40);
        assert_eq!(std::fs::read(dst.join("z.bin")).unwrap().len(), 60);
        assert!(!dst.join("held.bin").exists(), "no stub left behind");

        drop(_handle);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn copy_tree_progress_cancels_and_cleans() {
        let dir = tempdir();
        let src = dir.join("big.bin");
        write_file(&src, &[1u8; 1_000_000]);
        let dst = dir.join("big-copy.bin");
        // cancel() true right away → nothing is copied.
        let status = copy_tree_progress(&src, &dst, &mut |_| {}, &mut |_, _| {}, &|| true).unwrap();
        assert_eq!(status, OpStatus::Cancelled);
        assert!(!dst.exists(), "the partial file must be cleaned up");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_progress_handles_chunk_boundaries_and_independent_files() {
        let root = tempdir();
        let source = root.join("my_file.bin");
        let destination = root.join("my_copy.bin");
        let data: Vec<u8> = (0..COPY_BUF_BYTES * 2 + 37)
            .map(|i| (i % 251) as u8)
            .collect();
        for size in [
            0,
            37,
            COPY_BUF_BYTES - 1,
            COPY_BUF_BYTES,
            COPY_BUF_BYTES + 1,
            data.len(),
        ] {
            write_file(&source, &data[..size]);
            let mut deltas = Vec::new();
            let status = copy_tree_progress(
                &source,
                &destination,
                &mut |delta| deltas.push(delta),
                &mut |_, error| panic!("unexpected skipped file: {error}"),
                &|| false,
            )
            .unwrap();
            assert_eq!(status, OpStatus::Done);
            assert_eq!(deltas.iter().sum::<u64>(), size as u64);
            assert!(deltas.iter().all(|&n| n > 0 && n <= COPY_BUF_BYTES as u64));
            assert_eq!(deltas.len(), size.div_ceil(COPY_BUF_BYTES));
            assert_eq!(std::fs::read(&destination).unwrap(), data[..size]);
            if size > 0 {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&destination)
                    .unwrap()
                    .write_all(&[255])
                    .unwrap();
                assert_eq!(std::fs::read(&source).unwrap(), data[..size]);
            }
            std::fs::remove_file(&destination).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_progress_cancellation_after_a_chunk_removes_partial_file() {
        use std::cell::Cell;
        let root = tempdir();
        let source = root.join("my_file.bin");
        let destination = root.join("my_copy.bin");
        let data = vec![23; COPY_BUF_BYTES * 2 + 37];
        write_file(&source, &data);
        let cancel = Cell::new(false);
        let mut transferred = 0;
        let status = copy_tree_progress(
            &source,
            &destination,
            &mut |delta| {
                transferred += delta;
                assert_eq!(std::fs::metadata(&destination).unwrap().len(), delta);
                cancel.set(true);
            },
            &mut |_, error| panic!("unexpected skipped file: {error}"),
            &|| cancel.get(),
        )
        .unwrap();
        assert_eq!(status, OpStatus::Cancelled);
        assert_eq!(transferred, COPY_BUF_BYTES as u64);
        assert!(!destination.exists());
        assert_eq!(std::fs::read(&source).unwrap(), data);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_progress_read_error_removes_created_destination() {
        let root = tempdir();
        let source = root.join("folder01");
        let destination = root.join("my_copy.bin");
        std::fs::create_dir(&source).unwrap();
        let mut transferred = 0;
        // A directory can be opened on Linux, but reading its bytes fails
        // after the destination has been created.
        let result = copy_file_progress(
            &source,
            &destination,
            &mut |delta| transferred += delta,
            &|| false,
        );
        assert!(matches!(result, Err(Error::Io(_))));
        assert_eq!(transferred, 0);
        assert!(!destination.exists());
        assert!(source.is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_creates_sibling() {
        let dir = tempdir();
        let src = dir.join("file.bin");
        write_file(&src, b"data");
        let copy = duplicate(&src).unwrap();
        assert_eq!(copy.file_name().unwrap(), "file - Copy01.bin");
        assert_eq!(std::fs::read(&copy).unwrap(), b"data");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_in_place_rejects_path_separator() {
        let dir = tempdir();
        let src = dir.join("file.txt");
        write_file(&src, b"x");
        let bad = rename_in_place(&src, "sub/file.txt");
        assert!(bad.is_err());
        let bad2 = rename_in_place(&src, "..");
        assert!(bad2.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_in_place_ok() {
        let dir = tempdir();
        let src = dir.join("file.txt");
        write_file(&src, b"x");
        let new = rename_in_place(&src, "renamed.txt").unwrap();
        assert!(new.exists());
        assert!(!src.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_replacing_file_keeps_source_contents() {
        let dir = tempdir();
        let source = dir.join("source.txt");
        let target = dir.join("target.txt");
        write_file(&source, b"new");
        write_file(&target, b"old");

        let renamed = rename_in_place_replacing_file(&source, "target.txt").unwrap();
        assert_eq!(renamed, target);
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!source.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rename_replacing_file_refuses_directories() {
        let dir = tempdir();
        let source = dir.join("source");
        let target = dir.join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&target).unwrap();
        assert!(rename_in_place_replacing_file(&source, "target").is_err());
        assert!(source.is_dir());
        assert!(target.is_dir());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn create_entry_dir_file_and_guards() {
        let dir = tempdir();
        // Folder.
        let d = create_entry(&dir, "sub", true).unwrap();
        assert!(d.is_dir());
        // File (with extension).
        let f = create_entry(&dir, "notes.txt", false).unwrap();
        assert!(f.is_file());
        // Rejected: name already taken.
        assert!(create_entry(&dir, "sub", true).is_err());
        std::fs::write(&f, b"keep me").unwrap();
        assert!(create_entry(&dir, "notes.txt", false).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"keep me");
        // Rejected: invalid names (separator, ..).
        assert!(create_entry(&dir, "a/b", false).is_err());
        assert!(create_entry(&dir, "..", true).is_err());
        assert!(create_entry(&dir, "   ", false).is_err()); // empty after trim
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_file_created_with_contents_holds_them_and_never_replaces_another() {
        let dir = tempdir();
        let text = "line01\r\nligne 02 é\n".as_bytes();
        let created = create_file_with_contents(&dir, " my_file.txt ", text).unwrap();
        assert_eq!(created, dir.join("my_file.txt"));
        assert_eq!(std::fs::read(&created).unwrap(), text);
        // An existing file keeps its own contents.
        assert!(create_file_with_contents(&dir, "my_file.txt", b"other").is_err());
        assert_eq!(std::fs::read(&created).unwrap(), text);
        // Same name rules as any creation.
        assert!(create_file_with_contents(&dir, "a/b.txt", b"x").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_name_the_filesystem_refuses_is_told_apart_from_a_name_already_taken() {
        // The distinction this function exists for: these are rejected on their
        // spelling alone, with no folder to compare against, so reporting them
        // as a duplicate would point at an entry that does not exist.
        assert_eq!(check_file_name(""), Err(NameRejection::Empty));
        assert_eq!(check_file_name("."), Err(NameRejection::DotEntry));
        assert_eq!(check_file_name(".."), Err(NameRejection::DotEntry));
        // Both separators everywhere: a name is never a path, see
        // `rename_in_place`.
        assert_eq!(check_file_name("a/b"), Err(NameRejection::ForbiddenChar));
        assert_eq!(check_file_name("a\\b"), Err(NameRejection::ForbiddenChar));
        // Invisible in the field, unusable on disk.
        assert_eq!(check_file_name("a\tb"), Err(NameRejection::ForbiddenChar));

        // Ordinary names stay accepted, including the ones whose punctuation
        // only looks suspicious.
        for ok in [
            "notes.txt",
            "Report 2026",
            ".clang-format",
            "a-b_c(1)[2]{3}",
            "café & co",
            "archive.tar.gz",
        ] {
            assert_eq!(check_file_name(ok), Ok(()), "{ok} should be accepted");
        }

        // Every character the interface lists must actually be refused: the
        // message and the rule are held to the same source of truth.
        for c in FORBIDDEN_NAME_CHARS.chars().filter(|c| !c.is_whitespace()) {
            assert_eq!(
                check_file_name(&format!("a{c}b")),
                Err(NameRejection::ForbiddenChar),
                "{c} is advertised as forbidden but was accepted"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_only_naming_rules_are_enforced() {
        // Win32 reserves these whatever the folder, extension included.
        assert_eq!(check_file_name("NUL"), Err(NameRejection::ReservedDevice));
        assert_eq!(
            check_file_name("com1.txt"),
            Err(NameRejection::ReservedDevice)
        );
        // Windows drops these silently, so the entry would not carry the name
        // that was typed.
        assert_eq!(
            check_file_name("report."),
            Err(NameRejection::TrailingDotOrSpace)
        );
        assert_eq!(
            check_file_name("report "),
            Err(NameRejection::TrailingDotOrSpace)
        );
        // Reserved as a whole name only — a longer name merely starting with
        // one is a perfectly ordinary file.
        assert_eq!(check_file_name("NULL.txt"), Ok(()));
        assert_eq!(check_file_name("console.log"), Ok(()));
    }

    #[cfg(not(windows))]
    #[test]
    fn windows_only_rules_do_not_leak_onto_unix() {
        // These are valid names on a Unix filesystem and must stay creatable.
        for ok in [
            "NUL", "com1.txt", "report.", "report ", "a:b", "what?", "a*",
        ] {
            assert_eq!(check_file_name(ok), Ok(()), "{ok} should be accepted");
        }
    }

    // Trash restoration compares the CANONICALIZED original path (as returned
    // by the FreeDesktop trash) to the path recorded by Favnyr. `resolve_parent_
    // symlinks` must resolve the PARENT's links even if the leaf no longer exists
    // (file already in the trash) — e.g. `/home` → `/var/home`, mounted volumes, etc.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn resolve_parent_symlinks_resolves_symlinked_parent_even_if_leaf_gone() {
        use std::os::unix::fs::symlink;
        let dir = tempdir();
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        symlink(&real, &link).unwrap();

        // Path via the link, NONEXISTENT leaf (simulates an already-deleted file).
        let via_link = link.join("gone.txt");
        let resolved = resolve_parent_symlinks(&via_link);
        let expected = std::fs::canonicalize(&real).unwrap().join("gone.txt");
        assert_eq!(resolved, expected, "the parent (link) must be resolved");
        assert_ne!(
            resolved, via_link,
            "the path must have changed (link resolved)"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
