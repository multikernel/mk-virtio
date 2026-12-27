// SPDX-License-Identifier: Apache-2.0
//! The kernel's VDUSE interface, version 2: what linux/vduse.h declares

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

use crate::protocol::MAX_CONFIG;
use crate::queue::Layout;

pub(crate) const MESSAGE_SIZE: usize = 152;

#[repr(C)]
struct WithConfig<T> {
    head: T,
    config: [u8; MAX_CONFIG],
}

impl<T> WithConfig<T> {
    fn new(head: T, config: &[u8]) -> WithConfig<T> {
        let mut data = [0; MAX_CONFIG];
        data[..config.len()].copy_from_slice(config);
        WithConfig { head, config: data }
    }
}

#[repr(C)]
#[derive(Default)]
struct IotlbEntry {
    offset: u64,
    start: u64,
    last: u64,
    perm: u8,
}

#[repr(C)]
struct ConfigData {
    offset: u32,
    length: u32,
}

#[repr(C)]
#[derive(Default)]
struct VqInfo {
    index: u32,
    num: u32,
    desc_addr: u64,
    driver_addr: u64,
    device_addr: u64,
    state: [u16; 4],
    ready: u8,
}

#[repr(C)]
struct VqEventfd {
    index: u32,
    fd: i32,
}

mod ioctl {
    use super::*;
    nix::ioctl_readwrite!(iotlb_get_fd, 0x81, 0x10, IotlbEntry);
    nix::ioctl_read!(dev_get_features, 0x81, 0x11, u64);
    nix::ioctl_write_ptr!(dev_set_config, 0x81, 0x12, ConfigData);
    nix::ioctl_none!(dev_inject_config_irq, 0x81, 0x13);
    nix::ioctl_readwrite!(vq_get_info, 0x81, 0x15, VqInfo);
    nix::ioctl_write_ptr!(vq_setup_kickfd, 0x81, 0x16, VqEventfd);
    nix::ioctl_write_ptr!(vq_inject_irq, 0x81, 0x17, u32);
}

pub(crate) struct IotlbRange {
    pub(crate) fd: OwnedFd,
    pub(crate) offset: u64,
    pub(crate) start: u64,
    pub(crate) last: u64,
}

/// The requests to one device. testing.rs has another one
pub(crate) trait Kernel: Send + Sync {
    fn features(&self) -> io::Result<u64>;
    /// The first range of memory at @start or after it
    fn iotlb(&self, start: u64) -> Option<IotlbRange>;
    /// None for a queue that the driver does not use
    fn queue(&self, index: u32) -> io::Result<Option<Layout>>;
    fn set_kick_fd(&self, index: u32, fd: BorrowedFd) -> io::Result<()>;
    fn interrupt(&self, index: u32) -> io::Result<()>;
    fn set_config(&self, config: &[u8]) -> io::Result<()>;
    fn config_interrupt(&self) -> io::Result<()>;
}

impl Kernel for File {
    fn features(&self) -> io::Result<u64> {
        let mut features = 0;
        // SAFETY: see above
        unsafe { ioctl::dev_get_features(self.as_raw_fd(), &mut features)? };
        Ok(features)
    }

    fn iotlb(&self, start: u64) -> Option<IotlbRange> {
        let mut entry = IotlbEntry {
            start,
            last: u64::MAX,
            ..Default::default()
        };
        // SAFETY: see above. What it returns is a new descriptor
        let fd = unsafe {
            let fd = ioctl::iotlb_get_fd(self.as_raw_fd(), &mut entry).ok()?;
            OwnedFd::from_raw_fd(fd)
        };
        Some(IotlbRange {
            fd,
            offset: entry.offset,
            start: entry.start,
            last: entry.last,
        })
    }

    fn queue(&self, index: u32) -> io::Result<Option<Layout>> {
        let mut info = VqInfo {
            index,
            ..Default::default()
        };
        // SAFETY: see above
        unsafe { ioctl::vq_get_info(self.as_raw_fd(), &mut info)? };
        Ok((info.ready != 0).then_some(Layout {
            size: info.num,
            desc: info.desc_addr,
            avail: info.driver_addr,
            used: info.device_addr,
        }))
    }

