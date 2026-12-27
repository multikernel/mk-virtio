// SPDX-License-Identifier: Apache-2.0
//! A driver's side of one queue, all of it in an arena

use mkvirtio::testing::{Layout, Memory, Queue};
use mkvirtio::Buffer;
use std::io;

pub const ARENA: usize = 0x10000;
pub const DESC: usize = 0;
pub const AVAIL: usize = 0x2000;
pub const USED: usize = 0x3000;

pub const NEXT: u16 = 1;
pub const WRITE: u16 = 2;
pub const INDIRECT: u16 = 4;

pub struct Driver {
    base: *mut u8,
    _memory: Vec<u128>,
    pub size: u16,
}

impl Memory for Driver {
    fn translate(&self, addr: u64, len: u64) -> Option<Buffer> {
        if len == 0 || addr.checked_add(len)? > ARENA as u64 {
            return None;
        }
        // SAFETY: inside the arena, which outlives the queue in every test
        Some(unsafe { Buffer::from_raw(self.base.add(addr as usize), len as usize) })
    }
}

#[allow(dead_code)]
impl Driver {
    pub fn new(size: u16) -> Driver {
        let mut memory = vec![0; ARENA / 16];
        Driver {
            base: memory.as_mut_ptr().cast(),
            _memory: memory,
            size,
        }
    }

    pub fn queue(&self, features: u64) -> io::Result<Queue> {
        let layout = Layout {
            size: self.size.into(),
            desc: DESC as u64,
            avail: AVAIL as u64,
            used: USED as u64,
        };
        Queue::new(self, &layout, features)
    }

    pub fn write(&self, at: usize, data: &[u8]) {
        self.translate(at as u64, data.len() as u64)
            .unwrap()
            .write(0, data);
    }

    pub fn read(&self, at: usize, len: usize) -> Vec<u8> {
        let mut data = Vec::new();
        self.translate(at as u64, len as u64)
            .unwrap()
            .read(0, len, &mut data);
        data
    }

    pub fn write_u16(&self, at: usize, v: u16) {
        self.write(at, &v.to_le_bytes());
    }

    pub fn read_u16(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.read(at, 2).try_into().unwrap())
    }

    /// Descriptor @index of the table at @table
    pub fn desc(&self, table: usize, index: usize, d: (u64, u32, u16, u16)) {
        let mut bytes = d.0.to_le_bytes().to_vec();
        bytes.extend(d.1.to_le_bytes());
        bytes.extend(d.2.to_le_bytes());
        bytes.extend(d.3.to_le_bytes());
        self.write(table + 16 * index, &bytes);
    }

    pub fn publish(&self, head: u16) {
        let idx = self.read_u16(AVAIL + 2);
        self.write_u16(AVAIL + 4 + 2 * usize::from(idx % self.size), head);
        self.write_u16(AVAIL + 2, idx.wrapping_add(1));
    }
}
