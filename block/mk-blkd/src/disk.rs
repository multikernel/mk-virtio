// SPDX-License-Identifier: Apache-2.0
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::str::FromStr;

use crate::{lock, qcow2::Qcow2Disk, raw::RawDisk};

/// Never guessed from the contents, which belong to the guest
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Raw,
    Qcow2,
}

impl FromStr for Format {
    type Err = String;

    fn from_str(s: &str) -> Result<Format, String> {
        match s {
            "raw" => Ok(Format::Raw),
            "qcow2" => Ok(Format::Qcow2),
            _ => Err(format!("unknown image format '{s}', use raw or qcow2")),
        }
    }
}

pub trait Disk: Send + Sync {
    /// In bytes, whole sectors
    fn size(&self) -> u64;
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    fn write_zeroes(&self, offset: u64, len: u64, may_unmap: bool) -> io::Result<()>;
    /// Advice, so doing nothing is a success
    fn discard(&self, offset: u64, len: u64) -> io::Result<()>;
    fn can_discard(&self) -> bool;
    /// What was written before is on stable storage when this returns
    fn flush(&self) -> io::Result<()>;
}

pub(crate) fn context(what: impl Display, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{what}: {err}"))
}

pub(crate) fn read_only() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "the image is read-only")
}

/// For storage that knows no better way
pub(crate) fn write_zero_data(disk: &dyn Disk, mut offset: u64, mut len: u64) -> io::Result<()> {
    static ZEROES: [u8; 65536] = [0; 65536];

    while len > 0 {
        let n = len.min(ZEROES.len() as u64);
        disk.write_at(&ZEROES[..n as usize], offset)?;
        offset += n;
        len -= n;
    }
    Ok(())
}

/// Open an image and lock it for as long as it is open
pub fn open(path: &Path, format: Format, readonly: bool) -> io::Result<Box<dyn Disk>> {
    let file = OpenOptions::new().read(true).write(!readonly).open(path);
    file.and_then(|f| open_file(f, format, readonly))
        .map_err(|e| context(path.display(), e))
}

/// The same for one that is open already
pub fn open_file(file: File, format: Format, readonly: bool) -> io::Result<Box<dyn Disk>> {
    // SAFETY: the descriptor is open
    let mode = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE;
    let wanted = [libc::O_RDWR, libc::O_RDONLY];
    if !wanted[..1 + usize::from(readonly)].contains(&mode) {
        return Err(read_only_file(readonly));
    }
    lock::lock_image(&file, readonly)?;
    Ok(match format {
        Format::Raw => Box::new(RawDisk::new(file, readonly)?),
        Format::Qcow2 => Box::new(Qcow2Disk::new(file, readonly)?),
    })
}

fn read_only_file(readonly: bool) -> io::Error {
    let what = match readonly {
        true => "not open for reading",
        false => "not open for reading and writing",
    };
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}
