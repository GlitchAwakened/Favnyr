//! Listing, classification, sorting, formatting, and FS operations.
//!
//! This file covers **listing** a folder, **classification** by type,
//! **sorting**, and **formatting**. File operations
//! (copy / move / trash / properties) live in the
//! [`ops`] submodule.

pub mod ambiguous;
pub mod ops;

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::Result;

/// Category of a file — drives icon selection on the Slint side.
///
/// The `u8` values are **stable**: they are serialized to Slint
/// (`int`) on the `FileRow.kind` side and used in ternary cascades
/// `entry.kind == 0 ? @image-url(...)`. **Do not reorder.**
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FileKind {
    Folder = 0,
    File = 1,
    Application = 2,
    Archive = 3,
    Audio = 4,
    Document = 5,
    Image = 6,
    Video = 7,
    /// Configuration files / structured data (toml, yaml, json, ini…).
    Config = 8,
}

/// Extensions recognized as images, sorted to allow binary search.
/// This list is also the authority for the Windows gallery filter: a new
/// extension therefore never needs to be added in two places.
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "af", "afdesign", "afphoto", "afpub", "arw", "avif", "bmp", "cr2", "cr3", "dds", "dng", "exr",
    "gif", "hdr", "heic", "heif", "ico", "jpeg", "jpg", "jxl", "nef", "orf", "pam", "pbm", "pgm",
    "png", "pnm", "ppm", "psd", "qoi", "raf", "raw", "rw2", "srw", "svg", "tga", "tif", "tiff",
    "webp", "xcf",
];

/// `extension` must be normalized to lowercase, without a dot.
pub fn is_image_extension(extension: &str) -> bool {
    IMAGE_EXTENSIONS.binary_search(&extension).is_ok()
}

/// Extensions recognized as archives, sorted to allow binary search.
/// Single source of truth: it classifies rows AND pre-fills the extension
/// filter of the ready-made "extract" commands, so an archive format never
/// needs adding in two places.
pub const ARCHIVE_EXTENSIONS: &[&str] = &[
    "7z", "ar", "bz2", "cab", "gz", "iso", "lz", "lzma", "lzo", "rar", "tar", "tbz2", "tgz", "txz",
    "xz", "zip", "zst",
];

/// `extension` must be normalized to lowercase, without a dot.
pub fn is_archive_extension(extension: &str) -> bool {
    ARCHIVE_EXTENSIONS.binary_search(&extension).is_ok()
}

impl FileKind {
    pub fn as_i32(self) -> i32 {
        self as u8 as i32
    }

    /// Can a file of this type be a launchable PROGRAM / SCRIPT (with
    /// dropped files as arguments)? Used to filter out false positives from
    /// the Unix executable bit: on a FAT/NTFS/exFAT mount (everything is
    /// `0777`) or for a file copied from Windows, an image/video/audio/document/
    /// archive/config can appear "executable" without being a program. Only a
    /// binary/package/script of a recognized type (`Application`) or a file of
    /// an UNRECOGNIZED type (`File` — typically a binary or a script WITHOUT an
    /// extension, common on Linux) are real candidates.
    pub fn can_be_program(self) -> bool {
        matches!(self, FileKind::Application | FileKind::File)
    }

    /// An unresolved ambiguous extension must not gain executable treatment
    /// merely because its conservative presentation category is generic.
    pub fn can_be_program_with_extension(self, extension: Option<&str>) -> bool {
        self.can_be_program()
            && extension.is_none_or(|extension| ambiguous::rule_for_extension(extension).is_none())
    }
}

/// An entry listed in a folder.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: Option<u64>,
    pub mtime_unix: Option<i64>,
    pub created_unix: Option<i64>,
    pub is_dir: bool,
    pub kind: FileKind,
    /// **Hidden** entry (Unix dotfile OR Windows HIDDEN attribute) — for a
    /// discreet visual marker when showing hidden items is enabled.
    pub hidden: bool,
    /// Symbolic link (or Windows junction). `is_dir` reflects the TARGET;
    /// this flag is used for the visual marker — a "folder + arrow" icon for
    /// a folder-link, to distinguish it from a real folder.
    pub is_symlink: bool,
    /// File content is known to require a remote recall before it can be read.
    /// The flag comes from attributes already returned by directory listing.
    pub content_remote: bool,
    /// Folder that is the root of a network share: a share of a remote
    /// server, a remote filesystem mounted here, or a folder this machine
    /// shares. Drives a dedicated icon, since such a folder may not accept
    /// what a regular one does. Always `false` for a file or a link.
    pub is_share: bool,
    /// Unix executable bit computed during listing (avoids a second `stat`
    /// in the GUI for the "launch with dropped files" feedback).
    /// Always `false` on Windows, where extensions define this action.
    pub executable: bool,
}

/// Classifies a file from its extension (lower-case, without the dot).
/// For a folder, returns `Folder` regardless of the name.
pub fn classify_kind(extension: Option<&str>, is_dir: bool) -> FileKind {
    if is_dir {
        return FileKind::Folder;
    }
    let Some(ext) = extension else {
        return FileKind::File;
    };
    let ext = ext.to_ascii_lowercase();
    if is_image_extension(&ext) {
        return FileKind::Image;
    }
    if is_archive_extension(&ext) {
        return FileKind::Archive;
    }
    match ext.as_str() {
        // Applications / binaries
        "exe" | "msi" | "appimage" | "deb" | "rpm" | "flatpak" | "snap" | "apk" | "dmg" | "pkg"
        | "sh" | "bat" | "ps1" | "cmd" => FileKind::Application,

        // Audio
        "mp3" | "flac" | "wav" | "ogg" | "opus" | "aac" | "m4a" | "wma" | "aiff" | "alac" => {
            FileKind::Audio
        }

        // Documents (text, word processing, presentations, spreadsheets)
        "txt" | "md" | "rst" | "pdf" | "doc" | "docx" | "odt" | "rtf" | "tex" | "epub" | "djvu"
        | "xls" | "xlsx" | "ods" | "csv" | "tsv" | "ppt" | "pptx" | "odp" | "pages" | "numbers"
        | "key" => FileKind::Document,

        // Video
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "3gp" => {
            FileKind::Video
        }

        // Configuration / structured data
        "toml" | "yaml" | "yml" | "json" | "json5" | "ini" | "cfg" | "conf" | "config" | "xml"
        | "plist" | "env" | "reg" => FileKind::Config,

        _ => FileKind::File,
    }
}

/// True if `md` carries the Windows `FILE_ATTRIBUTE_HIDDEN` attribute.
/// On other OSes: always false (hidden files there follow the `.` prefix
/// convention, handled separately). `const`-evaluated → optimized.
#[cfg(windows)]
fn is_hidden_attr(md: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
    md.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}
#[cfg(windows)]
pub fn content_is_remote_attributes(attributes: u32) -> bool {
    const OFFLINE: u32 = 0x0000_1000;
    const RECALL_ON_OPEN: u32 = 0x0004_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    attributes & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(windows)]
fn is_remote_content_attr(md: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    content_is_remote_attributes(md.file_attributes())
}

#[cfg(not(windows))]
fn is_remote_content_attr(_md: &std::fs::Metadata) -> bool {
    false
}
#[cfg(not(windows))]
fn is_hidden_attr(_md: &std::fs::Metadata) -> bool {
    false
}

/// Lists the entries of a folder.
///
/// `include_hidden = false` filters out **hidden** entries:
///   - Unix convention: name starting with `.` (on all OSes);
///   - Windows: `FILE_ATTRIBUTE_HIDDEN` attribute (Windows hidden files
///     generally don't use the `.` prefix).
///
/// Per-entry errors (permission, broken link…) are **silently ignored**
/// at the item level but logged: a partial listing is preferred over
/// giving up entirely because of one exotic file.
pub fn list_dir(path: &Path, include_hidden: bool) -> Result<Vec<Entry>> {
    Ok(list_dir_counted(path, include_hidden)?.0)
}

/// Like [`list_dir`], but ALSO returns the number of hidden entries present
/// in the folder — whether they're included (`include_hidden`) or not. Used to
/// discreetly signal to the user that hidden items exist (they
/// sometimes forget to check "show hidden files").
/// UNC server root (`\\HOST` **without** a share) → host name. `None` for any
/// other path (local, or UNC with a share `\\HOST\share`). Pure string
/// analysis (no I/O). Used to enumerate a network machine's shares.
pub fn unc_server_root(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    let rest = s.strip_prefix(r"\\").or_else(|| s.strip_prefix("//"))?;
    let rest = rest.trim_end_matches(['\\', '/']);
    if rest.is_empty() || rest.contains('\\') || rest.contains('/') {
        return None; // just "\\", or there's already a share
    }
    Some(rest.to_string())
}

/// Is a path listable by Favnyr? A classic folder, OR (Windows) a UNC
/// server root whose shares we know how to enumerate. Allows navigating to
/// `\\HOST`, which `Path::is_dir()` refuses (it's not a folder in the FS sense).
///
/// The server root is recognised first, from the text alone: probing it as a
/// directory would only wait on the network for an answer that is always no.
pub fn is_listable(path: &Path) -> bool {
    (cfg!(windows) && unc_server_root(path).is_some()) || path.is_dir()
}

