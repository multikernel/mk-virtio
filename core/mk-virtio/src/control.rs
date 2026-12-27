// SPDX-License-Identifier: Apache-2.0
//! The part of linux/vduse.h that creates devices

use mkvirtio::protocol::{MAX_CONFIG, NAME_MAX};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

const API_VERSION: u64 = 2;
/// The device serves another kernel
pub const F_REMOTE: u32 = 1;

#[repr(C)]
pub struct DevConfig {
    pub name: [u8; NAME_MAX],
    pub vendor_id: u32,
    pub device_id: u32,
    pub features: u64,
    pub vq_num: u32,
    pub vq_align: u32,
    pub ngroups: u32,
    pub nas: u32,
    pub flags: u32,
    pub reserved: [u32; 10],
    pub config_size: u32,
    /// The kernel's structure ends before it, and it follows
    pub config: [u8; MAX_CONFIG],
}

/// What the kernel calls struct vduse_dev_config
type DevConfigHead = [u64; 42];

#[repr(C)]
#[derive(Default)]
struct VqConfig {
    index: u32,
    max_size: u16,
    reserved1: u16,
    group: u32,
    reserved2: [u16; 10],
}

mod ioctl {
    use super::*;
    nix::ioctl_write_ptr!(set_api_version, 0x81, 0x01, u64);
    nix::ioctl_write_ptr!(create_dev, 0x81, 0x02, DevConfigHead);
    nix::ioctl_write_ptr!(destroy_dev, 0x81, 0x03, [u8; NAME_MAX]);
    nix::ioctl_write_ptr!(vq_setup, 0x81, 0x14, VqConfig);
}

/// /dev/vduse/control
pub struct Control(pub File);

impl Control {
    pub fn set_api_version(&self) -> io::Result<()> {
        // SAFETY: as everywhere in this file, the kernel reads the type that
        // belongs to the request
        unsafe { ioctl::set_api_version(self.0.as_raw_fd(), &API_VERSION)? };
        Ok(())
    }

    pub fn create(&self, config: &DevConfig) -> io::Result<()> {
        assert!(config.config_size as usize <= MAX_CONFIG);
        // SAFETY: the configuration follows, of that size
        unsafe { ioctl::create_dev(self.0.as_raw_fd(), (&raw const *config).cast())? };
        Ok(())
    }

    pub fn destroy(&self, name: &[u8; NAME_MAX]) -> nix::Result<()> {
        // SAFETY: see above
        unsafe { ioctl::destroy_dev(self.0.as_raw_fd(), name).map(drop) }
    }
}

pub fn setup_queue(dev: &File, index: u32, max_size: u16) -> io::Result<()> {
    let vq = VqConfig {
        index,
        max_size,
        ..Default::default()
    };
    // SAFETY: see above
    unsafe { ioctl::vq_setup(dev.as_raw_fd(), &vq)? };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::request_code_write;
    use std::mem::offset_of;

    /// The numbers are what a C program with linux/vduse.h prints
    #[test]
    fn layout_is_that_of_the_header() {
        assert_eq!(
            request_code_write!(0x81, 0x01, size_of::<u64>()),
            0x40088101
        );
        assert_eq!(
            request_code_write!(0x81, 0x02, size_of::<DevConfigHead>()),
            0x41508102
        );
        assert_eq!(request_code_write!(0x81, 0x03, NAME_MAX), 0x41008103);
        assert_eq!(
            request_code_write!(0x81, 0x14, size_of::<VqConfig>()),
            0x40208114
        );
        assert_eq!(offset_of!(DevConfig, features), 264);
        assert_eq!(offset_of!(DevConfig, flags), 288);
        assert_eq!(offset_of!(DevConfig, config_size), 332);
        assert_eq!(offset_of!(DevConfig, config), 336);
    }
}
