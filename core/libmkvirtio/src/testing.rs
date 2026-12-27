// SPDX-License-Identifier: Apache-2.0
//! An instance for tests: its kernel, its memory and the driver of one device
//!
//! It takes the place of `mk-virtio run` and of a multikernel host. What is
//! under test is a real [`Device`], with all of its code but the ioctls.

use nix::sys::eventfd::EventFd;
use nix::sys::memfd::{memfd_create, MFdFlags};
use nix::sys::socket::{setsockopt, socketpair, sockopt, AddressFamily, SockFlag, SockType};
use nix::sys::time::TimeVal;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::device::{Device, DeviceDesc};
use crate::memory::Region;
pub use crate::queue::{Layout, Memory, Queue};
use crate::vduse::{IotlbRange, Kernel, MESSAGE_SIZE};

/// Where the rings are, and where the buffers
pub(crate) const LOW: u64 = 0x1000_0000;
pub(crate) const LOW_SIZE: u64 = 1 << 20;
pub(crate) const HIGH: u64 = 0x8000_0000;
pub(crate) const HIGH_SIZE: u64 = 1 << 26;

const RINGS: u64 = 0x4000;
pub(crate) const AVAIL: u64 = 0x1000;
pub(crate) const USED: u64 = 0x2000;

const VERSION_1: u64 = 1 << 32;
const ACCESS_PLATFORM: u64 = 1 << 33;

const SET_STATUS: u32 = 1;
const SET_CONFIG: u32 = 4;
const DRIVER_OK: u32 = 4;

const NEXT: u16 = 1;
const WRITE: u16 = 2;

/// What the kernel knows of the device
pub(crate) struct Host {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) name: String,
    memory: File,
    /// The driver's own view of it
    view: Region,
    features: u64,
    /// Whether LOW and HIGH are there
    pub(crate) there: [AtomicBool; 2],
    pub(crate) layouts: Mutex<Vec<(u32, u64)>>,
    running: AtomicBool,
    pub(crate) config: Mutex<Vec<u8>>,
    config_interrupts: AtomicU32,
    interrupts: Vec<AtomicU32>,
    pub(crate) kicks: Mutex<Vec<(u32, EventFd)>>,
}

impl Host {
    pub(crate) fn write(&self, at: u64, data: &[u8]) {
        if !data.is_empty() {
            self.view
                .buffer(at, data.len() as u64)
                .unwrap()
                .write(0, data);
        }
    }

    pub(crate) fn read(&self, at: u64, len: usize) -> Vec<u8> {
        let mut data = Vec::new();
        if len > 0 {
            self.view
                .buffer(at, len as u64)
                .unwrap()
                .read(0, len, &mut data);
        }
        data
    }

    #[cfg(test)]
    pub(crate) fn set_running(&self) {
        self.running.store(true, Ordering::SeqCst);
    }