/// "Parent" of a UNC SHARE ROOT: `\\HOST\share` → `\\HOST` (the
/// server root, navigable via share enumeration. `None` for any
/// other path — notably a share subfolder (`\\HOST\share\x`), for which
/// `Path::parent()` works normally. Fills the gap left by `Path::parent()`,
/// which returns `None` on a share root.
pub fn unc_share_parent(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let mut comps = path.components();
    let Some(Component::Prefix(p)) = comps.next() else {
        return None;
    };
    let server = match p.kind() {
        Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => server.to_string_lossy(),
        _ => return None,
    };
    // Only the share root (nothing after prefix + root).
    if comps.any(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(PathBuf::from(format!(r"\\{server}")))
}

/// Network UNC path (`\\server…`)? Excludes **local** namespaces
/// `\\?\` (verbatim) and `\\.\` (device). Used to only offer the system
/// login on real network paths.
pub fn is_unc_path(path: &Path) -> bool {
    match path.to_str() {
        Some(s) => {
            (s.starts_with(r"\\") || s.starts_with("//"))
                && !s.starts_with(r"\\?\")
                && !s.starts_with(r"\\.\")
        }
        None => false,
    }
}

// ---------- What the user types in the address bar ----------

/// Turns an address typed by the user into a path.
///
/// Two conveniences, each written the way its own platform writes it:
///   - `~` and `~/…` for the home folder, on every platform;
///   - `%VAR%` on Windows, `$VAR` and `${VAR}` elsewhere.
///
/// **A name that is not a defined variable is left exactly as typed.** That one
/// rule covers the three cases that matter: a real variable expands, a typo
/// reaches the caller untouched so the usual "not listable" message can name
/// it, and a folder whose name merely carries a percent sign or a dollar is
/// never mangled.
///
/// Case follows the platform for free: a variable name is matched without
/// regard to case on Windows and with it elsewhere, because that is how the
/// system itself answers.
///
/// A folder CAN legitimately be named after a variable. Expanding wins, as it
/// does in the system's own file manager; such a folder stays reachable by
/// navigating into it rather than by typing its name.
pub fn expand_typed_path(raw: &str) -> PathBuf {
    // The tilde goes first, as a shell does it: it is only special at the very
    // start, and what a variable expands to must not be re-read for one.
    match strip_home_prefix(raw) {
        Some((home, rest)) => {
            let rest = expand_variables(rest);
            if rest.is_empty() {
                home
            } else {
                home.join(rest)
            }
        }
        None => PathBuf::from(expand_variables(raw)),
    }
}

/// Expands a folder address and treats a bare Windows drive letter as its root.
/// Command arguments retain their ordinary path semantics through expand_typed_path.
pub fn expand_typed_folder_path(raw: &str) -> PathBuf {
    let path = expand_typed_path(raw);
    #[cfg(windows)]
    if matches!(path.as_os_str().as_encoded_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
    {
        let mut spelling = path.into_os_string();
        spelling.push("\\");
        return PathBuf::from(spelling);
    }
    path
}

/// Splits a leading `~` off, returning the home folder and what followed it.
/// Both separators are accepted on Windows, where a user types either.
fn strip_home_prefix(raw: &str) -> Option<(PathBuf, &str)> {
    let home = || dirs::home_dir().unwrap_or_else(std::env::temp_dir);
    if raw == "~" {
        return Some((home(), ""));
    }
    let rest = raw.strip_prefix("~/").or_else(|| {
        if cfg!(windows) {
            raw.strip_prefix(r"~\")
        } else {
            None
        }
    })?;
    Some((home(), rest))
}

/// Replaces every `%NAME%` that names a defined variable. A `%` that opens
/// nothing, or opens a name the environment does not know, stays where it is —
/// which is also what leaves `%%` alone.
#[cfg(windows)]
fn expand_variables(text: &str) -> String {
    expand_variables_with(text, |name| std::env::var(name).ok())
}

/// The rules above, with the environment handed in: what a variable resolves to
/// is the only thing here that depends on the machine, so injecting it is what
/// makes the parsing testable.
#[cfg(windows)]
fn expand_variables_with(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('%') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        // The name runs to the next `%`. Anything may sit between the two but a
        // `%` itself: two real variables carry parentheses
        // (`%ProgramFiles(x86)%`), so letters alone would not do.
        match after.find('%').map(|close| (close, &after[..close])) {
            Some((close, name)) if !name.is_empty() => match lookup(name) {
                Some(value) => {
                    out.push_str(&value);
                    rest = &after[close + 1..];
                }
                None => {
                    out.push('%');
                    rest = after;
                }
            },
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Replaces every `$NAME` and `${NAME}` that names a defined variable. A `$`
/// followed by something else, or by a name the environment does not know,
/// stays where it is.
#[cfg(not(windows))]
fn expand_variables(text: &str) -> String {
    expand_variables_with(text, |name| std::env::var(name).ok())
}

/// The rules above, with the environment handed in: what a variable resolves to
/// is the only thing here that depends on the machine, so injecting it is what
/// makes the parsing testable.
#[cfg(not(windows))]
fn expand_variables_with(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let braced = after.strip_prefix('{');
        let found = match braced {
            // `${NAME}`: the braces say where the name ends, so it may hold
            // anything, which is the reason the form exists.
            Some(body) => body
                .find('}')
                .map(|close| (&body[..close], &body[close + 1..])),
            // `$NAME`: the name ends at the first character a variable name
            // cannot hold, which is how `$USER/Documents` finds `USER`.
            None => {
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                Some((&after[..end], &after[end..]))
            }
        };
        match found {
            Some((name, tail)) if !name.is_empty() => match lookup(name) {
                Some(value) => {
                    out.push_str(&value);
                    rest = tail;
                }
                None => {
                    out.push('$');
                    rest = after;
                }
            },
            _ => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Lists the shares of a UNC server root as `Entry` items (folders) —
/// `\\HOST` becomes "browsable" like in Explorer. `Err(PermissionDenied)`
/// if authentication is required (→ GUI-side login prompt), `Err(NotConnected)`
/// if unreachable → "unavailable" banner.
#[cfg(windows)]
fn list_server_shares(server: &str) -> Result<(Vec<Entry>, usize)> {
    use crate::places::NetShares;
    match crate::places::net_shares(server) {
        NetShares::Ok(shares) => {
            let entries = shares
                .into_iter()
                .map(|sh| Entry {
                    path: PathBuf::from(format!(r"\\{server}\{sh}")),
                    name: sh,
                    size_bytes: None,
                    mtime_unix: None,
                    created_unix: None,
                    is_dir: true,
                    kind: FileKind::Folder,
                    hidden: false,
                    is_symlink: false,
                    content_remote: false,
                    is_share: true,
                    executable: false,
                })
                .collect();
            Ok((entries, 0))
        }
        NetShares::AuthNeeded => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "network authentication required",
        )
        .into()),
        NetShares::Unreachable => Err(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "network server unreachable",
        )
        .into()),
    }
}

/// Recognizes, within one listing, the folders that are the root of a
/// network share (see [`Entry::is_share`]). What it needs is read once per
/// listing, so the test on each folder is a comparison. Only the rare child
/// mounted from another device costs a read of the mount table.
struct ShareProbe {
    /// Folders this machine shares, folded like stored paths.
    local: Vec<PathBuf>,
    /// Device of the listed folder: a child on another one is a mount point.
    #[cfg(target_os = "linux")]
    parent_dev: Option<u64>,
    /// The listed folder is the GVFS directory, whose children are mounts.
    #[cfg(target_os = "linux")]
    in_gvfs: bool,
}

impl ShareProbe {
    fn for_dir(dir: &Path) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = dir;
        Self {
            local: crate::places::local_shared_folders()
                .iter()
                .map(|folder| crate::paths::fold_for_storage(folder))
                .collect(),
            #[cfg(target_os = "linux")]
            parent_dev: {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(dir).ok().map(|md| md.dev())
            },
            #[cfg(target_os = "linux")]
            in_gvfs: crate::places::is_gvfs_root(dir),
        }
    }

    /// `own_md` is the folder's own metadata, links not followed.
    fn is_share(&self, name: &str, path: &Path, own_md: &std::fs::Metadata) -> bool {
        if !self.local.is_empty() && self.local.contains(&crate::paths::fold_for_storage(path)) {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            if self.in_gvfs {
                return crate::places::is_remote_gvfs_mount(name);
            }
            if self.parent_dev.is_some_and(|dev| dev != own_md.dev()) {
                return crate::places::is_remote_mount(path);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (name, own_md);
        false
    }
}

pub fn list_dir_counted(path: &Path, include_hidden: bool) -> Result<(Vec<Entry>, usize)> {
    let mut out = Vec::with_capacity(64);
    let hidden = visit_dir_while(path, include_hidden, || false, |entry| out.push(entry))?;
    Ok((out, hidden))
}

/// The child folders of a folder alone, in natural name order, with the
/// listing rules of a view: links to folders count, hidden folders follow
/// `include_hidden`, and a server root lists its shares. This feeds a folder
/// tree, which has no use for files.
///
/// Each child is probed one level down, so the tree knows at once which
/// rows can unfold and which are leaves. The probe stops at the first folder
/// it meets; a child that cannot be read keeps its arrow, and the listing a
/// click would run reports the failure.
pub fn list_subfolders(
    path: &Path,
    include_hidden: bool,
) -> Result<Vec<crate::foldertree::ChildFolder>> {
    let mut out = Vec::new();
    visit_dir_while(
        path,
        include_hidden,
        || false,
        |entry| {
            if entry.is_dir {
                out.push(crate::foldertree::ChildFolder {
                    has_subfolders: Some(
                        has_subfolders(&entry.path, include_hidden).unwrap_or(true),
                    ),
                    name: entry.name,
                    path: entry.path,
                });
            }
        },
    )?;
    out.sort_by(|left, right| natural_name_order(&left.name, &right.name));
    Ok(out)
}

/// The order folder names are listed in: natural, and blind to case so a
/// capital does not send a name to the far end of the list.
fn natural_name_order(left: &str, right: &str) -> std::cmp::Ordering {
    natural_name_cmp(
        left.to_lowercase().as_bytes(),
        right.to_lowercase().as_bytes(),
    )
}

/// The names of a folder's child folders, in that same order.
///
/// The rules of [`list_subfolders`] without the one-level probe it runs to
/// decide a tree's arrows: a name being spelled out in an address bar has no
/// arrow to settle, and probing would open one directory per child on every
/// keystroke.
pub fn list_subfolder_names(path: &Path, include_hidden: bool) -> Result<Vec<String>> {
    let mut out = Vec::new();
    visit_dir_while(
        path,
        include_hidden,
        || false,
        |entry| {
            if entry.is_dir {
                out.push(entry.name);
            }
        },
    )?;
    out.sort_by(|left, right| natural_name_order(left, right));
    Ok(out)
}

/// Whether a folder holds at least one child folder, under the rules of
/// [`list_subfolders`]. The walk stops at the first folder met, so a folder
/// of files alone is the only one read to its end.
pub fn has_subfolders(path: &Path, include_hidden: bool) -> Result<bool> {
    let found = std::cell::Cell::new(false);
    visit_dir_while(
        path,
        include_hidden,
        || found.get(),
        |entry| {
            if entry.is_dir {
                found.set(true);
            }
        },
    )?;
    Ok(found.get())
}

/// Streams a directory with the same metadata and hidden-file rules as listing.
/// Cancellation is checked before each entry; a pending OS read may still block.
pub fn visit_dir_while(
    path: &Path,
    include_hidden: bool,
    stop: impl Fn() -> bool,
    mut visit: impl FnMut(Entry),
) -> Result<usize> {
    // UNC server root (`\\HOST`): its SMB SHARES are enumerated (std::fs can
    // only list a single share, not a server). Shares are displayed as folders.
    #[cfg(windows)]
    {
        if let Some(server) = unc_server_root(path) {
            let (entries, hidden) = list_server_shares(&server)?;
            for entry in entries {
                if stop() {
                    break;
                }
                visit(entry);
            }
            return Ok(hidden);
        }
    }
    let read = std::fs::read_dir(path)?;
    let mut hidden_count = 0usize;
    // Built at the first folder met, so a listing of files alone skips it.
    let mut shares: Option<ShareProbe> = None;
    for entry_res in read {
        if stop() {
            break;
        }
        let dir_entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(error = %err, path = %path.display(), "read_dir item failed");
                continue;
            }
        };

        let name = dir_entry.file_name().to_string_lossy().into_owned();
        // Dotfiles (Unix convention) — fast filter, no `stat`. The dotfile is
        // counted as hidden HERE, which preserves the original optimization
        // (the `stat` is skipped when hidden items aren't shown).
        let is_dotfile = name.starts_with('.');
        if is_dotfile {
            hidden_count += 1;
            if !include_hidden {
                continue;
            }
        }

        let full_path = dir_entry.path();

        let md_res = dir_entry.metadata();
        // HIDDEN attribute (Windows): read from the already-loaded `metadata`
        // (no extra `stat`). No-op on Linux/macOS.
        let hidden_attr = md_res.as_ref().map(is_hidden_attr).unwrap_or(false);
        // A non-dotfile hidden by attribute → counted here (`&& !is_dotfile`
        // avoids double-counting a dotfile that would ALSO have the hidden attribute).
        if hidden_attr && !is_dotfile {
            hidden_count += 1;
        }
        if !include_hidden && hidden_attr {
            continue;
        }
        // `hidden` = dotfile OR HIDDEN attribute → visual marker on the GUI side.
        let hidden = is_dotfile || hidden_attr;

        // `DirEntry::metadata()` does NOT follow symbolic links → a link to a
        // FOLDER would report `is_dir=false` and Favnyr would open it in the
        // system file manager instead of navigating into it. The TARGET is
        // therefore resolved (via `fs::metadata`, which follows) ONLY for
        // links — the cost of an extra `stat` reserved for this rare case.
        // Broken link → target not found → treated as a non-folder.
        let is_symlink = dir_entry
            .file_type()
            .map(|t| t.is_symlink())
            .unwrap_or(false);
        let (is_dir, size_bytes, mtime_unix, created_unix, executable, is_share, content_remote) =
            match md_res {
                Ok(md) => {
                    // A link describes itself, not what it points at: its own
                    // length is the size of the stored path and its own timestamp
                    // is when the link was made. On Unix its permissions are
                    // usually 0777 as well. Every displayed field therefore reads
                    // the FOLLOWED metadata, so a link to a file reports that
                    // file's size, date and executability rather than the link's.
                    // A broken link has no target to follow and keeps its own.
                    let followed_md = is_symlink
                        .then(|| std::fs::metadata(&full_path).ok())
                        .flatten();
                    let effective_md = followed_md.as_ref().unwrap_or(&md);
                    let is_dir = effective_md.is_dir();
                    let size = if is_dir {
                        None
                    } else {
                        Some(effective_md.len())
                    };
                    let mtime = effective_md
                        .modified()
                        .ok()
                        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64);
                    let created = effective_md
                        .created()
                        .ok()
                        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64);
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        !is_dir
                            && (!is_symlink || followed_md.is_some())
                            && effective_md.permissions().mode() & 0o111 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    // A link already has its own icon, whatever it points at.
                    let is_share = is_dir
                        && !is_symlink
                        && shares
                            .get_or_insert_with(|| ShareProbe::for_dir(path))
                            .is_share(&name, &full_path, &md);
                    // A symlink can carry a recall attribute independently of its target.
                    // Check both objects so the row agrees with the content-read guard.
                    let content_remote = !is_dir
                        && (is_remote_content_attr(effective_md)
                            || (is_symlink && is_remote_content_attr(&md)));
                    (
                        is_dir,
                        size,
                        mtime,
                        created,
                        executable,
                        is_share,
                        content_remote,
                    )
                }
                Err(err) => {
                    tracing::debug!(error = %err, path = %full_path.display(), "metadata failed");
                    // The entry is kept but without size/mtime, assuming a file.
                    (false, None, None, None, false, false, false)
                }
            };

        let ext = full_path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_owned());
        let kind = classify_kind(ext.as_deref(), is_dir);

        visit(Entry {
            name,
            path: full_path,
            size_bytes,
            mtime_unix,
            created_unix,
            is_dir,
            kind,
            hidden,
            is_symlink,
            content_remote,
            is_share,
            executable,
        });
    }
    Ok(hidden_count)
}

// ----- Sorting ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortColumn {
    Name,
    Path,
    Size,
    Modified,
    Created,
    /// Modification age — sorts on the same field as `Modified`
    /// (mtime), it's just the "age" column (rendered with a hot→cold color gradient).
    Age,
    /// File extension — sorts by type, then by name when extensions are equal.
    Ext,
}

impl SortColumn {
    pub fn same_field(self, other: Self) -> bool {
        self == other
            || matches!(
                (self, other),
                (Self::Modified, Self::Age) | (Self::Age, Self::Modified)
            )
    }

    pub fn code(self) -> &'static str {
        match self {
            SortColumn::Name => "name",
            SortColumn::Path => "path",
            SortColumn::Size => "size",
            SortColumn::Modified => "modified",
            SortColumn::Created => "created",
            SortColumn::Age => "age",
            SortColumn::Ext => "ext",
        }
    }

    pub fn from_code(s: &str) -> Option<SortColumn> {
        Some(match s {
            "name" => SortColumn::Name,
            "path" => SortColumn::Path,
            "size" => SortColumn::Size,
            "modified" => SortColumn::Modified,
            "created" => SortColumn::Created,
            "age" => SortColumn::Age,
            "ext" => SortColumn::Ext,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc,
    Desc,
}

impl SortOrder {
    pub fn flip(self) -> Self {
        match self {
            SortOrder::Asc => SortOrder::Desc,
            SortOrder::Desc => SortOrder::Asc,
        }
    }
}

/// Grouping by type, orthogonal to the sort criterion (column + direction).
/// - `FoldersFirst`        : folders on top, then files (default mode).
/// - `ColoredFoldersFirst` : folders stay ahead of files; the GUI subdivides
///   them into coloured and uncoloured blocks after resolving annotations.
/// - `FilesFirst`          : files on top, then folders.
/// - `Mixed`               : no grouping, everything is sorted together by the criterion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupMode {
    FoldersFirst,
    ColoredFoldersFirst,
    FilesFirst,
    Mixed,
}

impl GroupMode {
    pub fn code(self) -> &'static str {
        match self {
            GroupMode::FoldersFirst => "folders",
            GroupMode::ColoredFoldersFirst => "colored",
            GroupMode::FilesFirst => "files",
            GroupMode::Mixed => "mixed",
        }
    }

    pub fn from_code(s: &str) -> Option<GroupMode> {
        Some(match s {
            "folders" => GroupMode::FoldersFirst,
            "colored" => GroupMode::ColoredFoldersFirst,
            "files" => GroupMode::FilesFirst,
            "mixed" => GroupMode::Mixed,
            _ => return None,
        })
    }
}

/// Criterion that splits a listing into sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupBy {
    Name,
    Kind,
    Extension,
    Size,
    Modified,
    Created,
}

