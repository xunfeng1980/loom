//! Shared pinned-file helpers for typed Indexed scans.
use crate::ffi::LoomSidecarError::{self as Error, *};
use std::{
    fs::{File, Metadata},
    panic::{catch_unwind, AssertUnwindSafe},
};

type Result<T> = std::result::Result<T, Error>;

pub(crate) fn status(f: impl FnOnce() -> Result<()>) -> i32 {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or(Err(Panicked))
        .err()
        .unwrap_or(Success)
        .code()
}

/// Detect in-place writes, including between PREPARE and EXECUTE. Renames
/// cannot redirect reads to another inode because the descriptor is held.
pub(crate) fn check_snapshot(file: &File, snapshot: &Metadata) -> Result<()> {
    let now = file.metadata().map_err(|_| IoError)?;
    if now.len() != snapshot.len()
        || now.modified().map_err(|_| IoError)? != snapshot.modified().map_err(|_| IoError)?
    {
        return Err(VerificationFailed);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (now.ctime(), now.ctime_nsec()) != (snapshot.ctime(), snapshot.ctime_nsec()) {
            return Err(VerificationFailed);
        }
    }
    Ok(())
}

pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset).map_err(|_| IoError)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = file
                .seek_read(&mut buf[done..], offset + done as u64)
                .map_err(|_| IoError)?;
            if n == 0 {
                return Err(IoError);
            }
            done += n;
        }
    }
    Ok(())
}