    fn interrupt(&self, count: &AtomicU32) -> io::Result<()> {
        if !self.running.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Kernel for Arc<Host> {
    fn features(&self) -> io::Result<u64> {
        Ok(self.features | VERSION_1 | ACCESS_PLATFORM)
    }

    fn iotlb(&self, start: u64) -> Option<IotlbRange> {
        let regions = [(LOW, LOW_SIZE, 0), (HIGH, HIGH_SIZE, LOW_SIZE)];
        let mut there = regions.into_iter().zip(&self.there);
        let ((first, size, offset), _) = there.find(|((first, size, _), there)| {
            there.load(Ordering::SeqCst) && first + size > start
        })?;
        Some(IotlbRange {
            fd: OwnedFd::from(self.memory.try_clone().unwrap()),
            offset,
            start: first,
            last: first + size - 1,
        })
    }

    fn queue(&self, index: u32) -> io::Result<Option<Layout>> {
        let (size, used) = self.layouts.lock().unwrap()[index as usize];
        let desc = LOW + RINGS * u64::from(index);
        Ok((used != 0).then_some(Layout {
            size,
            desc,
            avail: desc + AVAIL,
            used,
        }))
    }

    fn set_kick_fd(&self, index: u32, fd: BorrowedFd) -> io::Result<()> {
        // SAFETY: a new descriptor of an eventfd
        let fd = unsafe { EventFd::from_owned_fd(fd.try_clone_to_owned()?) };
        self.kicks.lock().unwrap().push((index, fd));
        Ok(())
    }

    fn interrupt(&self, index: u32) -> io::Result<()> {
        Host::interrupt(self, &self.interrupts[index as usize])
    }

    fn set_config(&self, config: &[u8]) -> io::Result<()> {
        self.config.lock().unwrap()[..config.len()].copy_from_slice(config);
        Ok(())
    }

    fn config_interrupt(&self) -> io::Result<()> {
        Host::interrupt(self, &self.config_interrupts)
    }
}

/// What the device has answered to a request
#[derive(Debug, PartialEq)]
pub struct Reply {
    pub written: u32,
    /// All of the writable buffers, whatever was written
    pub data: Vec<u8>,
}

struct Sent {
    descriptors: Vec<u16>,
    /// The writable ones, and their sizes
    buffers: Vec<(u64, usize)>,
}

#[derive(Default)]
struct Ring {
    size: u16,
    free: Vec<u16>,
    avail: u16,
    used: u16,
    /// By head
    sent: HashMap<u16, Sent>,
    done: HashMap<u16, Reply>,
}

/// The driver of a device
///
/// It has 64 MiB for buffers, of which it takes new ones for each request
/// until they are used up and it begins again.
pub struct Guest {
    pub(crate) host: Arc<Host>,
    pub(crate) sock: File,
    rings: Vec<Ring>,
    requests: u32,
    next_buffer: u64,
}

impl Guest {
    /// A device as [`crate::Instance::create`] would give it. The driver
    /// accepts all of its features, and uses all of its queues
    pub fn new(desc: DeviceDesc) -> (Guest, Device) {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let size = desc.queue_size;
        assert!(
            size.is_power_of_two() && size <= 256,
            "not a size for tests"
        );
        let name = format!("mkvirtio-{}-", COUNT.fetch_add(1, Ordering::Relaxed));
        let memory = File::from(memfd_create(name.as_str(), MFdFlags::MFD_CLOEXEC).unwrap());
        memory.set_len(LOW_SIZE + HIGH_SIZE).unwrap();
        let flags = SockFlag::SOCK_CLOEXEC;
        let (ours, theirs) =
            socketpair(AddressFamily::Unix, SockType::SeqPacket, None, flags).unwrap();
        // The kernel gives a device up after that, too
        setsockopt(&ours, sockopt::ReceiveTimeout, &TimeVal::new(1, 0)).unwrap();
        let theirs = File::from(theirs);
        let nonblock = nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK);
        nix::fcntl::fcntl(&theirs, nonblock).unwrap();
        let queues = 0..desc.num_queues as u64;
        let host = Arc::new(Host {
            name,
            view: Region::map(memory.as_fd(), 0, LOW_SIZE + HIGH_SIZE, 0).unwrap(),
            memory,
            features: desc.features,
            there: [AtomicBool::new(true), AtomicBool::new(true)],
            layouts: Mutex::new(
                queues
                    .clone()
                    .map(|i| (size.into(), LOW + RINGS * i + USED))
                    .collect(),
            ),
            running: AtomicBool::new(false),
            config: Mutex::new(desc.config.to_vec()),
            config_interrupts: AtomicU32::new(0),
            interrupts: queues.map(|_| AtomicU32::new(0)).collect(),
            kicks: Mutex::default(),
        });
        let ring = |_| Ring {
            size,
            ..Default::default()
        };
        let guest = Guest {
            rings: (0..desc.num_queues).map(ring).collect(),
            host: host.clone(),
            sock: ours.into(),
            requests: 0,
            next_buffer: 0,
        };
        let dev = Device::new(Box::new(host), theirs, desc, None).unwrap();
        (guest, dev)
    }

    /// One of the kernel's requests to the device, and the answer
    pub(crate) fn ask(&mut self, kind: u32, payload: &[u32]) -> (u32, [u8; MESSAGE_SIZE]) {
        self.requests += 1;
        let mut m = [0; MESSAGE_SIZE];
        m[..4].copy_from_slice(&kind.to_le_bytes());
        m[4..8].copy_from_slice(&self.requests.to_le_bytes());
        for (at, v) in (24..).step_by(4).zip(payload) {
            m[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(self.sock.write(&m).unwrap(), MESSAGE_SIZE);
        let n = self.sock.read(&mut m).expect("no answer within a second");
        assert_eq!(n, MESSAGE_SIZE);
        assert_eq!(m[..4], self.requests.to_le_bytes());
        (u32::from_le_bytes(m[4..8].try_into().unwrap()), m)
    }

    /// Start to use the device, with empty queues. False if it refuses
    pub fn try_start(&mut self) -> bool {
        self.host.write(0, &vec![0; LOW_SIZE as usize]);
        for ring in &mut self.rings {
            *ring = Ring {
                size: ring.size,
                free: (0..ring.size).rev().collect(),
                ..Default::default()
            };
        }
        let started = self.ask(SET_STATUS, &[DRIVER_OK]).0 == 0;
        self.host.running.store(started, Ordering::SeqCst);
        started
    }

    pub fn start(&mut self) {
        assert!(self.try_start(), "the device does not start");
    }

    /// Reset the device
    pub fn stop(&mut self) {
        assert_eq!(self.ask(SET_STATUS, &[0]).0, 0);
        self.host.running.store(false, Ordering::SeqCst);
    }

    fn write_low(&self, queue: usize, at: u64, data: &[u8]) {
        let at = RINGS * queue as u64 + at;
        self.host.write(at, data);
    }

    fn read_low<const N: usize>(&self, queue: usize, at: u64) -> [u8; N] {
        let at = RINGS * queue as u64 + at;
        self.host.read(at, N).try_into().unwrap()
    }

    fn buffer(&mut self, len: usize) -> u64 {
        assert!(len as u64 <= HIGH_SIZE);
        if self.next_buffer + len as u64 > HIGH_SIZE {
            self.next_buffer = 0;
        }
        let at = self.next_buffer;
        self.next_buffer += len as u64;
        at
    }

    /// Memory for requests to refer to, as from a DMA allocation: its address
    pub fn allocate(&mut self, data: &[u8]) -> u64 {
        let at = self.buffer(data.len());
        self.host.write(LOW_SIZE + at, data);
        HIGH + at
    }

    /// What is there now
    pub fn read_memory(&self, addr: u64, len: usize) -> Vec<u8> {
        self.host.read(LOW_SIZE + addr - HIGH, len)
    }

    /// Put a request into a queue: these buffers for the device to read, and
    /// some of these sizes for it to write. Returns what [`Guest::reply`] takes
    pub fn send(&mut self, queue: usize, readable: &[&[u8]], writable: &[usize]) -> u16 {
        let mut buffers = Vec::new();
        for data in readable {
            let at = self.buffer(data.len());
            self.host.write(LOW_SIZE + at, data);
            buffers.push((at, data.len(), 0));
        }
        for len in writable {
            buffers.push((self.buffer(*len), *len, WRITE));
        }
        let ring = &mut self.rings[queue];
        assert!(buffers.len() <= ring.free.len(), "the queue is full");
        let ids = ring.free.split_off(ring.free.len() - buffers.len());
        let head = ids[0];
        let slot = ring.avail % ring.size;
        ring.avail = ring.avail.wrapping_add(1);
        let avail = ring.avail;
        let ours = buffers.iter().filter(|b| b.2 == WRITE);
        let ours = ours.map(|(at, len, _)| (*at, *len)).collect();
        for (i, (at, len, flags)) in buffers.iter().enumerate() {
            let next = ids.get(i + 1);
            let mut desc = (HIGH + at).to_le_bytes().to_vec();
            desc.extend((*len as u32).to_le_bytes());
            desc.extend((flags | if next.is_some() { NEXT } else { 0 }).to_le_bytes());
            desc.extend(next.unwrap_or(&0).to_le_bytes());
            self.write_low(queue, 16 * u64::from(ids[i]), &desc);
        }
        self.rings[queue].sent.insert(
            head,
            Sent {
                descriptors: ids,
                buffers: ours,
            },
        );
        self.write_low(queue, AVAIL + 4 + 2 * u64::from(slot), &head.to_le_bytes());
        self.write_low(queue, AVAIL + 2, &avail.to_le_bytes());
        head
    }

    /// Tell the device that there are requests
    pub fn kick(&self, queue: usize) {
        let kicks = self.host.kicks.lock().unwrap();
        let kick = kicks.iter().rev().find(|(i, _)| *i as usize == queue);
        kick.expect("not started").1.write(1).unwrap();
    }

    /// The answer to a request, once there is one
    pub fn reply(&mut self, queue: usize, head: u16) -> Option<Reply> {
        while self.rings[queue].used != u16::from_le_bytes(self.read_low(queue, USED + 2)) {
            let ring = &self.rings[queue];
            let (size, used) = (ring.size, ring.used.wrapping_add(1));
            let slot = USED + 4 + 8 * u64::from(ring.used % size);
            let id = u32::from_le_bytes(self.read_low(queue, slot)) as u16;
            let written = u32::from_le_bytes(self.read_low(queue, slot + 4));
            let ring = &mut self.rings[queue];
            let sent = ring.sent.remove(&id).expect("an answer to no request");
            ring.free.extend(sent.descriptors);
            ring.used = used;
            let read = |(at, len)| self.host.read(LOW_SIZE + at, len);
            let data = sent.buffers.into_iter().flat_map(read).collect();
            self.rings[queue].done.insert(id, Reply { written, data });
            // An interrupt for each
            self.write_low(queue, AVAIL + 4 + 2 * u64::from(size), &used.to_le_bytes());
        }
        self.rings[queue].done.remove(&head)
    }

    /// How many a queue has raised
    pub fn interrupts(&self, queue: usize) -> u32 {
        self.host.interrupts[queue].load(Ordering::SeqCst)
    }

    pub fn config_interrupts(&self) -> u32 {
        self.host.config_interrupts.load(Ordering::SeqCst)
    }

    pub fn read_config(&self) -> Vec<u8> {
        self.host.config.lock().unwrap().clone()
    }

    /// Write up to 120 bytes. The device has seen them when this returns
    pub fn write_config(&mut self, offset: usize, data: &[u8]) {
        self.host.config.lock().unwrap()[offset..][..data.len()].copy_from_slice(data);
        assert_eq!(self.ask_config(offset as u32, data.len() as u32, data), 0);
    }

    pub(crate) fn ask_config(&mut self, offset: u32, len: u32, data: &[u8]) -> u32 {
        let words = data.chunks(4).map(|c| {
            let mut word = [0; 4];
            word[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(word)
        });
        let payload: Vec<_> = [offset, len].into_iter().chain(words).collect();
        self.ask(SET_CONFIG, &payload).0
    }
}