impl GroupBy {
    /// Every criterion in menu order.
    pub const ALL: [GroupBy; 6] = [
        GroupBy::Name,
        GroupBy::Kind,
        GroupBy::Extension,
        GroupBy::Size,
        GroupBy::Modified,
        GroupBy::Created,
    ];

    /// The criterion a single command steps to: the next one in menu order,
    /// the flat listing after the last, the first after the flat listing.
    pub fn after(current: Option<GroupBy>) -> Option<GroupBy> {
        match current {
            None => Some(GroupBy::ALL[0]),
            Some(by) => GroupBy::ALL
                .iter()
                .position(|&candidate| candidate == by)
                .and_then(|at| GroupBy::ALL.get(at + 1).copied()),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            GroupBy::Name => "name",
            GroupBy::Kind => "kind",
            GroupBy::Extension => "extension",
            GroupBy::Size => "size",
            GroupBy::Modified => "modified",
            GroupBy::Created => "created",
        }
    }

    pub fn from_code(s: &str) -> Option<GroupBy> {
        Some(match s {
            "name" => GroupBy::Name,
            "kind" => GroupBy::Kind,
            "extension" => GroupBy::Extension,
            "size" => GroupBy::Size,
            "modified" => GroupBy::Modified,
            "created" => GroupBy::Created,
            _ => return None,
        })
    }

    /// Sort column reading the same field, when one exists. Sorting on it
    /// reverses the order of the sections along with the entries inside them.
    pub fn sort_column(self) -> Option<SortColumn> {
        match self {
            GroupBy::Name => Some(SortColumn::Name),
            GroupBy::Extension => Some(SortColumn::Ext),
            GroupBy::Size => Some(SortColumn::Size),
            GroupBy::Modified => Some(SortColumn::Modified),
            GroupBy::Created => Some(SortColumn::Created),
            GroupBy::Kind => None,
        }
    }
}

/// How a listing is split into sections. Without a criterion it stays flat
/// and the two options have no effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<GroupBy>,
    /// Folders form one section of their own, placed by the `GroupMode`,
    /// instead of being spread over the criterion's sections.
    #[serde(default = "default_true")]
    pub folders_apart: bool,
    /// Expanding a section collapses every other one.
    #[serde(default)]
    pub single_open: bool,
}

impl Default for GroupSettings {
    fn default() -> Self {
        Self {
            by: None,
            folders_apart: true,
            single_open: false,
        }
    }
}

impl GroupSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

fn default_true() -> bool {
    true
}

/// Sorts in place according to the criterion (`column` + `order`) and the
/// grouping by type (`group`). Grouping takes **priority** over the criterion:
/// in every grouped mode, one group always precedes the other regardless of
/// sort direction; the criterion only breaks ties within a group. In `Mixed`
/// mode, folders and files are sorted together by the criterion alone.
///
/// Sort by name: case-insensitive, with digit runs compared as numbers.
pub fn sort(entries: &mut [Entry], column: SortColumn, order: SortOrder, group: GroupMode) {
    use std::cmp::Reverse;
    let asc = matches!(order, SortOrder::Asc);
    // Grouping rank (folders vs files): it splits the list into two blocks the
    // criterion never crosses, and — unlike the criterion — it is NEVER reversed
    // by the direction (folders stay on top in FoldersFirst even when sorting
    // descending). `Mixed` puts everything in one block.
    let rank = |e: &Entry| -> u8 {
        match group {
            GroupMode::FoldersFirst | GroupMode::ColoredFoldersFirst => u8::from(!e.is_dir),
            GroupMode::FilesFirst => u8::from(e.is_dir),
            GroupMode::Mixed => 0,
        }
    };
    // Name/Ext sort case-insensitively. Lowercasing a name INSIDE a comparison
    // sort re-allocates it on every comparison (~N·log N times); caching the key
    // lowercases each name once per entry instead. Only the criterion is
    // reversed for a descending sort (via `Reverse`), never the grouping rank.
    match column {
        SortColumn::Name if asc => {
            entries.sort_by_cached_key(|e| (rank(e), NaturalName(e.name.to_lowercase())))
        }
        SortColumn::Name => {
            entries.sort_by_cached_key(|e| (rank(e), Reverse(NaturalName(e.name.to_lowercase()))))
        }
        // Type sort: extension (lowercase, dotfiles included), then name so the
        // order stays stable within one type.
        SortColumn::Ext if asc => entries.sort_by_cached_key(|e| {
            (
                rank(e),
                ops::ext_of(&e.name),
                NaturalName(e.name.to_lowercase()),
            )
        }),
        SortColumn::Ext => entries.sort_by_cached_key(|e| {
            (
                rank(e),
                Reverse((ops::ext_of(&e.name), NaturalName(e.name.to_lowercase()))),
            )
        }),
        // Size / date / path: these comparators allocate nothing, so a direct
        // comparison sort is already optimal — only the grouping is kept apart
        // from the (possibly reversed) criterion.
        SortColumn::Size
        | SortColumn::Modified
        | SortColumn::Created
        | SortColumn::Age
        | SortColumn::Path => {
            entries.sort_by(|a, b| {
                rank(a).cmp(&rank(b)).then_with(|| {
                    let ord = match column {
                        SortColumn::Size => {
                            a.size_bytes.unwrap_or(0).cmp(&b.size_bytes.unwrap_or(0))
                        }
                        SortColumn::Modified | SortColumn::Age => {
                            a.mtime_unix.unwrap_or(0).cmp(&b.mtime_unix.unwrap_or(0))
                        }
                        SortColumn::Created => {
                            compare_optional_time(a.created_unix, b.created_unix, order)
                        }
                        _ => a.path.cmp(&b.path),
                    };
                    if column == SortColumn::Created || asc {
                        ord
                    } else {
                        ord.reverse()
                    }
                })
            });
        }
    }
}

