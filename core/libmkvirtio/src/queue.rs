// SPDX-License-Identifier: Apache-2.0
//! The device side of a split virtqueue

use crate::memory::Buffer;
use std::io;
use std::sync::atomic::{fence, Ordering};

pub const F_INDIRECT_DESC: u64 = 1 << 28;
pub const F_EVENT_IDX: u64 = 1 << 29;
/// The most buffers a request may have. A virtio-gpu driver sends 256 KiB of
/// commands page by page
pub const MAX_BUFFERS: usize = 256;

const DESC_SIZE: usize = 16;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const DESC_INDIRECT: u16 = 4;
const AVAIL_NO_INTERRUPT: u16 = 1;

/// Offsets in both the avail and the used ring
const FLAGS: usize = 0;
const IDX: usize = 2;
const RING: usize = 4;

/// Where the addresses in descriptors lead
pub trait Memory {
    /// None if any of it is outside, or if there is nothing of it
    fn translate(&self, addr: u64, len: u64) -> Option<Buffer>;
}

/// The number of descriptors, and where the driver has put the three parts
pub struct Layout {
    pub size: u32,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
}

/// One request: what the driver lets us read, then what it lets us write
pub struct Chain {
    head: u16,
    /// Of the driver that has sent it, for the device to know
    pub(crate) generation: u64,
    readable: usize,
    buffers: Vec<Buffer>,
}

fn total(buffers: &[Buffer]) -> usize {
    buffers
        .iter()
        .map(Buffer::len)
        .fold(0, usize::saturating_add)
}

/// The parts of @buffers that cover @len bytes from @skip
fn parts(
    buffers: &[Buffer],
    skip: usize,
    len: usize,
) -> impl Iterator<Item = (&Buffer, usize, usize)> {
    let end = skip.saturating_add(len);
    let mut at = 0usize;
    buffers.iter().filter_map(move |b| {
        let start = at;
        at = at.saturating_add(b.len());
        let (from, to) = (skip.max(start), end.min(at));
        (from < to).then(|| (b, from - start, to - from))
    })
}

impl Chain {
    pub fn head(&self) -> u16 {
        self.head
    }

    pub fn readable(&self) -> &[Buffer] {
        &self.buffers[..self.readable]
    }

    pub fn writable(&self) -> &[Buffer] {
        &self.buffers[self.readable..]
    }

    pub fn readable_len(&self) -> usize {
        total(self.readable())
    }

    pub fn writable_len(&self) -> usize {
        total(self.writable())
    }

    /// Copy out up to @len bytes from @skip
    pub fn read(&self, skip: usize, len: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(len.min(self.readable_len()));
        for (buffer, offset, n) in parts(self.readable(), skip, len) {
            buffer.read(offset, n, &mut data);
        }
        data
    }

    /// Copy in as much of @data as there is room for from @skip
    pub fn write(&self, skip: usize, data: &[u8]) {
        let mut rest = data;
        for (buffer, offset, n) in parts(self.writable(), skip, data.len()) {
            let (now, later) = rest.split_at(n);
            buffer.write(offset, now);
            rest = later;
        }
    }
}

struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

impl Desc {
    /// The table is the driver's: each descriptor is copied before it is trusted
    fn read(table: &Buffer, index: usize) -> Desc {
        let [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p] =
            table.read_array::<DESC_SIZE>(index * DESC_SIZE);
        Desc {
            addr: u64::from_le_bytes([a, b, c, d, e, f, g, h]),
            len: u32::from_le_bytes([i, j, k, l]),
            flags: u16::from_le_bytes([m, n]),
            next: u16::from_le_bytes([o, p]),
        }
    }

    fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

pub struct Queue {
    desc: Buffer,
    avail: Buffer,
    used: Buffer,
    size: u16,
    features: u64,
    last_avail: u16,
    used_idx: u16,
    signalled_used: Option<u16>,
}

impl Queue {
    pub fn new(memory: &dyn Memory, layout: &Layout, features: u64) -> io::Result<Queue> {
        if !layout.size.is_power_of_two() || layout.size > 32768 {
            return Err(broken("bad queue size"));
        }
        let size = u64::from(layout.size);
        let part = |addr, len, align| {
            let buffer = memory
                .translate(addr, len)
                .ok_or(broken("a ring outside the memory"))?;
            buffer
                .is_aligned(align)
                .then_some(buffer)
                .ok_or(broken("a misaligned ring"))
        };
        let used = part(layout.used, 4 + 8 * size + 2, 4)?;
        Ok(Queue {
            desc: part(layout.desc, 16 * size, 16)?,
            avail: part(layout.avail, 4 + 2 * size + 2, 2)?,
            size: layout.size as u16,
            features,
            last_avail: 0,
            used_idx: used.u16_at(IDX).load(Ordering::Acquire),
            signalled_used: None,
            used,
        })
    }

