// SPDX-License-Identifier: Apache-2.0
//! virtio-blk requests, between a queue and a disk
//!
//! One thread owns the engine and is the only one to touch the memory of the
//! guest. Workers wait for the disk, with buffers of our own. So the device can
//! be stopped at any time without waiting for the disk.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::disk::Disk;
use mkvirtio::{Chain, DeviceQueue, F_EVENT_IDX, F_INDIRECT_DESC};

const SECTOR: u64 = 512;
const HEADER: usize = 16;
const SEGMENT: usize = 16;
/// Beyond the header and the status byte
const SEG_MAX: u32 = 62;
const MAX_UNMAP_SECTORS: u32 = 1 << 22;
/// How much of its data the guest can make us hold at a time
const MAX_BUFFERED: usize = 64 << 20;

const MAX_ERRORS: u64 = 20;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;
const T_DISCARD: u32 = 11;
const T_WRITE_ZEROES: u32 = 13;
const UNMAP: u32 = 1;

const S_OK: u8 = 0;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;
const F_DISCARD: u64 = 1 << 13;
const F_WRITE_ZEROES: u64 = 1 << 14;

enum Op {
    Read {
        offset: u64,
        buf: Vec<u8>,
    },
    Write {
        offset: u64,
        buf: Vec<u8>,
    },
    Unmap {
        zeroes: bool,
        ranges: Vec<(u64, u64, bool)>,
    },
    Flush,
}

struct Job {
    /// 0 is the flush between the requests of two drivers
    id: u64,
    generation: u64,
    buffered: usize,
    op: Op,
}

struct Done {
    id: u64,
    buffered: usize,
    status: u8,
    data: Vec<u8>,
}

struct Shared {
    disk: Arc<dyn Disk>,
    generation: AtomicU64,
    /// Once a flush has failed, nobody knows what of the data is still there
    flush_failed: AtomicBool,
    errors: AtomicU64,
    done: Mutex<Vec<Done>>,
    wake: File,
}

impl Shared {
    fn flush(&self) -> io::Result<()> {
        if self.flush_failed.load(Ordering::SeqCst) {
            return Err(io::Error::other("an earlier flush has failed"));
        }
        self.disk
            .flush()
            .inspect_err(|_| self.flush_failed.store(true, Ordering::SeqCst))
    }

    fn perform(&self, op: &mut Op) -> io::Result<()> {
        match op {
            Op::Read { offset, buf } => self.disk.read_at(buf, *offset),
            Op::Write { offset, buf } => self.disk.write_at(buf, *offset),
            Op::Unmap {
                zeroes: true,
                ranges,
            } => ranges
                .iter()
                .try_for_each(|r| self.disk.write_zeroes(r.0, r.1, r.2)),
            Op::Unmap {
                zeroes: false,
                ranges,
            } => ranges.iter().try_for_each(|r| self.disk.discard(r.0, r.1)),
            Op::Flush => self.flush(),
        }
    }

    /// The guest decides how many errors there are
    fn report(&self, op: &Op, err: &io::Error) {
        match self.errors.fetch_add(1, Ordering::Relaxed) {
            0..MAX_ERRORS => eprintln!("mk-blkd: {}: {err}", describe(op)),
            MAX_ERRORS => eprintln!("mk-blkd: more errors follow, which are not reported"),
            _ => {}
        }
    }

    fn work(&self, jobs: &Mutex<Receiver<Job>>) {
        loop {
            let next = jobs.lock().unwrap().recv();
            let Ok(mut job) = next else { return };
            // Nobody was told of a request that a reset has overtaken
            let stale = job.id != 0 && job.generation != self.generation.load(Ordering::SeqCst);
            let result = if stale {
                Ok(())
            } else {
                self.perform(&mut job.op)
            };
            let status = match &result {
                Ok(()) => S_OK,
                Err(e) => {
                    self.report(&job.op, e);
                    S_IOERR
                }
            };
            let data = match job.op {
                Op::Read { buf, .. } if status == S_OK => buf,
                _ => Vec::new(),
            };
            self.done.lock().unwrap().push(Done {
                id: job.id,
                buffered: job.buffered,
                status,
                data,
            });
            let _ = (&self.wake).write(&1u64.to_ne_bytes());
        }
    }
}

fn describe(op: &Op) -> String {
    match op {
        Op::Read { offset, buf } => format!("read of {} bytes at {offset}", buf.len()),
        Op::Write { offset, buf } => format!("write of {} bytes at {offset}", buf.len()),
        Op::Unmap { .. } => "discard or write zeroes".into(),
        Op::Flush => "flush".into(),
    }
}