fn compare_optional_time(a: Option<i64>, b: Option<i64>, order: SortOrder) -> std::cmp::Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            let cmp = a.cmp(&b);
            if matches!(order, SortOrder::Asc) {
                cmp
            } else {
                cmp.reverse()
            }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondarySort {
    pub column: SortColumn,
    pub order: SortOrder,
    #[serde(default)]
    pub group_dates_by_day: bool,
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum SortValue {
    Name(NaturalName),
    Path(PathBuf),
    Text(String),
    Size(u64),
    Time(i64),
    Missing,
}

struct DirectedValue(SortValue, SortOrder);

impl PartialEq for DirectedValue {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for DirectedValue {}
impl PartialOrd for DirectedValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for DirectedValue {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if matches!(self.0, SortValue::Missing) || matches!(other.0, SortValue::Missing) {
            self.0.cmp(&other.0)
        } else {
            let cmp = self.0.cmp(&other.0);
            if matches!(self.1, SortOrder::Asc) {
                cmp
            } else {
                cmp.reverse()
            }
        }
    }
}

fn sort_value(entry: &Entry, column: SortColumn, by_day: bool, offset_secs: i64) -> SortValue {
    match column {
        SortColumn::Name => SortValue::Name(NaturalName(entry.name.to_lowercase())),
        SortColumn::Path => SortValue::Path(entry.path.clone()),
        SortColumn::Size => entry.size_bytes.map_or(SortValue::Missing, SortValue::Size),
        SortColumn::Modified | SortColumn::Age | SortColumn::Created => {
            let timestamp = if column == SortColumn::Created {
                entry.created_unix
            } else {
                entry.mtime_unix
            };
            timestamp.map_or(SortValue::Missing, |value| {
                SortValue::Time(if by_day {
                    value.saturating_add(offset_secs).div_euclid(86_400)
                } else {
                    value
                })
            })
        }
        SortColumn::Ext => SortValue::Text(ops::ext_of(&entry.name)),
    }
}

/// Sorts with an optional second criterion. Date grouping uses the same offset
/// as the displayed date; unavailable metadata always follows known values.
pub fn sort_with_secondary(
    entries: &mut [Entry],
    column: SortColumn,
    order: SortOrder,
    group: GroupMode,
    secondary: Option<SecondarySort>,
    offset_secs: i64,
) {
    let Some(secondary) = secondary.filter(|s| !s.column.same_field(column)) else {
        sort(entries, column, order, group);
        return;
    };
    let rank = |e: &Entry| match group {
        GroupMode::FoldersFirst | GroupMode::ColoredFoldersFirst => u8::from(!e.is_dir),
        GroupMode::FilesFirst => u8::from(e.is_dir),
        GroupMode::Mixed => 0,
    };
    let by_day = secondary.group_dates_by_day
        && matches!(
            column,
            SortColumn::Modified | SortColumn::Created | SortColumn::Age
        );
    entries.sort_by_cached_key(|entry| {
        (
            rank(entry),
            DirectedValue(sort_value(entry, column, by_day, offset_secs), order),
            DirectedValue(
                sort_value(entry, secondary.column, false, offset_secs),
                secondary.order,
            ),
            NaturalName(
                if column == SortColumn::Name || secondary.column == SortColumn::Name {
                    String::new()
                } else {
                    entry.name.to_lowercase()
                },
            ),
        )
    });
}

#[derive(Eq, PartialEq)]
struct NaturalName(String);

impl Ord for NaturalName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        natural_name_cmp(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl PartialOrd for NaturalName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Compares ASCII digit runs by value without parsing integers or allocating.
/// Extra leading zeros break a tie only after the remaining name matches.
fn natural_name_cmp(left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (mut li, mut ri) = (0, 0);
    let mut zero_tie = Ordering::Equal;
    while li < left.len() && ri < right.len() {
        if left[li].is_ascii_digit() && right[ri].is_ascii_digit() {
            let le = li + left[li..].iter().take_while(|b| b.is_ascii_digit()).count();
            let re = ri
                + right[ri..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
            let ls = li + left[li..le].iter().take_while(|&&b| b == b'0').count();
            let rs = ri + right[ri..re].iter().take_while(|&&b| b == b'0').count();
            match (le - ls).cmp(&(re - rs)) {
                Ordering::Equal => {}
                order => return order,
            }
            match left[ls..le].cmp(&right[rs..re]) {
                Ordering::Equal => {}
                order => return order,
            }
            if zero_tie == Ordering::Equal {
                zero_tie = (re - ri).cmp(&(le - li));
            }
            li = le;
            ri = re;
        } else {
            match left[li].cmp(&right[ri]) {
                Ordering::Equal => {}
                order => return order,
            }
            li += 1;
            ri += 1;
        }
    }
    left.len()
        .saturating_sub(li)
        .cmp(&right.len().saturating_sub(ri))
        .then(zero_tie)
}

// ----- Formatting ----------------------------------------------------------

/// Wording of a formatted size, supplied by the CALLER.
///
/// This crate holds no translations: the algorithm lives here, the vocabulary
/// lives with the interface. That also keeps the two locale-dependent pieces
/// together — a language that writes `Ko` also writes `1,0`, and separating
/// them is how the decimal mark ended up applied to French alone while
/// Spanish, German and Italian kept an English point.
#[derive(Debug, Clone, Copy)]
pub struct SizeUnits<'a> {
    /// Units by increasing power of 1024: byte, kilo, mega, giga, tera.
    pub steps: [&'a str; 5],
    /// Mark between the integer and the decimal part.
    pub decimal: char,
}

impl SizeUnits<'_> {
    /// Renders `value` with `decimals` places, using the locale's mark.
    fn number(&self, value: f64, decimals: usize) -> String {
        let s = format!("{value:.decimals$}");
        if self.decimal == '.' {
            s
        } else {
            s.replace('.', &self.decimal.to_string())
        }
    }
}

/// Formats a size in bytes with the most appropriate unit.
/// Base-1024 convention (binary), one decimal beyond KB.
pub fn format_size(bytes: u64, units: SizeUnits<'_>) -> String {
    if bytes < 1024 {
        return format!("{bytes} {}", units.steps[0]);
    }
    let mut value = bytes as f64;
    let mut idx = 0usize;
    while value >= 1024.0 && idx + 1 < units.steps.len() {
        value /= 1024.0;
        idx += 1;
    }
    // One decimal beyond the byte step.
    format!("{} {}", units.number(value, 1), units.steps[idx])
}

/// How comfortable the remaining space on a volume is: `0` roomy, `1` low,
/// `2` critical. Used to colour the sidebar capacity badge.
///
/// A share alone is not enough: "90% used" leaves 400 GB on a 4 TB archive,
/// which is no problem at all. So each level pairs a ratio with a ceiling above
/// which no percentage justifies an alarm:
///
///   - the ratios (10% / 20%) are the classic filesystem health marks: ext4
///     reserves 5% for root, and both ext4 and NTFS lose allocation locality
///     below a tenth free, as do SSDs their spare area;
///   - the ceilings (128 / 256 GiB) keep a large archive quiet: 700 GB free is
///     not a warning, whatever fraction of the disk it represents.
///
/// The ratio is what makes this scale from a 3 GB USB stick to an 8 TB archive.
/// An earlier version also had absolute floors (< 4 / 16 GiB free = alarm), but
/// a small removable drive can never hold that much: a 3 GB stick two-thirds
/// EMPTY still has under 4 GiB free and lit up "critical" (red). The ratio
/// already flags a genuinely full small drive (a few % free), so the floors only
/// mis-fired — always on tiny drives, and redundant on large ones.
pub fn free_space_level(free: u64, total: u64) -> i32 {
    const GIB: u64 = 1024 * 1024 * 1024;
    if total == 0 {
        return 0;
    }
    if free < total / 10 && free < 128 * GIB {
        return 2;
    }
    if free < total / 5 && free < 256 * GIB {
        return 1;
    }
    0
}

/// Formats a used/total pair for the capacity gauge, both figures sharing the
/// **total's** unit so they can be compared at a glance: `26.0 / 57.3 GB`.
///
/// [`format_size`] cannot do this — called twice it picks each number's own
/// unit, so a nearly empty disk would read "900 Mo/1,8 To" and force the reader
/// to convert before judging anything. Same base-1024 convention and same
/// localized unit names, so the gauge agrees with the size column.
///
/// Used rather than free, and it must stay that way: the bar beside these
/// figures grows as the volume fills, so a figure counting DOWN while the bar
/// counts up left the reader with two contradictory readings of one fact. The
/// free space has its own, unambiguous place in the hover hint.
pub fn format_used_total(used: u64, total: u64, units: SizeUnits<'_>) -> String {
    // Unit of the total: the larger of the two, so the pair stays comparable.
    let mut scale = 1.0_f64;
    let mut idx = 0usize;
    while (total as f64) / scale >= 1024.0 && idx + 1 < units.steps.len() {
        scale *= 1024.0;
        idx += 1;
    }
    let decimals = if idx == 0 { 0 } else { 1 };
    // Spaces around the slash: at this size the two figures ran into the
    // separator and read as one long number.
    format!(
        "{} / {} {}",
        units.number(used as f64 / scale, decimals),
        units.number(total as f64 / scale, decimals),
        units.steps[idx]
    )
}

/// A single bounded walk over `path` computing BOTH its recursive **max mtime**
/// (the most recent regular file modification date among descendants, up
/// to `mtime_depth` levels) AND its recursive **total size** (sum of descendant
/// files' bytes, up to `size_depth` levels). `depth = 1` = direct children, `2`
/// = grandchildren, …; a depth of `0` DISABLES that metric (its result is
/// `None`). Doing both in one traversal costs a single `stat` per entry instead
/// of two — the reason the two "folder date"/"folder size" options share it.
///
/// Symbolic links are NOT followed (`DirEntry::metadata`) → no loops or runaway
/// cost; only regular FILES add to the size. Errors (permission, broken link)
/// are ignored: a partial result beats none. If no readable file date is found
/// within the requested depth, the root folder's own date is used as a fallback.
pub fn recursive_folder_stats(
    path: &Path,
    mtime_depth: u32,
    size_depth: u32,
) -> (Option<i64>, Option<u64>) {
    fn to_unix(md: &std::fs::Metadata) -> Option<i64> {
        md.modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() as i64)
    }
    fn walk(
        dir: &Path,
        mtime_left: u32,
        size_left: u32,
        max_mtime: &mut Option<i64>,
        total_size: &mut Option<u64>,
    ) {
        if mtime_left == 0 && size_left == 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let Ok(md) = entry.metadata() else {
                continue; // does not follow symbolic links
            };
            if mtime_left > 0
                && md.is_file()
                && let Some(m) = to_unix(&md)
                && max_mtime.is_none_or(|cur| m > cur)
            {
                *max_mtime = Some(m);
            }
            if size_left > 0
                && md.is_file()
                && let Some(total) = total_size.as_mut()
            {
                *total = total.saturating_add(md.len());
            }
            if md.is_dir() {
                walk(
                    &entry.path(),
                    mtime_left.saturating_sub(1),
                    size_left.saturating_sub(1),
                    max_mtime,
                    total_size,
                );
            }
        }
    }
    // Directory timestamps describe changes to directory entries, not file
    // contents. They must never compete with descendant file timestamps.
    let mut max_mtime = None;
    let mut total_size = if size_depth > 0 { Some(0) } else { None };
    walk(
        path,
        mtime_depth,
        size_depth,
        &mut max_mtime,
        &mut total_size,
    );
    if mtime_depth > 0 && max_mtime.is_none() {
        max_mtime = std::fs::metadata(path).ok().as_ref().and_then(to_unix);
    }
    (max_mtime, total_size)
}

/// Recursive **max mtime** up to `depth` levels — the mtime-only case of
/// [`recursive_folder_stats`]. `depth = 0` = the folder's own mtime.
pub fn recursive_max_mtime(path: &Path, depth: u32) -> Option<i64> {
    // `recursive_folder_stats` treats an mtime depth of 0 as "disabled" (`None`),
    // but this function's historical contract is that depth 0 = the folder's own
    // mtime — handled directly here.
    if depth == 0 {
        return std::fs::metadata(path)
            .ok()
            .and_then(|md| md.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
    }
    recursive_folder_stats(path, depth, 0).0
}

/// ISO-like format, locale-independent: `YYYY-MM-DD HH:MM`. It stays
/// readable in every language without depending on `chrono`.
///
/// `offset_secs` shifts the Unix (UTC) timestamp before decomposition: `0` = UTC,
/// a local offset (set by the GUI) = local time. The timezone is a user
/// setting — the core stays agnostic by receiving the already-resolved offset.
pub fn format_mtime(unix: i64, offset_secs: i64) -> String {
    let unix = unix + offset_secs;
    let days_from_epoch = unix.div_euclid(86_400);
    let secs_in_day = unix.rem_euclid(86_400);
    let hh = (secs_in_day / 3600) as u32;
    let mm = ((secs_in_day % 3600) / 60) as u32;

    let (y, mo, d) = civil_from_days(days_from_epoch);
    format!("{y:04}-{mo:02}-{d:02} {hh:02}:{mm:02}")
}

/// Compact units for the "age" column depending on the language:
/// `(minute, day, month, year, "just now")`. The hour uses `h` and
/// minutes the apostrophe `'` (compact and language-neutral, for example "2 h 50'").
#[derive(Debug, Clone, Copy)]
pub struct AgeUnits<'a> {
    pub minute: &'a str,
    pub day: &'a str,
    pub month: &'a str,
    pub year: &'a str,
    /// Whole wording for "less than a minute ago" — a sentence, not a unit.
    pub now: &'a str,
}

/// Formats the **age** (now − mtime) compactly, readable at a glance:
/// `42 min`, `2 h 50'`, `25d`, `3mo`, `2y`. `now_unix` and
/// `mtime_unix` are Unix seconds.
pub fn format_age(mtime_unix: i64, now_unix: i64, units: AgeUnits<'_>) -> String {
    let secs = (now_unix - mtime_unix).max(0);
    if secs < 60 {
        return units.now.to_string();
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins} {}", units.minute);
    }
    let hours = mins / 60;
    if hours < 24 {
        let m = mins % 60;
        return format!("{hours} h {m:02}'");
    }
    let days = hours / 24;
    if days < 31 {
        return format!("{days}{}", units.day);
    }
    if days < 365 {
        let mo = days / 30;
        return format!("{mo}{}", units.month);
    }
    let years = days / 365;
    format!("{years}{}", units.year)
}

/// "Heat" index of the age, for the hot→cold color gradient of the
/// "age" column: `0` = very recent (hot) … `6` = old (cold).
pub fn age_bucket(mtime_unix: i64, now_unix: i64) -> i32 {
    let secs = (now_unix - mtime_unix).max(0);
    let hours = secs / 3600;
    let days = hours / 24;
    if hours < 1 {
        0
    } else if hours < 6 {
        1
    } else if days < 1 {
        2
    } else if days < 7 {
        3
    } else if days < 30 {
        4
    } else if days < 365 {
        5
    } else {
        6
    }
}

/// Converts days-since-1970 → (year, month, day) (Howard Hinnant's
/// algorithm, public domain). Avoids the dependency on `chrono` for this
/// minimal need.
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m, d)
}

/// First character of a name, as a section. Letters are compared by their
/// upper-case code point, which keeps every script together without naming
/// any; only the initials present in a folder become sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Initial {
    Digits,
    Letter(char),
    Other,
}

/// Extension of a file, as a section. A file without one is listed after
/// every named extension rather than first, where an empty string would sort.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExtensionKey {
    Named(String),
    Missing,
}

/// Section an entry belongs to. The derived order is the display order of
/// the sections of one criterion; `Folders` and `Unknown` are placed by the
/// sectioning pass, not by this order.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SectionKey {
    /// Every folder, when folders are kept apart from the criterion.
    Folders,
    Initial(Initial),
    /// Display rank of a kind, see `kind_rank`.
    Kind(u8),
    Extension(ExtensionKey),
    /// Index of a size tranche, see `size_bucket`.
    Size(u8),
    /// Index of a date tranche, see `date_bucket`.
    Date(u8),
    /// The criterion's value is missing for this entry.
    Unknown,
}

/// Display rank of a kind when a listing is sectioned by kind: folders first,
/// then the recognised kinds in alphabetical order, then plain files, whose
/// section gathers everything the classification did not recognise.
pub fn kind_rank(kind: FileKind) -> u8 {
    match kind {
        FileKind::Folder => 0,
        FileKind::Application => 1,
        FileKind::Archive => 2,
        FileKind::Audio => 3,
        FileKind::Config => 4,
        FileKind::Document => 5,
        FileKind::Image => 6,
        FileKind::Video => 7,
        FileKind::File => 8,
    }
}

/// Inverse of `kind_rank`, for naming a kind section.
pub fn kind_from_rank(rank: u8) -> FileKind {
    match rank {
        0 => FileKind::Folder,
        1 => FileKind::Application,
        2 => FileKind::Archive,
        3 => FileKind::Audio,
        4 => FileKind::Config,
        5 => FileKind::Document,
        6 => FileKind::Image,
        7 => FileKind::Video,
        _ => FileKind::File,
    }
}

