//! Writing a file of a cache that several processes share.
//!
//! capdag keeps a cache on disk that every capdag process on a machine reads
//! and writes at once: the fabric definition cache ([`crate::fabric::cache`]).
//! It replaces an entry whole: it is written to a temporary file in the
//! folder it belongs in and renamed over the entry in one step, so a reader
//! opening the entry finds the old entry or the new one, never part of one
//! and never none. A temporary file is named `.<entry>.<pid>-<n>.tmp`; an
//! entry is read by its own name, so one a killed writer left behind is never
//! read as an entry.
//!
//! How the rename is one step differs by platform:
//!
//! - **Unix**: `rename(2)` swaps the name from the old file to the new one
//!   atomically, whatever else has the old file open.
//! - **Windows**: the temporary file is renamed over the entry with POSIX
//!   semantics (`SetFileInformationByHandle` with `FileRenameInfoEx` and
//!   `FILE_RENAME_FLAG_POSIX_SEMANTICS | FILE_RENAME_FLAG_REPLACE_IF_EXISTS`):
//!   the name passes from the old file to the new one in one step, and a
//!   reader that has the old file open goes on reading it. The ordinary
//!   replacing rename (`MoveFileExW`, what `std::fs::rename` asks first) is
//!   not one step: it deletes the old file and then renames, so a reader
//!   opening the entry meanwhile is refused with "Access is denied" (the old
//!   file pending deletion) or finds no entry at all. A file system that has
//!   no POSIX rename (FAT, some network shares) is refused with an error
//!   naming the file. A reader opens an entry sharing it for deletion
//!   (`FILE_SHARE_DELETE`, Rust's default), so it never holds up a writer;
//!   a reader that does not share it (a program other than capdag reading
//!   the cache) makes the rename be refused while it holds the entry, and the
//!   writer asks again for a short bound before reporting the refusal.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Why a cache file could not be put in place; the message names the file.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct CacheWriteError(String);

/// Tells apart the temporary files one process writes at once.
static TEMPORARY_FILES: AtomicU64 = AtomicU64::new(0);

/// Put `bytes` at `path` whole: written to a temporary file beside it, then
/// renamed over it. A reader opening `path` meanwhile reads what was there
/// before, or `bytes`, never part of them. The folder is made when missing.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), CacheWriteError> {
    let folder = path.parent().ok_or_else(|| {
        CacheWriteError(format!("the cache file {} has no folder", path.display()))
    })?;
    fs::create_dir_all(folder).map_err(|e| {
        CacheWriteError(format!(
            "failed to create the cache folder {}: {e}",
            folder.display()
        ))
    })?;
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        CacheWriteError(format!("the cache file {} has no name", path.display()))
    })?;
    let temporary = folder.join(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        TEMPORARY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::File::create(&temporary).and_then(|mut file| file.write_all(bytes));
    if let Err(e) = written {
        let _ = fs::remove_file(&temporary);
        return Err(CacheWriteError(format!(
            "failed to write the cache file {}: {e}",
            temporary.display()
        )));
    }
    if let Err(e) = rename_over(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(CacheWriteError(format!(
            "failed to put the cache file {} in place: {e}",
            path.display()
        )));
    }
    Ok(())
}

/// How many times a refused rename is asked again, and how long apart: half
/// a second in all, far longer than any reader holds an entry.
const RENAME_ATTEMPTS: u32 = 50;
const RENAME_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

/// Rename `from` over `to`, replacing it in one step ([`replace`]).
///
/// On Windows the rename is refused while a program that does not share the
/// entry for deletion has it open; it is asked again for a short bound, after
/// which the refusal is reported as it stands.
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempts = 0;
    loop {
        match replace(from, to) {
            Err(e) if held_by_another(&e) && attempts < RENAME_ATTEMPTS => {
                attempts += 1;
                std::thread::sleep(RENAME_PAUSE);
            }
            other => return other,
        }
    }
}

/// Rename `from` over `to` in one step: `rename(2)`.
#[cfg(not(windows))]
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