    fn has(&self, feature: u64) -> bool {
        self.features & feature != 0
    }

    fn avail_idx(&self) -> u16 {
        self.avail.u16_at(IDX).load(Ordering::Acquire)
    }

    /// Ask to be kicked when the driver adds more than we have seen
    fn set_avail_event(&self) {
        let event = self.used.u16_at(RING + 8 * usize::from(self.size));
        event.store(self.last_avail, Ordering::Release);
    }

    /// The next request, or None. An error means that the driver has broken
    /// the queue
    pub fn pop(&mut self, memory: &dyn Memory) -> io::Result<Option<Chain>> {
        let mut idx = self.avail_idx();
        if idx == self.last_avail {
            if !self.has(F_EVENT_IDX) {
                return Ok(None);
            }
            // Look again after asking for a kick: it may have just added
            self.set_avail_event();
            fence(Ordering::SeqCst);
            idx = self.avail_idx();
            if idx == self.last_avail {
                return Ok(None);
            }
        }
        if idx.wrapping_sub(self.last_avail) > self.size {
            return Err(broken("more requests than descriptors"));
        }
        let slot = RING + 2 * usize::from(self.last_avail % self.size);
        let head = self.avail.u16_at(slot).load(Ordering::Acquire);
        let chain = self.walk(memory, head)?;

        self.last_avail = self.last_avail.wrapping_add(1);
        if self.has(F_EVENT_IDX) {
            self.set_avail_event();
        }
        Ok(Some(chain))
    }

    fn walk(&self, memory: &dyn Memory, head: u16) -> io::Result<Chain> {
        let mut chain = Chain {
            head,
            generation: 0,
            readable: 0,
            buffers: Vec::new(),
        };
        let mut indirect = None;
        let mut index = head;
        let mut steps = 0;

        loop {
            let table = indirect.as_ref().unwrap_or(&self.desc);
            let entries = table.len() / DESC_SIZE;
            if usize::from(index) >= entries || steps == entries {
                return Err(broken("a chain that leaves its table or does not end"));
            }
            steps += 1;
            let d = Desc::read(table, index.into());

            if d.has(DESC_INDIRECT) {
                let len = d.len as usize;
                if indirect.is_some()
                    || !self.has(F_INDIRECT_DESC)
                    || d.has(DESC_NEXT)
                    || !len.is_multiple_of(DESC_SIZE)
                    || len / DESC_SIZE > self.size.into()
                {
                    return Err(broken("a bad indirect table"));
                }
                let table = memory.translate(d.addr, d.len.into());
                indirect = Some(table.ok_or(broken("an indirect table outside the memory"))?);
                (index, steps) = (0, 0);
                continue;
            }

            let buffer = memory.translate(d.addr, d.len.into());
            let buffer = buffer.ok_or(broken("a buffer outside the memory"))?;
            if chain.buffers.len() == MAX_BUFFERS {
                return Err(broken("too many buffers"));
            }
            if !d.has(DESC_WRITE) {
                if !chain.writable().is_empty() {
                    return Err(broken("a readable buffer after a writable one"));
                }
                chain.readable += 1;
            }
            chain.buffers.push(buffer);
            if !d.has(DESC_NEXT) {
                return Ok(chain);
            }
            index = d.next;
        }
    }

    /// Give a request back, with @written bytes in its writable buffers
    pub fn push(&mut self, chain: &Chain, written: u32) {
        let slot = RING + 8 * usize::from(self.used_idx % self.size);
        self.used
            .u32_at(slot)
            .store(chain.head.into(), Ordering::Relaxed);
        self.used.u32_at(slot + 4).store(written, Ordering::Relaxed);
        self.used_idx = self.used_idx.wrapping_add(1);
        self.used
            .u16_at(IDX)
            .store(self.used_idx, Ordering::Release);
    }

    /// Whether the driver wants an interrupt for what was pushed. Call it once
    /// for each batch, as it remembers the last answer
    pub fn needs_interrupt(&mut self) -> bool {
        fence(Ordering::SeqCst);
        if !self.has(F_EVENT_IDX) {
            return self.avail.u16_at(FLAGS).load(Ordering::Acquire) & AVAIL_NO_INTERRUPT == 0;
        }
        let event = self
            .avail
            .u16_at(RING + 2 * usize::from(self.size))
            .load(Ordering::Acquire);
        let new = self.used_idx;
        match self.signalled_used.replace(new) {
            None => true,
            Some(old) => new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old),
        }
    }

    /// How many requests were popped, modulo 2^16
    pub fn position(&self) -> u16 {
        self.last_avail
    }
}