/// Number of size tranches, indices `0..SIZE_BUCKETS`.
pub const SIZE_BUCKETS: u8 = 7;

/// Size tranche of a file. Bounds use the same binary units as the displayed
/// sizes: empty, then below 16 KB, 1 MB, 128 MB, 1 GB and 4 GB, then beyond.
pub fn size_bucket(bytes: u64) -> u8 {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    match bytes {
        0 => 0,
        b if b < 16 * KB => 1,
        b if b < MB => 2,
        b if b < 128 * MB => 3,
        b if b < GB => 4,
        b if b < 4 * GB => 5,
        _ => 6,
    }
}

/// Number of date tranches, indices `0..DATE_BUCKETS`.
pub const DATE_BUCKETS: u8 = 7;

/// Date tranche of a stamp, on the local civil day: today, yesterday, the
/// last 7 days, the last 30 days, earlier this year, last year, long ago.
/// Calendar weeks are avoided on purpose, their first day depending on the
/// locale. A stamp ahead of the clock counts as today.
pub fn date_bucket(stamp_unix: i64, now_unix: i64, offset_secs: i64) -> u8 {
    let day = stamp_unix.saturating_add(offset_secs).div_euclid(86_400);
    let today = now_unix.saturating_add(offset_secs).div_euclid(86_400);
    let ago = today - day;
    if ago <= 0 {
        0
    } else if ago == 1 {
        1
    } else if ago < 7 {
        2
    } else if ago < 30 {
        3
    } else {
        let (year, _, _) = civil_from_days(day);
        let (this_year, _, _) = civil_from_days(today);
        if year == this_year {
            4
        } else if year + 1 == this_year {
            5
        } else {
            6
        }
    }
}

fn initial_of(name: &str) -> Initial {
    let Some(first) = name.chars().next() else {
        return Initial::Other;
    };
    if first.is_numeric() {
        Initial::Digits
    } else if first.is_alphabetic() {
        Initial::Letter(first.to_uppercase().next().unwrap_or(first))
    } else {
        Initial::Other
    }
}

/// Section of an entry under a criterion. Folders have no extension of their
/// own, so sectioning by extension always keeps them apart, whatever the
/// option says.
fn section_of(
    entry: &Entry,
    by: GroupBy,
    folders_apart: bool,
    now_unix: i64,
    offset_secs: i64,
) -> SectionKey {
    if entry.is_dir && (folders_apart || by == GroupBy::Extension) {
        return SectionKey::Folders;
    }
    match by {
        GroupBy::Name => SectionKey::Initial(initial_of(&entry.name)),
        GroupBy::Kind => SectionKey::Kind(kind_rank(entry.kind)),
        GroupBy::Extension => {
            let ext = ops::ext_of(&entry.name);
            SectionKey::Extension(if ext.is_empty() {
                ExtensionKey::Missing
            } else {
                ExtensionKey::Named(ext)
            })
        }
        GroupBy::Size => entry.size_bytes.map_or(SectionKey::Unknown, |bytes| {
            SectionKey::Size(size_bucket(bytes))
        }),
        GroupBy::Modified => entry.mtime_unix.map_or(SectionKey::Unknown, |stamp| {
            SectionKey::Date(date_bucket(stamp, now_unix, offset_secs))
        }),
        GroupBy::Created => entry.created_unix.map_or(SectionKey::Unknown, |stamp| {
            SectionKey::Date(date_bucket(stamp, now_unix, offset_secs))
        }),
    }
}

/// Section of an entry under `settings`, or `None` for a flat listing.
pub fn section_key(
    entry: &Entry,
    settings: &GroupSettings,
    now_unix: i64,
    offset_secs: i64,
) -> Option<SectionKey> {
    settings
        .by
        .map(|by| section_of(entry, by, settings.folders_apart, now_unix, offset_secs))
}

/// Leading key of the sectioning pass. Folders kept apart and unknown values
/// sit in fixed tiers; only the criterion's own sections follow the sort
/// direction, and only when the sort reads the same field.
#[derive(PartialEq, Eq)]
struct SectionRank {
    tier: u8,
    key: SectionKey,
    reverse: bool,
}

impl Ord for SectionRank {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tier.cmp(&other.tier).then_with(|| {
            let order = self.key.cmp(&other.key);
            if self.reverse { order.reverse() } else { order }
        })
    }
}

impl PartialOrd for SectionRank {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Gathers a sorted listing into sections. A stable pass over entries that
/// `sort` or `sort_with_secondary` already ordered: inside a section the
/// folder rank, the criterion and the secondary criterion keep their effect
/// untouched, and the sections themselves line up in display order. Does
/// nothing without a criterion.
pub fn group_sections(
    entries: &mut [Entry],
    settings: &GroupSettings,
    column: SortColumn,
    order: SortOrder,
    group: GroupMode,
    now_unix: i64,
    offset_secs: i64,
) {
    let Some(by) = settings.by else {
        return;
    };
    let reverse =
        matches!(order, SortOrder::Desc) && by.sort_column().is_some_and(|c| c.same_field(column));
    let folders_trail = matches!(group, GroupMode::FilesFirst);
    entries.sort_by_cached_key(|entry| {
        let key = section_of(entry, by, settings.folders_apart, now_unix, offset_secs);
        let tier = match key {
            SectionKey::Folders if folders_trail => 3,
            SectionKey::Folders => 0,
            SectionKey::Unknown => 2,
            _ => 1,
        };
        SectionRank { tier, key, reverse }
    });
}

#[cfg(test)]
mod tests {