    fn set_kick_fd(&self, index: u32, fd: BorrowedFd) -> io::Result<()> {
        let kick = VqEventfd {
            index,
            fd: fd.as_raw_fd(),
        };
        // SAFETY: see above
        unsafe { ioctl::vq_setup_kickfd(self.as_raw_fd(), &kick)? };
        Ok(())
    }

    fn interrupt(&self, index: u32) -> io::Result<()> {
        // SAFETY: see above
        unsafe { ioctl::vq_inject_irq(self.as_raw_fd(), &index)? };
        Ok(())
    }

    fn set_config(&self, config: &[u8]) -> io::Result<()> {
        if config.is_empty() {
            return Ok(());
        }
        let head = ConfigData {
            offset: 0,
            length: config.len() as u32,
        };
        let data = WithConfig::new(head, config);
        // SAFETY: the configuration follows the structure
        unsafe { ioctl::dev_set_config(self.as_raw_fd(), (&raw const data).cast())? };
        Ok(())
    }

    fn config_interrupt(&self) -> io::Result<()> {
        // SAFETY: it has no argument
        unsafe { ioctl::dev_inject_config_irq(self.as_raw_fd())? };
        Ok(())
    }
}

pub(crate) enum Request {
    QueueState { index: u32 },
    Status(u8),
    MemoryChanged,
    ConfigWrite { offset: u32, data: Vec<u8> },
    Other,
    Invalid,
}

fn u32_at(message: &[u8; MESSAGE_SIZE], at: usize) -> u32 {
    u32::from_le_bytes(message[at..at + 4].try_into().unwrap())
}

/// struct vduse_dev_request. The first is what the answer refers to
pub(crate) fn parse_request(m: &[u8; MESSAGE_SIZE]) -> (u32, Request) {
    let request = match u32_at(m, 0) {
        0 => Request::QueueState {
            index: u32_at(m, 24),
        },
        1 => Request::Status(m[24]),
        2 => Request::MemoryChanged,
        4 => match m[32..].get(..u32_at(m, 28) as usize) {
            Some(data) => Request::ConfigWrite {
                offset: u32_at(m, 24),
                data: data.to_vec(),
            },
            None => Request::Invalid,
        },
        _ => Request::Other,
    };
    (u32_at(m, 4), request)
}

/// struct vduse_dev_response
pub(crate) fn response(id: u32, ok: bool, queue: Option<(u32, u16)>) -> [u8; MESSAGE_SIZE] {
    let mut m = [0; MESSAGE_SIZE];
    m[..4].copy_from_slice(&id.to_le_bytes());
    m[4..8].copy_from_slice(&u32::from(!ok).to_le_bytes());
    if let Some((index, position)) = queue {
        m[24..28].copy_from_slice(&index.to_le_bytes());
        m[28..30].copy_from_slice(&position.to_le_bytes());
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::{request_code_none, request_code_read, request_code_readwrite, request_code_write};
    use std::mem::offset_of;

    /// The numbers are what a C program with linux/vduse.h prints
    #[test]
    fn layout_is_that_of_the_header() {
        assert_eq!(
            request_code_readwrite!(0x81, 0x10, size_of::<IotlbEntry>()),
            0xc0208110
        );
        assert_eq!(request_code_read!(0x81, 0x11, size_of::<u64>()), 0x80088111);
        assert_eq!(
            request_code_write!(0x81, 0x12, size_of::<ConfigData>()),
            0x40088112
        );
        assert_eq!(request_code_none!(0x81, 0x13), 0x8113);
        assert_eq!(
            request_code_readwrite!(0x81, 0x15, size_of::<VqInfo>()),
            0xc0308115
        );
        assert_eq!(
            request_code_write!(0x81, 0x16, size_of::<VqEventfd>()),
            0x40088116
        );
        assert_eq!(
            request_code_write!(0x81, 0x17, size_of::<u32>()),
            0x40048117
        );
        assert_eq!(offset_of!(WithConfig<ConfigData>, config), 8);
        assert_eq!(offset_of!(VqInfo, desc_addr), 8);
        assert_eq!(offset_of!(VqInfo, ready), 40);
    }
}