/// Whether a refused rename is another program holding the entry: never on
/// Unix, where nothing that has a file open holds up its replacement.
#[cfg(not(windows))]
fn held_by_another(_error: &std::io::Error) -> bool {
    false
}

/// Rename `from` over `to` in one step: a rename with POSIX semantics on a
/// handle to `from`, which passes the name `to` from the file it names to
/// `from` at once, while other handles to the replaced file go on reading it.
#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
    use windows_sys::Win32::Storage::FileSystem::{
        FileRenameInfoEx, SetFileInformationByHandle, DELETE, FILE_RENAME_INFO, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // winbase.h's FILE_RENAME_FLAG_REPLACE_IF_EXISTS and
    // FILE_RENAME_FLAG_POSIX_SEMANTICS (Windows 10 1709 and later).
    const REPLACE_IF_EXISTS: u32 = 0x1;
    const POSIX_SEMANTICS: u32 = 0x2;

    let source = fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(from)?;
    let target: Vec<u16> = std::path::absolute(to)?.as_os_str().encode_wide().collect();
    let name_bytes = target.len() * std::mem::size_of::<u16>();
    let name_at = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    // The name is followed by a terminating NUL the buffer's zeroes give.
    let size = name_at + name_bytes + std::mem::size_of::<u16>();
    // u64s keep the buffer aligned for FILE_RENAME_INFO's handle field.
    let mut buffer = vec![0u64; size.div_ceil(std::mem::size_of::<u64>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let length = u32::try_from(name_bytes).map_err(|_| {
        std::io::Error::other(format!("the cache file name {} is too long", to.display()))
    })?;
    // SAFETY: `buffer` is zeroed, aligned for FILE_RENAME_INFO, and holds
    // `size` bytes: the struct up to its name, the name, and its NUL.
    unsafe {
        (*info).Anonymous.Flags = REPLACE_IF_EXISTS | POSIX_SEMANTICS;
        (*info).FileNameLength = length;
        std::ptr::copy_nonoverlapping(
            target.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            target.len(),
        );
    }
    let size = u32::try_from(size).expect("the rename's buffer is sized by a u32 name length");
    // SAFETY: `source` is an open handle with DELETE access, and `info`
    // points at `size` bytes holding a FILE_RENAME_INFO.
    let renamed = unsafe {
        SetFileInformationByHandle(
            source.as_raw_handle(),
            FileRenameInfoEx,
            info.cast::<std::ffi::c_void>().cast_const(),
            size,
        )
    };
    if renamed != 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == ERROR_INVALID_PARAMETER as i32 || code == ERROR_NOT_SUPPORTED as i32 => {
            Err(std::io::Error::other(format!(
                "the file system holding {} cannot replace a file in one step (it has no POSIX \
                 rename): keep the capdag cache on NTFS ({error})",
                to.display()
            )))
        }
        _ => Err(error),
    }
}

/// Whether a refused rename is another program holding the entry open
/// without sharing it for deletion: "Access is denied" or a sharing
/// violation.
#[cfg(windows)]
fn held_by_another(error: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    matches!(error.raw_os_error(), Some(code)
        if code == ERROR_ACCESS_DENIED as i32 || code == ERROR_SHARING_VIOLATION as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    // TEST8527: a file is replaced while a reader has it open, as a cache
    // entry is opened to be read: the replacement goes through, the reader
    // goes on reading the file it opened, whole, the next open of the name
    // reads the replacement, and no temporary file is left behind.
    #[test]
    fn test8527_a_file_a_reader_has_open_is_replaced_and_the_reader_keeps_the_old_one() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("3.json");
        write_atomically(&path, b"the entry before").expect("the entry is written");
        let mut held = fs::File::open(&path).expect("the entry is opened");

        write_atomically(&path, b"the entry after").expect("the entry is replaced while a reader has it open");

        let mut before = String::new();
        held.read_to_string(&mut before).expect("the open entry is read");
        assert_eq!(before, "the entry before", "the reader reads the file it opened");
        assert_eq!(fs::read_to_string(&path).unwrap(), "the entry after", "the name opens the replacement");
        drop(held);
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["3.json".to_string()], "no temporary file is left behind");
    }
}