    /// The environment is handed in, so these assert the PARSING rather than
    /// whatever the machine running them happens to define.
    fn fake_env(name: &str) -> Option<String> {
        match name {
            "APPDATA" => Some(r"C:\Users\someone\AppData\Roaming".to_owned()),
            "ProgramFiles(x86)" => Some(r"C:\Program Files (x86)".to_owned()),
            "HOME" => Some("/home/someone".to_owned()),
            "USER" => Some("someone".to_owned()),
            _ => None,
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_variables_expand_only_when_they_exist() {
        let expand = |text: &str| expand_variables_with(text, fake_env);

        assert_eq!(
            expand(r"%APPDATA%\Favnyr"),
            r"C:\Users\someone\AppData\Roaming\Favnyr"
        );
        // Two real variables carry parentheses, so a letters-only name would
        // have missed them.
        assert_eq!(
            expand(r"%ProgramFiles(x86)%\Tool"),
            r"C:\Program Files (x86)\Tool"
        );
        // Anywhere in the path, not just at the start.
        assert_eq!(
            expand(r"C:\x\%APPDATA%"),
            r"C:\x\C:\Users\someone\AppData\Roaming"
        );

        // Untouched: an unknown name reaches the caller so it can say so, and a
        // percent sign that names nothing is just a character in a folder name.
        assert_eq!(expand("%NOT_A_VARIABLE%"), "%NOT_A_VARIABLE%");
        assert_eq!(expand("Report 100% final"), "Report 100% final");
        assert_eq!(expand("50%-75%"), "50%-75%");
        assert_eq!(expand("%%"), "%%");
        assert_eq!(expand("%unterminated"), "%unterminated");
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_variables_expand_in_both_spellings() {
        let expand = |text: &str| expand_variables_with(text, fake_env);

        assert_eq!(expand("$HOME/Documents"), "/home/someone/Documents");
        assert_eq!(expand("${HOME}/Documents"), "/home/someone/Documents");
        // Mid-path, which is the form a shell user reaches for.
        assert_eq!(expand("/home/$USER/Documents"), "/home/someone/Documents");
        // The braces are what allow a name to be followed by a letter.
        assert_eq!(expand("${USER}name"), "someonename");
        assert_eq!(expand("$USERname"), "$USERname");

        // Untouched: unknown names, and a dollar that opens nothing.
        assert_eq!(expand("$NOT_A_VARIABLE/x"), "$NOT_A_VARIABLE/x");
        assert_eq!(expand("price $ 5"), "price $ 5");
        assert_eq!(expand("${unterminated"), "${unterminated");
    }

    #[test]
    fn a_plain_path_is_returned_unchanged() {
        // Nothing to expand must mean nothing altered, on either platform.
        let typed = if cfg!(windows) {
            r"C:\Users\someone\Documents"
        } else {
            "/home/someone/Documents"
        };
        assert_eq!(expand_typed_path(typed), PathBuf::from(typed));
    }

    #[cfg(windows)]
    #[test]
    fn typed_folder_addresses_complete_only_bare_drive_roots() {
        for letter in ['R', 'r', 'Q', 'q'] {
            let typed = format!("{letter}:");
            let normalized = expand_typed_folder_path(&typed);
            assert_eq!(normalized, PathBuf::from(format!("{letter}:\\")));
            assert!(normalized.is_absolute());
            assert_eq!(
                normalized.join("File01.txt"),
                PathBuf::from(format!("{letter}:\\File01.txt"))
            );
            assert_eq!(expand_typed_path(&typed), PathBuf::from(typed));
        }
        for typed in [
            r"R:\",
            "R:/",
            r"R:\folder01",
            "R:folder01",
            r"\\server01\folder01",
            "folder01",
            "1:",
            "RR:",
            ":",
        ] {
            assert_eq!(expand_typed_folder_path(typed), PathBuf::from(typed));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn typed_folder_addresses_preserve_colons_on_other_platforms() {
        for typed in ["R:", "r:", "R:folder01", "folder01", "/folder01"] {
            assert_eq!(expand_typed_folder_path(typed), PathBuf::from(typed));
        }
    }

    #[test]
    fn the_home_shorthand_still_works() {
        let home = dirs::home_dir().unwrap_or_else(std::env::temp_dir);
        assert_eq!(expand_typed_path("~"), home);
        assert_eq!(expand_typed_path("~/Documents"), home.join("Documents"));
        #[cfg(windows)]
        assert_eq!(expand_typed_path(r"~\Documents"), home.join("Documents"));
        // Only at the very start: a tilde inside a name is a name.
        assert_eq!(expand_typed_path("backup~1"), PathBuf::from("backup~1"));
    }
    use super::*;

    /// Wording the interface supplies for English and French. Mirrored here so
    /// the formatting assertions keep testing the exact rendered strings.
    const EN: SizeUnits<'static> = SizeUnits {
        steps: ["B", "KB", "MB", "GB", "TB"],
        decimal: '.',
    };
    const FR: SizeUnits<'static> = SizeUnits {
        steps: ["o", "Ko", "Mo", "Go", "To"],
        decimal: ',',
    };
    const FR_AGE: AgeUnits<'static> = AgeUnits {
        minute: "min",
        day: "j",
        month: "mois",
        year: "an",
        now: "à l'instant",
    };

    #[test]
    fn classify_folder_overrides_extension() {
        assert_eq!(classify_kind(Some("zip"), true), FileKind::Folder);
    }

    #[test]
    fn unc_server_root_detects_bare_server_only() {
        use std::path::Path;
        // Server root (no share) → host name.
        assert_eq!(unc_server_root(Path::new(r"\\NAS")), Some("NAS".into()));
        assert_eq!(unc_server_root(Path::new(r"\\NAS\")), Some("NAS".into()));
        assert_eq!(
            unc_server_root(Path::new(r"\\192.168.1.50")),
            Some("192.168.1.50".into())
        );
        // With a share OR a local path OR just "\\" → not a server root.
        assert_eq!(unc_server_root(Path::new(r"\\NAS\media")), None);
        assert_eq!(unc_server_root(Path::new(r"\\NAS\media\sub")), None);
        assert_eq!(unc_server_root(Path::new(r"C:\Users")), None);
        assert_eq!(unc_server_root(Path::new(r"\\")), None);
    }

    #[cfg(windows)]
    #[test]
    fn unc_share_parent_only_at_share_root() {
        use std::path::Path;
        // Share root → server root.
        assert_eq!(
            unc_share_parent(Path::new(r"\\NAS\media")),
            Some(PathBuf::from(r"\\NAS"))
        );
        assert_eq!(
            unc_share_parent(Path::new(r"\\NAS\media\")),
            Some(PathBuf::from(r"\\NAS"))
        );
        // Share subfolder → None (Path::parent() is enough).
        assert_eq!(unc_share_parent(Path::new(r"\\NAS\media\sub")), None);
        // Local paths / server root: None.
        assert_eq!(unc_share_parent(Path::new(r"C:\Users")), None);
        assert_eq!(unc_share_parent(Path::new(r"\\NAS")), None);
    }

    #[test]
    fn is_unc_path_only_true_for_network_shares() {
        use std::path::Path;
        assert!(is_unc_path(Path::new(r"\\NAS\media")));
        assert!(is_unc_path(Path::new(r"\\NAS")));
        // LOCAL namespaces (verbatim / device) → not network.
        assert!(!is_unc_path(Path::new(r"\\?\C:\x")));
        assert!(!is_unc_path(Path::new(r"\\.\PhysicalDrive0")));
        assert!(!is_unc_path(Path::new(r"C:\Users")));
    }

    #[test]
    fn classify_known_extensions() {
        // Both lists are searched by bisection: unsorted, they would silently
        // stop matching some of their own entries.
        assert!(IMAGE_EXTENSIONS.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(ARCHIVE_EXTENSIONS.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(classify_kind(Some("PNG"), false), FileKind::Image);
        for ext in ["af", "afdesign", "afphoto", "afpub"] {
            assert_eq!(classify_kind(Some(ext), false), FileKind::Image, "{ext}");
        }
        // Every archive extension still classifies as one after the move out of
        // the match arm into a bisected list.
        for ext in ARCHIVE_EXTENSIONS {
            assert_eq!(classify_kind(Some(ext), false), FileKind::Archive, "{ext}");
        }
        assert_eq!(classify_kind(Some("toml"), false), FileKind::Config);
        assert_eq!(classify_kind(Some("mp3"), false), FileKind::Audio);
        assert_eq!(classify_kind(Some("mp4"), false), FileKind::Video);
        assert_eq!(
            classify_kind(Some("AppImage"), false),
            FileKind::Application
        );
        assert_eq!(classify_kind(Some("zip"), false), FileKind::Archive);
        assert_eq!(classify_kind(Some("pdf"), false), FileKind::Document);
    }

    #[test]
    fn classify_unknown_extension_is_file() {
        assert_eq!(classify_kind(Some("xyz123"), false), FileKind::File);
        assert_eq!(classify_kind(None, false), FileKind::File);
    }

    #[test]
    fn the_capacity_warning_weighs_the_share_against_the_amount() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const TIB: u64 = 1024 * GIB;

        // Roomy.
        assert_eq!(free_space_level(38 * GIB, 64 * GIB), 0);
        assert_eq!(free_space_level(180 * GIB, 460 * GIB), 0);
        // A share alone would condemn this one: 8.75% free, but 700 GiB is
        // nobody's emergency. The ceiling is what keeps a big archive quiet.
        assert_eq!(free_space_level(700 * GIB, 8 * TIB), 0);
        // Small removable drives, mostly EMPTY, must read as roomy — the whole
        // point of dropping the absolute floors. A 3 GB stick two-thirds free
        // never reaches 4 GiB free; a 16 GB stick a quarter free never reaches
        // 16 GiB. Both used to light up red / amber.
        assert_eq!(free_space_level(2 * GIB, 3 * GIB), 0); // 67% free
        assert_eq!(free_space_level(4 * GIB, 16 * GIB), 0); // 25% free

        // Low: the share, not any floor, is what flags these.
        assert_eq!(free_space_level(12 * GIB, 64 * GIB), 1); // 18.75%
        assert_eq!(free_space_level(200 * GIB, 8 * TIB), 1);

        // Critical.
        assert_eq!(free_space_level(5 * GIB, 64 * GIB), 2); // 7.8%
        assert_eq!(free_space_level(50 * GIB, TIB), 2); // 5%
        assert_eq!(free_space_level(100 * GIB, 8 * TIB), 2); // under the ceiling
        // A large disk with almost nothing left: the share alone (0.6%) is well
        // under a tenth, so it is caught without any floor.
        assert_eq!(free_space_level(3 * GIB, 500 * GIB), 2);
        // A genuinely full SMALL drive is still flagged — the share scales down
        // with it: 0.5 GB on an 8 GB stick is 6%.
        assert_eq!(free_space_level(GIB / 2, 8 * GIB), 2);

        // Unmeasurable volume: no capacity, so nothing to warn about.
        assert_eq!(free_space_level(0, 0), 0);
    }

    #[test]
    fn a_capacity_pair_shares_one_unit_so_the_two_figures_compare() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MIB: u64 = 1024 * 1024;
        const TIB: u64 = 1024 * GIB;

        // Both figures in the total's unit — calling `format_size` twice would
        // have picked a unit per number.
        assert_eq!(format_used_total(26 * GIB, 64 * GIB, EN), "26.0 / 64.0 GB");
        assert_eq!(format_used_total(26 * GIB, 64 * GIB, FR), "26,0 / 64,0 Go");

        // A barely used volume keeps the total's unit and reads near zero,
        // which is what it means. No special case is needed now that the
        // figure counts UP alongside the bar instead of down against it.
        assert_eq!(format_used_total(900 * MIB, 2 * TIB, EN), "0.0 / 2.0 TB");

        // Kept honest against the size column: same base-1024 convention, so a
        // drive sold as "64 GB" reads the same here as everywhere else.
        assert_eq!(format_size(64_000_000_000, EN), "59.6 GB");
        assert_eq!(
            format_used_total(32_000_000_000, 64_000_000_000, EN),
            "29.8 / 59.6 GB"
        );

        // Tiny volume: bytes carry no decimal.
        assert_eq!(format_used_total(200, 900, EN), "200 / 900 B");
    }

    #[test]
    fn only_programs_and_untyped_files_can_be_launched() {
        // Real candidates for "launch with these files".
        assert!(FileKind::Application.can_be_program()); // .sh, .appimage, binary
        assert!(FileKind::File.can_be_program()); // binary/script WITHOUT an extension
        // Data: never a program, EVEN with the executable bit (FAT/NTFS
        // 0777 mount) → fixes the incorrect "Open with this program" label
        // on an image/document/etc. on Linux.
        assert!(!FileKind::Image.can_be_program());
        assert!(!FileKind::Video.can_be_program());
        assert!(!FileKind::Audio.can_be_program());
        assert!(!FileKind::Document.can_be_program());
        assert!(!FileKind::Archive.can_be_program());
        assert!(!FileKind::Config.can_be_program());
        assert!(!FileKind::Folder.can_be_program());
    }

    #[test]
    fn format_age_buckets_and_text() {
        const H: i64 = 3600;
        const D: i64 = 86_400;
        let now = 1_000_000_000;
        // < 1 min → "à l'instant".
        assert_eq!(format_age(now - 30, now, FR_AGE), "à l'instant");
        assert_eq!(age_bucket(now - 30, now), 0);
        // minutes.
        assert_eq!(format_age(now - 42 * 60, now, FR_AGE), "42 min");
        // hours + minutes ("2 h 05'").
        assert_eq!(format_age(now - (2 * H + 5 * 60), now, FR_AGE), "2 h 05'");
        // days.
        assert_eq!(format_age(now - 25 * D, now, FR_AGE), "25j");
        assert_eq!(age_bucket(now - 25 * D, now), 4);
        // mtime in the future (clock) → clamped to 0 → "à l'instant".
        assert_eq!(format_age(now + 9999, now, FR_AGE), "à l'instant");
    }

    #[test]
    fn age_bucket_is_monotonic_cold() {
        const D: i64 = 86_400;
        let now = 1_000_000_000;
        // The older it is, the bigger the bucket (colder).
        assert!(age_bucket(now - 30, now) < age_bucket(now - 10 * D, now));
        assert_eq!(age_bucket(now - 400 * D, now), 6);
    }

    #[test]
    fn format_size_units() {
        assert_eq!(format_size(0, EN), "0 B");
        assert_eq!(format_size(512, EN), "512 B");
        assert_eq!(format_size(1024, EN), "1.0 KB");
        assert_eq!(format_size(1536, EN), "1.5 KB");
        assert_eq!(format_size(1024 * 1024, EN), "1.0 MB");
    }

    #[test]
    fn format_size_fr_uses_o_and_comma() {
        assert_eq!(format_size(1024, FR), "1,0 Ko");
        assert_eq!(format_size(1_500_000_000, FR), "1,4 Go");
    }

    #[test]
    fn format_mtime_iso() {
        // Known boundaries (offset 0 = UTC):
        assert_eq!(format_mtime(0, 0), "1970-01-01 00:00");
        assert_eq!(format_mtime(86_400, 0), "1970-01-02 00:00");
        // 2000-01-01 00:00:00 UTC = 946_684_800
        assert_eq!(format_mtime(946_684_800, 0), "2000-01-01 00:00");
        // Format is always `YYYY-MM-DD HH:MM` (16 chars).
        assert_eq!(format_mtime(1_780_948_604, 0).len(), 16);
        // Local offset applied: +2 h → same clock shifted by 2 h.
        assert_eq!(format_mtime(0, 2 * 3600), "1970-01-01 02:00");
        // Negative offset crossing midnight.
        assert_eq!(format_mtime(0, -3600), "1969-12-31 23:00");
    }

    #[test]
    fn sort_folders_first_then_name_asc() {
        let mut v = vec![
            make_entry("zeta.txt", false),
            make_entry("alpha-dir", true),
            make_entry("Bravo.png", false),
            make_entry("aaa-dir", true),
        ];
        sort(
            &mut v,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
        );
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["aaa-dir", "alpha-dir", "Bravo.png", "zeta.txt"]);
    }

    #[test]
    fn sort_files_first_then_name_asc() {
        let mut v = vec![
            make_entry("zeta.txt", false),
            make_entry("alpha-dir", true),
            make_entry("Bravo.png", false),
            make_entry("aaa-dir", true),
        ];
        sort(
            &mut v,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FilesFirst,
        );
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        // Files (alpha) then folders (alpha).
        assert_eq!(names, ["Bravo.png", "zeta.txt", "aaa-dir", "alpha-dir"]);
    }

    #[test]
    fn sort_colored_folders_first_prepares_folder_and_file_blocks() {
        let mut v = vec![
            make_entry("zeta.txt", false),
            make_entry("alpha-dir", true),
            make_entry("Bravo.png", false),
            make_entry("aaa-dir", true),
        ];
        sort(
            &mut v,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::ColoredFoldersFirst,
        );
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["aaa-dir", "alpha-dir", "Bravo.png", "zeta.txt"]);
    }

    #[test]
    fn sort_mixed_interleaves_by_name_asc() {
        let mut v = vec![
            make_entry("zeta.txt", false),
            make_entry("alpha-dir", true),
            make_entry("Bravo.png", false),
            make_entry("aaa-dir", true),
        ];
        sort(&mut v, SortColumn::Name, SortOrder::Asc, GroupMode::Mixed);
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        // No grouping: everything is sorted together (case-insensitive).
        assert_eq!(names, ["aaa-dir", "alpha-dir", "Bravo.png", "zeta.txt"]);
    }

    #[test]
    fn sort_name_desc_keeps_folders_on_top() {
        let mut v = vec![
            make_entry("zeta.txt", false),
            make_entry("alpha-dir", true),
            make_entry("Bravo.png", false),
            make_entry("aaa-dir", true),
        ];
        sort(
            &mut v,
            SortColumn::Name,
            SortOrder::Desc,
            GroupMode::FoldersFirst,
        );
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        // Descending reverses the names WITHIN each block, but not the grouping:
        // folders stay on top.
        assert_eq!(names, ["alpha-dir", "aaa-dir", "zeta.txt", "Bravo.png"]);
    }

    #[test]
    fn sort_name_compares_digit_runs_and_leading_zeros() {
        let mut entries = vec![
            make_entry("20_item_a.log", false),
            make_entry("2_item_b.log", false),
            make_entry("21.log", false),
            make_entry("2.log", false),
            make_entry("02.log", false),
            make_entry("20.log", false),
        ];
        sort(
            &mut entries,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::Mixed,
        );
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "02.log",
                "2.log",
                "2_item_b.log",
                "20.log",
                "20_item_a.log",
                "21.log"
            ]
        );
        sort(
            &mut entries,
            SortColumn::Name,
            SortOrder::Desc,
            GroupMode::Mixed,
        );
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names.first().copied(), Some("21.log"));
        assert_eq!(names.last().copied(), Some("02.log"));
    }

    #[test]
    fn sort_extension_uses_natural_names_within_one_type() {
        let mut entries = vec![
            make_entry("20_task.log", false),
            make_entry("2_task.log", false),
            make_entry("2_task.txt", false),
        ];
        sort(
            &mut entries,
            SortColumn::Ext,
            SortOrder::Asc,
            GroupMode::Mixed,
        );
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["2_task.log", "20_task.log", "2_task.txt"]);
    }

    #[test]
    fn secondary_name_sorts_within_local_creation_day_and_keeps_missing_last() {
        let mut entries = vec![
            make_entry("z.txt", false),
            make_entry("b.txt", false),
            make_entry("a.txt", false),
            make_entry("c.txt", false),
        ];
        entries[1].created_unix = Some(86_400 - 1_800);
        entries[2].created_unix = Some(86_400 + 1_000);
        entries[3].created_unix = Some(2 * 86_400);
        sort_with_secondary(
            &mut entries,
            SortColumn::Created,
            SortOrder::Desc,
            GroupMode::Mixed,
            Some(SecondarySort {
                column: SortColumn::Name,
                order: SortOrder::Asc,
                group_dates_by_day: true,
            }),
            3_600,
        );
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["c.txt", "a.txt", "b.txt", "z.txt"]);
    }