#[derive(PartialEq)]
enum Barrier {
    None,
    /// Requests of the last driver are still running
    Drain,
    Flush,
}

pub struct Engine {
    shared: Arc<Shared>,
    readonly: bool,
    serial: [u8; 20],
    jobs: Sender<Job>,
    workers: Vec<JoinHandle<()>>,
    next_id: u64,
    pending: HashMap<u64, Chain>,
    /// Also counts requests of drivers that are gone
    running: usize,
    buffered: usize,
    barrier: Barrier,
}

enum Verdict {
    Run(Op, usize),
    Answer(u8, Vec<u8>),
}

fn bad_queue(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

impl Engine {
    pub fn new(disk: Arc<dyn Disk>, readonly: bool, serial: &str, workers: usize) -> Engine {
        let mut id = [0; 20];
        let n = serial.len().min(id.len());
        id[..n].copy_from_slice(&serial.as_bytes()[..n]);
        // SAFETY: a new descriptor that nothing else owns
        let wake = unsafe {
            let fd = libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK);
            assert!(fd >= 0, "eventfd: {}", io::Error::last_os_error());
            File::from_raw_fd(fd)
        };
        let shared = Arc::new(Shared {
            disk,
            generation: AtomicU64::new(0),
            flush_failed: AtomicBool::new(false),
            errors: AtomicU64::new(0),
            done: Mutex::new(Vec::new()),
            wake,
        });
        let (jobs, receiver) = channel();
        let receiver = Arc::new(Mutex::new(receiver));
        let workers = (0..workers)
            .map(|_| {
                let (shared, receiver) = (shared.clone(), receiver.clone());
                std::thread::spawn(move || shared.work(&receiver))
            })
            .collect();
        Engine {
            shared,
            readonly,
            serial: id,
            jobs,
            workers,
            next_id: 1,
            pending: HashMap::new(),
            running: 0,
            buffered: 0,
            barrier: Barrier::None,
        }
    }

    pub fn features(&self) -> u64 {
        let mut f = F_SEG_MAX | F_BLK_SIZE | F_FLUSH | F_EVENT_IDX | F_INDIRECT_DESC;
        if self.readonly {
            return f | F_RO;
        }
        f |= F_WRITE_ZEROES;
        if self.shared.disk.can_discard() {
            f |= F_DISCARD;
        }
        f
    }

    /// struct virtio_blk_config up to the end of write zeroes
    pub fn config(&self) -> [u8; 60] {
        let mut c = [0; 60];
        c[..8].copy_from_slice(&(self.shared.disk.size() / SECTOR).to_le_bytes());
        let mut put = |at: usize, v: u32| c[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(12, SEG_MAX);
        put(20, SECTOR as u32);
        put(36, MAX_UNMAP_SECTORS);
        put(40, 1);
        put(44, 1);
        put(48, MAX_UNMAP_SECTORS);
        put(52, 1);
        c[56] = 1;
        c
    }

    /// Readable when run() has something to complete
    pub fn completion_fd(&self) -> BorrowedFd<'_> {
        self.shared.wake.as_fd()
    }

    /// For when there is no queue. The results wait for the next driver
    pub fn clear_completion(&self) {
        let _ = (&self.shared.wake).read(&mut [0; 8]);
    }

    /// A driver has started the device
    pub fn started(&mut self) {
        self.barrier = Barrier::Drain;
    }

    /// The driver has stopped the device and taken its memory back
    pub fn stopped(&mut self) {
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        self.pending.clear();
    }

    /// Complete what is done and start what is new. Never waits for the disk
    pub fn run(&mut self, q: &DeviceQueue) -> io::Result<()> {
        let mut answered = self.complete(q);
        let result = loop {
            if self.barrier == Barrier::Drain && self.running == 0 {
                self.barrier = Barrier::Flush;
                self.submit(0, Op::Flush, 0);
            }
            if self.barrier != Barrier::None || self.buffered > MAX_BUFFERED {
                break Ok(());
            }
            let chain = match q.pop() {
                Ok(Some(chain)) => chain,
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            match self.parse(&chain) {
                Ok(Verdict::Run(op, buffered)) => {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.pending.insert(id, chain);
                    self.submit(id, op, buffered);
                }
                Ok(Verdict::Answer(status, data)) => {
                    answer(q, &chain, status, &data);
                    answered = true;
                }
                Err(e) => break Err(e),
            }
        };
        if answered {
            q.notify();
        }
        result
    }

    /// Finish everything and leave the image in order
    pub fn shutdown(self) -> io::Result<()> {
        drop(self.jobs);
        for w in self.workers {
            w.join()
                .map_err(|_| io::Error::other("a worker has panicked"))?;
        }
        self.shared.flush()
    }

    fn submit(&mut self, id: u64, op: Op, buffered: usize) {
        let generation = self.shared.generation.load(Ordering::SeqCst);
        self.running += 1;
        self.buffered += buffered;
        self.jobs
            .send(Job {
                id,
                generation,
                buffered,
                op,
            })
            .expect("the workers live as long as we do");
    }

    fn complete(&mut self, q: &DeviceQueue) -> bool {
        let mut answered = false;
        self.clear_completion();
        for done in std::mem::take(&mut *self.shared.done.lock().unwrap()) {
            self.running -= 1;
            self.buffered -= done.buffered;
            if done.id == 0 {
                self.barrier = if self.barrier == Barrier::Flush {
                    Barrier::None
                } else {
                    Barrier::Drain
                };
            } else if let Some(chain) = self.pending.remove(&done.id) {
                answer(q, &chain, done.status, &done.data);
                answered = true;
            }
        }
        answered
    }

    fn in_range(&self, sector: u64, len: u64) -> Option<u64> {
        let offset = sector.checked_mul(SECTOR)?;
        (offset.checked_add(len)? <= self.shared.disk.size()).then_some(offset)
    }

    fn parse(&self, chain: &Chain) -> io::Result<Verdict> {
        let data_out = chain.readable_len().checked_sub(HEADER);
        let (Some(data_out), Some(data_in)) = (data_out, chain.writable_len().checked_sub(1))
        else {
            return Err(bad_queue("a request without a header or a status byte"));
        };
        let header = chain.read(0, HEADER);
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..].try_into().unwrap());
        let ioerr = Ok(Verdict::Answer(S_IOERR, Vec::new()));

        match kind {
            T_IN | T_OUT => {
                let len = if kind == T_IN { data_in } else { data_out };
                let Some(offset) = self.in_range(sector, len as u64) else {
                    return ioerr;
                };
                if !(len as u64).is_multiple_of(SECTOR)
                    || len > MAX_BUFFERED
                    || (kind == T_OUT && self.readonly)
                {
                    return ioerr;
                }
                Ok(Verdict::Run(
                    if kind == T_IN {
                        Op::Read {
                            offset,
                            buf: vec![0; len],
                        }
                    } else {
                        Op::Write {
                            offset,
                            buf: chain.read(HEADER, len),
                        }
                    },
                    len,
                ))
            }
            T_FLUSH => Ok(Verdict::Run(Op::Flush, 0)),
            T_GET_ID => Ok(Verdict::Answer(
                S_OK,
                self.serial[..data_in.min(self.serial.len())].to_vec(),
            )),
            T_WRITE_ZEROES => self.parse_unmap(chain, true, data_out),
            T_DISCARD if self.features() & F_DISCARD != 0 => {
                self.parse_unmap(chain, false, data_out)
            }
            _ => Ok(Verdict::Answer(S_UNSUPP, Vec::new())),
        }
    }

    fn parse_unmap(&self, chain: &Chain, zeroes: bool, len: usize) -> io::Result<Verdict> {
        let mut ranges = Vec::new();

        if self.readonly || len == 0 || !len.is_multiple_of(SEGMENT) || len > 256 * SEGMENT {
            return Ok(Verdict::Answer(S_IOERR, Vec::new()));
        }
        for s in chain.read(HEADER, len).chunks_exact(SEGMENT) {
            let sector = u64::from_le_bytes(s[..8].try_into().unwrap());
            let sectors = u32::from_le_bytes(s[8..12].try_into().unwrap());
            let flags = u32::from_le_bytes(s[12..].try_into().unwrap());
            let bytes = u64::from(sectors) * SECTOR;
            if flags & !(if zeroes { UNMAP } else { 0 }) != 0 {
                return Ok(Verdict::Answer(S_UNSUPP, Vec::new()));
            }
            match self.in_range(sector, bytes) {
                Some(offset) => ranges.push((offset, bytes, flags & UNMAP != 0)),
                None => return Ok(Verdict::Answer(S_IOERR, Vec::new())),
            }
        }
        Ok(Verdict::Run(Op::Unmap { zeroes, ranges }, 0))
    }
}

fn answer(q: &DeviceQueue, chain: &Chain, status: u8, data: &[u8]) {
    chain.write(0, data);
    chain.write(chain.writable_len() - 1, &[status]);
    q.push(chain, data.len() as u32 + 1);
}
