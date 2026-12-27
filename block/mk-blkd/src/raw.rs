// SPDX-License-Identifier: Apache-2.0
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt};

use crate::disk::{read_only, write_zero_data, Disk};

const BLKDISCARD: libc::c_ulong = 0x1277;
const BLKZEROOUT: libc::c_ulong = 0x127f;

pub struct RawDisk {
    file: File,
    size: u64,
    readonly: bool,
    block_device: bool,
}

impl RawDisk {
    pub fn new(mut file: File, readonly: bool) -> io::Result<RawDisk> {
        let size = file.seek(SeekFrom::End(0))? / 512 * 512;
        let block_device = file.metadata()?.file_type().is_block_device();
        Ok(RawDisk {
            file,
            size,
            readonly,
            block_device,
        })
    }

    fn check(&self, offset: u64, len: u64) -> io::Result<()> {
        match offset.checked_add(len) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beyond the end of the image",
            )),
        }
    }

    fn check_write(&self, offset: u64, len: u64) -> io::Result<()> {
        if self.readonly {
            return Err(read_only());
        }
        self.check(offset, len)
    }

    fn fallocate(&self, mode: i32, offset: u64, len: u64) -> io::Result<()> {
        let mode = mode | libc::FALLOC_FL_KEEP_SIZE;
        // SAFETY: the descriptor is open
        match unsafe { libc::fallocate(self.file.as_raw_fd(), mode, offset as i64, len as i64) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    fn block_ioctl(&self, cmd: libc::c_ulong, offset: u64, len: u64) -> io::Result<()> {
        if !self.block_device {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        let range = [offset, len];
        // SAFETY: both ioctls read two 64-bit numbers
        match unsafe { libc::ioctl(self.file.as_raw_fd(), cmd as _, range.as_ptr()) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

fn unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::ENODEV)
    )
}

impl Disk for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.check(offset, buf.len() as u64)?;
        self.file.read_exact_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.check_write(offset, buf.len() as u64)?;
        self.file.write_all_at(buf, offset)
    }

    fn write_zeroes(&self, offset: u64, len: u64, may_unmap: bool) -> io::Result<()> {
        self.check_write(offset, len)?;
        if len == 0 {
            return Ok(());
        }
        let mode = if may_unmap {
            libc::FALLOC_FL_PUNCH_HOLE
        } else {
            libc::FALLOC_FL_ZERO_RANGE
        };
        match self
            .fallocate(mode, offset, len)
            .or_else(|_| self.block_ioctl(BLKZEROOUT, offset, len))
        {
            Err(e) if unsupported(&e) => write_zero_data(self, offset, len),
            done => done,
        }
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.check_write(offset, len)?;
        if len == 0 {
            return Ok(());
        }
        let punch = self.fallocate(libc::FALLOC_FL_PUNCH_HOLE, offset, len);
        let _ = punch.or_else(|_| self.block_ioctl(BLKDISCARD, offset, len));
        Ok(())
    }

    fn can_discard(&self) -> bool {
        !self.readonly
    }

    fn flush(&self) -> io::Result<()> {
        self.file.sync_data()
    }
}
