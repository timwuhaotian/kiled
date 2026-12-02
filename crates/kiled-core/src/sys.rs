//! The crate's only unsafe code: Darwin calls the standard library doesn't offer, for
//! ending a language server and everything it started (DESIGN.md §6.3), and for a saved
//! file to keep its ACL and extended attributes (§4.4), and for renaming without replacing
//! what is already there.

use std::{
    ffi::CString,
    fs::File,
    io,
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::Path,
};

/// Sends `signal` to every process in the group led by `leader`.
pub(crate) fn kill_group(leader: u32, signal: i32) -> io::Result<()> {
    let group = libc::pid_t::try_from(leader).map_err(io::Error::other)?;
    // SAFETY: killpg takes two integers and touches no memory of ours.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let result = unsafe { libc::killpg(group, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether child `pid` has exited, without reaping it: until it is reaped its pid, and so
/// its process group id, can't be given to another process.
pub(crate) fn exited(pid: u32) -> bool {
    let id: libc::id_t = pid;
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: `info` is a valid, zeroed siginfo_t for waitid to fill in; WNOWAIT leaves the
    // child unreaped, WNOHANG makes the call return at once.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        // ECHILD: no such child, so nothing is left to wait for.
        return true;
    }
    // SAFETY: zeroed and then possibly filled in by waitid; every field is plain data.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let info = unsafe { info.assume_init() };
    info.si_pid != 0
}

/// Gives `to` the extended attributes of `from`, leaving its contents, mode and times alone.
pub(crate) fn copy_attributes(from: &File, to: &File) -> io::Result<()> {
    copy_metadata(from, to, libc::COPYFILE_XATTR)
}

/// Gives `to` the ACL of `from`.
pub(crate) fn copy_acl(from: &File, to: &File) -> io::Result<()> {
    copy_metadata(from, to, libc::COPYFILE_ACL)
}

fn copy_metadata(from: &File, to: &File, what: libc::copyfile_flags_t) -> io::Result<()> {
    // SAFETY: both descriptors stay open while borrowed here, and a null state asks
    // fcopyfile to keep none of its own.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let result =
        unsafe { libc::fcopyfile(from.as_raw_fd(), to.as_raw_fd(), std::ptr::null_mut(), what) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Renames `from` to `to` only if nothing is at `to`: `AlreadyExists` otherwise, checked
/// and done in one step so that nothing arriving in between is replaced. Volumes that
/// can't do this answer `ENOTSUP`.
pub(crate) fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated strings that outlive the call, which only reads them.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Clears `O_NONBLOCK` on `file`, which was opened with it only so that opening a pipe
/// swapped in for a regular file couldn't hang: reads of the regular file then wait for
/// their data, as on a network volume that would otherwise answer `EAGAIN`.
pub(crate) fn set_blocking(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: fcntl with F_GETFL takes a descriptor that stays open while `file` is
    // borrowed, and touches no memory of ours.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK == 0 {
        return Ok(());
    }
    // SAFETY: as above; F_SETFL takes the flags as a plain integer.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether `file` has `O_NONBLOCK` set, for tests of [`set_blocking`].
#[cfg(test)]
pub(crate) fn is_nonblocking(file: &File) -> io::Result<bool> {
    // SAFETY: as in `set_blocking`.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(flags & libc::O_NONBLOCK != 0)
    }
}

/// Makes a named pipe at `path`, for tests of what isn't a file.
#[cfg(test)]
pub(crate) fn mkfifo(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: a NUL-terminated string that outlives the call, which only reads it.
    #[expect(unsafe_code, reason = "Darwin FFI")]
    let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
