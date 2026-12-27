// SPDX-License-Identifier: Apache-2.0
//! The image locks of QEMU (block/file-posix.c), so that either sees the other
//!
//! A read lock on byte 100 + n says that we do n, one on byte 200 + n that
//! nobody else may.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

const DOES: i64 = 100;
const FORBIDS: i64 = 200;

const CONSISTENT_READ: i64 = 0;
const WRITE: i64 = 1;
const RESIZE: i64 = 3;

fn flock(kind: i32, byte: i64) -> libc::flock {
    // SAFETY: plain data, for which zeroes are valid
    let mut l: libc::flock = unsafe { std::mem::zeroed() };
    l.l_type = kind as _;
    l.l_whence = libc::SEEK_SET as _;
    l.l_start = byte;
    l.l_len = 1;
    l
}

fn fcntl(file: &File, cmd: i32, l: &mut libc::flock) -> io::Result<()> {
    // SAFETY: the descriptor is open and l is a valid flock
    match unsafe { libc::fcntl(file.as_raw_fd(), cmd, l as *mut libc::flock) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

pub fn lock_image(file: &File, readonly: bool) -> io::Result<()> {
    let does: &[i64] = if readonly {
        &[CONSISTENT_READ]
    } else {
        &[CONSISTENT_READ, WRITE, RESIZE]
    };
    let forbids: &[i64] = &[WRITE, RESIZE];

    let ours = does
        .iter()
        .map(|n| DOES + n)
        .chain(forbids.iter().map(|n| FORBIDS + n));
    for byte in ours {
        fcntl(file, libc::F_OFD_SETLK, &mut flock(libc::F_RDLCK, byte))?;
    }
    let theirs = does
        .iter()
        .map(|n| FORBIDS + n)
        .chain(forbids.iter().map(|n| DOES + n));
    for byte in theirs {
        let mut l = flock(libc::F_WRLCK, byte);
        fcntl(file, libc::F_OFD_GETLK, &mut l)?;
        if l.l_type != libc::F_UNLCK as libc::c_short {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the image is in use by another program",
            ));
        }
    }
    Ok(())
}