    #[test]
    fn secondary_size_breaks_extension_ties_without_reversing_folder_group() {
        let mut entries = vec![
            sized_entry("small.txt", 1),
            sized_entry("large.txt", 9),
            make_entry("folder01", true),
            sized_entry("other.bin", 5),
        ];
        sort_with_secondary(
            &mut entries,
            SortColumn::Ext,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
            Some(SecondarySort {
                column: SortColumn::Size,
                order: SortOrder::Desc,
                group_dates_by_day: false,
            }),
            0,
        );
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["folder01", "other.bin", "large.txt", "small.txt"]);
    }

    #[test]
    fn sort_ext_groups_by_extension_then_name() {
        let mut v = vec![
            make_entry("b.txt", false),
            make_entry("a.txt", false),
            make_entry("C.png", false),
            make_entry("a.png", false),
        ];
        sort(&mut v, SortColumn::Ext, SortOrder::Asc, GroupMode::Mixed);
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        // Grouped by extension (png before txt), then by name (case-insensitive).
        assert_eq!(names, ["a.png", "C.png", "a.txt", "b.txt"]);
    }

    #[test]
    fn sort_size_desc_keeps_folders_on_top() {
        let mut v = vec![
            sized_entry("big.bin", 10_000_000),
            sized_entry("small.bin", 10),
            make_entry("dir", true),
        ];
        sort(
            &mut v,
            SortColumn::Size,
            SortOrder::Desc,
            GroupMode::FoldersFirst,
        );
        assert!(v[0].is_dir, "folder must remain on top regardless of size");
        assert_eq!(v[1].name, "big.bin");
        assert_eq!(v[2].name, "small.bin");
    }

