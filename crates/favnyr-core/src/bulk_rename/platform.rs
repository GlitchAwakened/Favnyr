use std::io;
use std::path::Path;
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    pub directory: bool,
    link: bool,
    size: u64,
    modified: Option<SystemTime>,
    object: (u64, u64),
}

pub(super) fn identity(path: &Path) -> io::Result<Identity> {
    let metadata = std::fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let object = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let object = windows_identity(path)?;
    #[cfg(not(any(unix, windows)))]
    let object = (0, 0);
    Ok(Identity {
        directory: metadata.is_dir(),
        link: metadata.is_symlink(),
        size: if metadata.is_dir() { 0 } else { metadata.len() },
        modified: if metadata.is_dir() {
            None
        } else {
            metadata.modified().ok()
        },
        // A rename can inherit a previously cached creation time on NTFS.
        // Volume and file identifiers track ownership independently of that date.
        object,
    })
}

#[cfg(windows)]
fn windows_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        attributes: u32,
        creation: [u32; 2],
        access: [u32; 2],
        write: [u32; 2],
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut Info) -> i32;
    }
    // Query the entry itself, including directories and links, without content access.
    let file = std::fs::OpenOptions::new()
        .access_mode(0x80)
        .share_mode(7)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)?;
    let mut info = Info::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.volume),
        (u64::from(info.index_high) << 32) | u64::from(info.index_low),
    ))
}

/// The existence check and rename are one OS operation; never fall back to overwrite.
#[cfg(windows)]
pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let mut text: Vec<u16> = path.as_os_str().encode_wide().collect();
        if text.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        text.push(0);
        Ok(text)
    };
    let from = wide(from)?;
    let to = wide(to)?;
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Errno values a filesystem answers when it implements no rename flag at
/// all, rather than refusing this particular rename: invalid argument, no
/// such system call, operation not supported. The kernel hands the flags down
/// to the filesystem, and a FUSE one whose server has no `rename2`, which is
/// every volume served by ntfs-3g, rejects the call outright.
#[cfg(target_os = "linux")]
const RENAME_FLAGS_UNSUPPORTED: [i32; 3] = [22, 38, 95];

/// The existence check and the rename are one OS operation wherever the
/// filesystem can do it, so a staged name never lands on an existing entry.
#[cfg(target_os = "linux")]
pub(super) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn renameat2(
            old_dir: i32,
            old: *const std::ffi::c_char,
            new_dir: i32,
            new: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let raw_from = std::ffi::CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    let raw_to = std::ffi::CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    // AT_FDCWD and RENAME_NOREPLACE.
    if unsafe { renameat2(-100, raw_from.as_ptr(), -100, raw_to.as_ptr(), 1) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !error
        .raw_os_error()
        .is_some_and(|code| RENAME_FLAGS_UNSUPPORTED.contains(&code))
    {
        return Err(error);
    }
    tracing::debug!(
        error = %error,
        "no atomic no-replace rename on this filesystem, checking the target first"
    );
    rename_checking_first(from, to)
}

/// Rename for a filesystem that rejects the atomic no-replace flag: ask, then
/// rename. Refusing to rename there at all would be worse, since a single
/// rename works on such a volume and a batch has to as well. Only an entry
/// appearing between the two steps escapes the check, and the name is either
/// a staging one this process has just made up or a target the plan validated
/// a moment ago.
#[cfg(target_os = "linux")]
pub(super) fn rename_checking_first(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        // A link is an entry of its own, broken target or not: following it
        // would replace whatever it happens to point at.
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Err(_) => std::fs::rename(from, to),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub(super) fn rename(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