    #[test]
    fn list_dir_reads_temp() {
        let tmp = std::env::temp_dir().join(format!("favnyr-fs-test-{}", nano()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("a.txt"), b"hello").unwrap();
        std::fs::create_dir_all(tmp.join("sub")).unwrap();
        std::fs::write(tmp.join(".hidden"), b"x").unwrap();

        let mut entries = list_dir(&tmp, false).unwrap();
        sort(
            &mut entries,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
        );
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["sub", "a.txt"]);

        let entries_hidden = list_dir(&tmp, true).unwrap();
        assert_eq!(entries_hidden.len(), 3);

        // Hidden counter: returned regardless of `include_hidden`.
        let (visible, hidden_n) = list_dir_counted(&tmp, false).unwrap();
        assert_eq!(visible.len(), 2); // sub + a.txt
        assert_eq!(hidden_n, 1); // .hidden
        let (all, hidden_n2) = list_dir_counted(&tmp, true).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(hidden_n2, 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn list_dir_follows_symlink_to_dir() {
        // A symbolic link to a FOLDER must be classified `is_dir = true`
        // (otherwise Favnyr would open it in the file manager instead of navigating).
        let tmp = std::env::temp_dir().join(format!("favnyr-symlink-{}", nano()));
        std::fs::create_dir_all(tmp.join("realdir")).unwrap();
        let link = tmp.join("linkdir");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(tmp.join("realdir"), &link).is_ok();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(tmp.join("realdir"), &link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let made = false;
        // Link creation is often refused without privilege (Windows) → only
        // assert if the link was actually created (keeps the test non-flaky in restricted CI).
        if made {
            let (entries, _) = list_dir_counted(&tmp, false).unwrap();
            let e = entries
                .iter()
                .find(|e| e.name == "linkdir")
                .expect("linkdir listed");
            assert!(e.is_dir, "a link to a directory must have is_dir = true");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn list_dir_reports_target_size_and_date_for_a_symlink() {
        // A link stores a path, so its own length is a handful of bytes and its
        // own timestamp is when it was created. Showing those would describe
        // the link instead of the file the user sees listed.
        let tmp = std::env::temp_dir().join(format!("favnyr-symlink-size-{}", nano()));
        std::fs::create_dir_all(&tmp).unwrap();
        let target = tmp.join("payload.bin");
        let payload = vec![7u8; 4096];
        std::fs::write(&target, &payload).unwrap();
        let link = tmp.join("payload-link.bin");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&target, &link).is_ok();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        #[cfg(not(any(unix, windows)))]
        let made = false;

        // Creating a link is refused without privilege on Windows; asserting
        // only when one exists keeps the test meaningful and non-flaky.
        if made {
            let (entries, _) = list_dir_counted(&tmp, false).unwrap();
            let linked = entries
                .iter()
                .find(|e| e.name == "payload-link.bin")
                .expect("link listed");
            let real = entries
                .iter()
                .find(|e| e.name == "payload.bin")
                .expect("target listed");
            assert!(linked.is_symlink, "the entry is still marked as a link");
            assert_eq!(
                linked.size_bytes,
                Some(payload.len() as u64),
                "a link must report the size of its target"
            );
            assert_eq!(
                linked.mtime_unix, real.mtime_unix,
                "a link must report the date of its target"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn share_probe_marks_shared_folders_only() {
        let tmp = std::env::temp_dir().join(format!("favnyr-share-probe-{}", nano()));
        let shared = tmp.join("folder01");
        let plain = tmp.join("folder02");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        let own_md = |path: &Path| std::fs::symlink_metadata(path).unwrap();

        // A regular listing marks no folder.
        let (entries, _) = list_dir_counted(&tmp, false).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.is_dir && !e.is_share));

        let mut probe = ShareProbe::for_dir(&tmp);
        probe.local = vec![crate::paths::fold_for_storage(&shared)];
        assert!(probe.is_share("folder01", &shared, &own_md(&shared)));
        assert!(!probe.is_share("folder02", &plain, &own_md(&plain)));
        // Windows paths compare without case, as the shell does.
        #[cfg(windows)]
        assert!(probe.is_share("FOLDER01", &tmp.join("FOLDER01"), &own_md(&shared)));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn list_dir_reports_target_executable_bits_including_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = std::env::temp_dir().join(format!("favnyr-executable-{}", nano()));
        std::fs::create_dir_all(&tmp).unwrap();
        let executable = tmp.join("tool");
        let plain = tmp.join("plain");
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        std::fs::write(&plain, b"text\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&executable, tmp.join("tool-link")).unwrap();
        symlink(&plain, tmp.join("plain-link")).unwrap();
        symlink(tmp.join("missing"), tmp.join("broken-link")).unwrap();

        let entries = list_dir(&tmp, false).unwrap();
        let executable_of = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.executable)
                .unwrap()
        };
        assert!(executable_of("tool"));
        assert!(executable_of("tool-link"));
        assert!(!executable_of("plain"));
        assert!(!executable_of("plain-link"));
        assert!(!executable_of("broken-link"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn recursive_max_mtime_respects_depth() {
        use std::time::{Duration, UNIX_EPOCH};
        let tmp = std::env::temp_dir().join(format!("favnyr-rmtime-{}", nano()));
        std::fs::create_dir_all(tmp.join("sub")).unwrap();
        std::fs::write(tmp.join("a.txt"), b"x").unwrap();
        let deep = tmp.join("sub").join("deep.txt");
        std::fs::write(&deep, b"y").unwrap();

        // Explicit FUTURE mtime on the deep file (level 2).
        let future: i64 = 4_000_000_000; // ~2096, > any "current" mtime
        std::fs::File::options()
            .write(true)
            .open(&deep)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(future as u64))
            .unwrap();

        // depth 2 reaches deep.txt; depth 1 (direct children) does not.
        assert_eq!(recursive_max_mtime(&tmp, 2), Some(future));
        let d1 = recursive_max_mtime(&tmp, 1).unwrap();
        assert!(d1 < future, "depth 1 must NOT reach level 2");
        // depth 0 = the folder's own mtime, independent of descendant dates.
        let d0 = recursive_max_mtime(&tmp, 0).unwrap();
        assert!(d0 < future);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn recursive_folder_dates_ignore_directory_changes_and_fall_back_when_empty() {
        use std::time::{Duration, UNIX_EPOCH};
        let root = std::env::temp_dir().join(format!("favnyr-folder-dates-{}", nano()));
        std::fs::create_dir_all(root.join("folder01").join("folder02")).unwrap();
        let direct = root.join("my_file.txt");
        let nested = root.join("folder01").join("my_file.txt");
        for (path, timestamp) in [(&direct, 1_000_000_000), (&nested, 1_100_000_000)] {
            std::fs::write(path, b"data").unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(timestamp))
                .unwrap();
        }
        let own_date = recursive_max_mtime(&root, 0);
        assert!(own_date.unwrap() > 1_100_000_000);
        assert_eq!(
            recursive_folder_stats(&root, 1, 2),
            (Some(1_000_000_000), Some(8))
        );
        assert_eq!(
            recursive_folder_stats(&root, 2, 1),
            (Some(1_100_000_000), Some(4))
        );
        assert_eq!(recursive_folder_stats(&root, 0, 2), (None, Some(8)));
        std::fs::remove_file(&nested).unwrap();
        assert_eq!(recursive_max_mtime(&root, 3), Some(1_000_000_000));
        std::fs::remove_file(&direct).unwrap();
        assert_eq!(recursive_max_mtime(&root, 3), recursive_max_mtime(&root, 0));
        assert_eq!(recursive_folder_stats(&root, 3, 3).1, Some(0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recursive_folder_dates_do_not_follow_links_or_count_link_timestamps() {
        use std::time::{Duration, UNIX_EPOCH};
        let root = std::env::temp_dir().join(format!("favnyr-folder-links-{}", nano()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("my_file.txt");
        std::fs::write(&file, b"data").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        std::os::unix::fs::symlink(&file, root.join("file_link")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("folder_link")).unwrap();
        assert_eq!(
            recursive_folder_stats(&root, 16, 16),
            (Some(1_000_000_000), Some(4))
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recursive_folder_stats_sums_size_by_depth() {
        let tmp = std::env::temp_dir().join(format!("favnyr-fsize-{}", nano()));
        std::fs::create_dir_all(tmp.join("sub").join("deep")).unwrap();
        std::fs::write(tmp.join("a.txt"), [0u8; 10]).unwrap(); // level 1
        std::fs::write(tmp.join("sub").join("b.txt"), [0u8; 20]).unwrap(); // level 2
        std::fs::write(tmp.join("sub").join("deep").join("c.txt"), [0u8; 30]).unwrap(); // level 3

        // Size accumulates by depth; folders themselves add nothing.
        assert_eq!(recursive_folder_stats(&tmp, 0, 1).1, Some(10));
        assert_eq!(recursive_folder_stats(&tmp, 0, 2).1, Some(30));
        assert_eq!(recursive_folder_stats(&tmp, 0, 3).1, Some(60));
        // A depth of 0 disables that metric.
        assert_eq!(recursive_folder_stats(&tmp, 0, 0).1, None);
        assert_eq!(recursive_folder_stats(&tmp, 0, 2).0, None);
        // Unified: one walk returns both, and each half matches its single-metric call.
        let (mtime, size) = recursive_folder_stats(&tmp, 2, 2);
        assert!(mtime.is_some(), "mtime computed");
        assert_eq!(size, Some(30), "size at depth 2");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Benchmark for listing 10,000 entries with a 500 ms target. Creates the
    /// folder on the fly, measures `list_dir + sort`, prints the time, and
    /// checks the target. Ignored by default, since creating the files is slow:
    /// run with `cargo test -p favnyr-core bench_list_10k -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_list_10k() {
        let tmp = std::env::temp_dir().join(format!("favnyr-bench-{}", nano()));
        std::fs::create_dir_all(&tmp).unwrap();
        for i in 0..10_000 {
            std::fs::write(tmp.join(format!("file_{i}.txt")), b"").unwrap();
        }

        let t0 = std::time::Instant::now();
        let mut entries = list_dir(&tmp, false).unwrap();
        let listed = t0.elapsed();
        let t1 = std::time::Instant::now();
        sort(
            &mut entries,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
        );
        let sorted = t1.elapsed();
        let total = t0.elapsed();

        println!(
            "bench_list_10k: {} entries | list_dir={:?} sort={:?} total={:?}",
            entries.len(),
            listed,
            sorted,
            total
        );
        assert_eq!(entries.len(), 10_000);
        assert!(
            total.as_millis() < 500,
            "listing 10k should be < 500ms, measured: {total:?}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn size_buckets_split_at_the_displayed_unit_bounds() {
        const KB: u64 = 1024;
        const MB: u64 = 1024 * KB;
        const GB: u64 = 1024 * MB;
        assert_eq!(size_bucket(0), 0);
        assert_eq!(size_bucket(1), 1);
        assert_eq!(size_bucket(16 * KB - 1), 1);
        assert_eq!(size_bucket(16 * KB), 2);
        assert_eq!(size_bucket(MB - 1), 2);
        assert_eq!(size_bucket(MB), 3);
        assert_eq!(size_bucket(128 * MB - 1), 3);
        assert_eq!(size_bucket(128 * MB), 4);
        assert_eq!(size_bucket(GB - 1), 4);
        assert_eq!(size_bucket(GB), 5);
        assert_eq!(size_bucket(4 * GB - 1), 5);
        assert_eq!(size_bucket(4 * GB), 6);
        assert_eq!(size_bucket(u64::MAX), SIZE_BUCKETS - 1);
    }

    #[test]
    fn date_buckets_follow_the_local_civil_day() {
        // 2024-06-15 12:00 UTC.
        const NOW: i64 = 1_718_452_800;
        const DAY: i64 = 86_400;
        assert_eq!(date_bucket(NOW - 3600, NOW, 0), 0);
        assert_eq!(date_bucket(NOW + 3600, NOW, 0), 0);
        assert_eq!(date_bucket(NOW - DAY, NOW, 0), 1);
        assert_eq!(date_bucket(NOW - 6 * DAY, NOW, 0), 2);
        assert_eq!(date_bucket(NOW - 7 * DAY, NOW, 0), 3);
        assert_eq!(date_bucket(NOW - 29 * DAY, NOW, 0), 3);
        // Thirty days back lands in May of the same year.
        assert_eq!(date_bucket(NOW - 30 * DAY, NOW, 0), 4);
        // 2023-12-31 12:00 UTC.
        assert_eq!(date_bucket(1_704_024_000, NOW, 0), 5);
        // 2022-06-15 12:00 UTC.
        assert_eq!(date_bucket(1_655_294_400, NOW, 0), 6);
        assert_eq!(date_bucket(1_655_294_400, NOW, 0), DATE_BUCKETS - 1);
        // 23:30 UTC the day before: yesterday in UTC, today one hour east.
        let late = NOW - 12 * 3600 - 30 * 60;
        assert_eq!(date_bucket(late, NOW, 0), 1);
        assert_eq!(date_bucket(late, NOW, 3600), 0);
    }

    #[test]
    fn stepping_through_the_criteria_visits_each_once_and_returns_flat() {
        let mut current = None;
        let mut visited = Vec::new();
        for _ in 0..GroupBy::ALL.len() {
            current = GroupBy::after(current);
            visited.push(current.expect("a criterion follows"));
        }
        assert_eq!(visited, GroupBy::ALL);
        assert_eq!(GroupBy::after(current), None);
        assert_eq!(GroupBy::after(None), Some(GroupBy::Name));
    }

    #[test]
    fn name_initials_keep_every_script_and_separate_digits_and_symbols() {
        assert_eq!(initial_of("alpha"), Initial::Letter('A'));
        assert_eq!(initial_of("Bravo"), Initial::Letter('B'));
        assert_eq!(initial_of("1file"), Initial::Digits);
        assert_eq!(initial_of("_draft"), Initial::Other);
        assert_eq!(initial_of(".config"), Initial::Other);
        // An accent and a script of its own both yield their own capital.
        assert_eq!(initial_of("été"), Initial::Letter('É'));
        assert_eq!(initial_of("яблоко"), Initial::Letter('Я'));
        assert_eq!(initial_of(""), Initial::Other);
        assert!(Initial::Digits < Initial::Letter('A'));
        assert!(Initial::Letter('Z') < Initial::Other);
    }

    #[test]
    fn group_settings_default_is_flat_and_keeps_folders_apart() {
        let settings = GroupSettings::default();
        assert!(settings.is_default());
        assert_eq!(settings.by, None);
        assert!(settings.folders_apart);
        assert!(!settings.single_open);
        assert!(
            !GroupSettings {
                by: Some(GroupBy::Size),
                ..settings
            }
            .is_default()
        );
        for by in [
            GroupBy::Name,
            GroupBy::Kind,
            GroupBy::Extension,
            GroupBy::Size,
            GroupBy::Modified,
            GroupBy::Created,
        ] {
            assert_eq!(GroupBy::from_code(by.code()), Some(by));
        }
        assert_eq!(GroupBy::from_code("age"), None);
    }

    #[test]
    fn sections_gather_entries_without_disturbing_the_order_inside_them() {
        const MB: u64 = 1024 * 1024;
        let mut v = vec![
            sized_entry("delta.bin", 5 * MB),
            sized_entry("alpha.bin", 0),
            sized_entry("charlie.bin", 2 * MB),
            sized_entry("bravo.bin", 10),
            make_entry("folder01", true),
        ];
        let settings = GroupSettings {
            by: Some(GroupBy::Size),
            folders_apart: false,
            ..Default::default()
        };
        sort(
            &mut v,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
        );
        group_sections(
            &mut v,
            &settings,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
            0,
            0,
        );
        // Tranches in order, names in sort order inside each, and the folder
        // without a size last.
        assert_eq!(
            names(&v),
            [
                "alpha.bin",
                "bravo.bin",
                "charlie.bin",
                "delta.bin",
                "folder01"
            ]
        );
        // Kept apart, folders lead under folders-first and trail under
        // files-first.
        let apart = GroupSettings {
            folders_apart: true,
            ..settings
        };
        group_sections(
            &mut v,
            &apart,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FoldersFirst,
            0,
            0,
        );
        assert_eq!(v[0].name, "folder01");
        group_sections(
            &mut v,
            &apart,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::FilesFirst,
            0,
            0,
        );
        assert_eq!(v[4].name, "folder01");
    }

    #[test]
    fn sections_follow_the_sort_direction_only_when_it_reads_the_same_field() {
        const MB: u64 = 1024 * 1024;
        let mut v = vec![
            sized_entry("a.bin", 0),
            sized_entry("b.bin", 2 * MB),
            sized_entry("c.bin", 10),
        ];
        let settings = GroupSettings {
            by: Some(GroupBy::Size),
            ..Default::default()
        };
        // Sorting by size descending reverses the tranches too.
        sort(&mut v, SortColumn::Size, SortOrder::Desc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &settings,
            SortColumn::Size,
            SortOrder::Desc,
            GroupMode::Mixed,
            0,
            0,
        );
        assert_eq!(names(&v), ["b.bin", "c.bin", "a.bin"]);
        // Sorting by name descending reverses names, never the tranches.
        sort(&mut v, SortColumn::Name, SortOrder::Desc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &settings,
            SortColumn::Name,
            SortOrder::Desc,
            GroupMode::Mixed,
            0,
            0,
        );
        assert_eq!(names(&v), ["a.bin", "c.bin", "b.bin"]);
    }

    #[test]
    fn extension_sections_list_missing_last_and_always_keep_folders_apart() {
        let mut v = vec![
            make_entry("notes", false),
            make_entry("photo.PNG", false),
            make_entry("archive.tar.gz", false),
            make_entry("my.folder", true),
        ];
        let settings = GroupSettings {
            by: Some(GroupBy::Extension),
            folders_apart: false,
            ..Default::default()
        };
        sort(&mut v, SortColumn::Name, SortOrder::Asc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &settings,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::Mixed,
            0,
            0,
        );
        assert_eq!(
            names(&v),
            ["my.folder", "archive.tar.gz", "photo.PNG", "notes"]
        );
        assert_eq!(
            section_key(&v[0], &settings, 0, 0),
            Some(SectionKey::Folders)
        );
        assert_eq!(
            section_key(&v[1], &settings, 0, 0),
            Some(SectionKey::Extension(ExtensionKey::Named("gz".into())))
        );
        assert_eq!(
            section_key(&v[3], &settings, 0, 0),
            Some(SectionKey::Extension(ExtensionKey::Missing))
        );
    }

    #[test]
    fn kind_sections_rank_recognised_kinds_before_plain_files() {
        let mut v = vec![
            make_entry("readme.txt", false),
            make_entry("clip.mp4", false),
            make_entry("data.bin", false),
            make_entry("folder01", true),
        ];
        for entry in &mut v {
            entry.kind = classify_kind(Some(&ops::ext_of(&entry.name)), entry.is_dir);
        }
        let settings = GroupSettings {
            by: Some(GroupBy::Kind),
            folders_apart: false,
            ..Default::default()
        };
        sort(&mut v, SortColumn::Name, SortOrder::Asc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &settings,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::Mixed,
            0,
            0,
        );
        assert_eq!(
            names(&v),
            ["folder01", "readme.txt", "clip.mp4", "data.bin"]
        );
        for rank in 0..9 {
            assert_eq!(kind_rank(kind_from_rank(rank)), rank);
        }
    }

    #[test]
    fn date_sections_put_undated_entries_last_and_share_the_age_field() {
        const NOW: i64 = 1_718_452_800;
        let mut v = vec![
            Entry {
                mtime_unix: Some(NOW - 40 * 86_400),
                ..make_entry("old.txt", false)
            },
            Entry {
                mtime_unix: None,
                ..make_entry("undated.txt", false)
            },
            Entry {
                mtime_unix: Some(NOW - 60),
                ..make_entry("fresh.txt", false)
            },
        ];
        let settings = GroupSettings {
            by: Some(GroupBy::Modified),
            ..Default::default()
        };
        sort(&mut v, SortColumn::Name, SortOrder::Asc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &settings,
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::Mixed,
            NOW,
            0,
        );
        assert_eq!(names(&v), ["fresh.txt", "old.txt", "undated.txt"]);
        // Sorting by age reads the modification date, so it reverses the
        // tranches; the undated entry stays last either way.
        sort(&mut v, SortColumn::Age, SortOrder::Desc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &settings,
            SortColumn::Age,
            SortOrder::Desc,
            GroupMode::Mixed,
            NOW,
            0,
        );
        assert_eq!(names(&v), ["old.txt", "fresh.txt", "undated.txt"]);
    }

    #[test]
    fn a_flat_setting_leaves_the_order_untouched() {
        let mut v = vec![sized_entry("b.bin", 5), sized_entry("a.bin", 1)];
        sort(&mut v, SortColumn::Name, SortOrder::Asc, GroupMode::Mixed);
        group_sections(
            &mut v,
            &GroupSettings::default(),
            SortColumn::Name,
            SortOrder::Asc,
            GroupMode::Mixed,
            0,
            0,
        );
        assert_eq!(names(&v), ["a.bin", "b.bin"]);
        assert_eq!(section_key(&v[0], &GroupSettings::default(), 0, 0), None);
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.as_str()).collect()
    }

    fn make_entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.into(),
            path: PathBuf::from(name),
            size_bytes: if is_dir { None } else { Some(0) },
            mtime_unix: None,
            created_unix: None,
            is_dir,
            kind: if is_dir {
                FileKind::Folder
            } else {
                FileKind::File
            },
            hidden: false,
            is_symlink: false,
            content_remote: false,
            is_share: false,
            executable: false,
        }
    }

    fn sized_entry(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            path: PathBuf::from(name),
            size_bytes: Some(size),
            mtime_unix: None,
            created_unix: None,
            is_dir: false,
            kind: FileKind::File,
            hidden: false,
            is_symlink: false,
            content_remote: false,
            is_share: false,
            executable: false,
        }
    }

    fn nano() -> u64 {
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    }

    #[test]
    fn subfolder_listing_keeps_folders_only_in_natural_order() {
        let base = std::env::temp_dir().join(format!("favnyr-subfolders-{}", nano()));
        for folder in ["folder10", "folder2/sub01", "Folder1", ".hidden01"] {
            std::fs::create_dir_all(base.join(folder)).unwrap();
        }
        std::fs::write(base.join("my_file.txt"), b"x").unwrap();
        std::fs::write(base.join("Folder1/my_file.txt"), b"x").unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let hidden = std::process::Command::new("attrib")
                .arg("+H")
                .arg(base.join(".hidden01"))
                .creation_flags(0x0800_0000)
                .status()
                .unwrap();
            assert!(hidden.success());
        }
        let shown: Vec<String> = list_subfolders(&base, false)
            .unwrap()
            .into_iter()
            .map(|child| child.name)
            .collect();
        assert_eq!(shown, ["Folder1", "folder2", "folder10"]);
        let all: Vec<String> = list_subfolders(&base, true)
            .unwrap()
            .into_iter()
            .map(|child| child.name)
            .collect();
        assert_eq!(all, [".hidden01", "Folder1", "folder2", "folder10"]);
        let children = list_subfolders(&base, false).unwrap();
        assert_eq!(children[0].path, base.join("Folder1"));
        // Only the folder with a folder of its own can unfold: a folder of
        // files alone and an empty one are leaves.
        let unfoldable: Vec<Option<bool>> =
            children.iter().map(|child| child.has_subfolders).collect();
        assert_eq!(unfoldable, [Some(false), Some(true), Some(false)]);
        assert!(has_subfolders(&base, false).unwrap());
        assert!(!has_subfolders(&base.join("Folder1"), false).unwrap());
        assert!(list_subfolders(&base.join("missing"), false).is_err());
        assert!(has_subfolders(&base.join("missing"), false).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
