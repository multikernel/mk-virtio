// SPDX-License-Identifier: Apache-2.0
#![allow(dead_code)]
//! A driver of a disk, and a disk that can be held up

use blkd::disk::Disk;
use blkd::engine::Engine;
use mkvirtio::testing::Guest;
use mkvirtio::{Device, DeviceDesc, Event};
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const IN: u32 = 0;
pub const OUT: u32 = 1;
pub const FLUSH: u32 = 4;
pub const GET_ID: u32 = 8;
pub const DISCARD: u32 = 11;
pub const WRITE_ZEROES: u32 = 13;

pub const OK: u8 = 0;
pub const IOERR: u8 = 1;
pub const UNSUPP: u8 = 2;

pub struct Answer {
    pub status: u8,
    pub data: Vec<u8>,
    pub written: u32,
}

pub struct Driver {
    guest: Guest,
    dev: Device,
    answers: HashMap<u16, Answer>,
}

impl Default for Driver {
    fn default() -> Driver {
        let (mut guest, mut dev) = Guest::new(DeviceDesc {
            name: "blk@0",
            device_id: 2,
            num_queues: 1,
            queue_size: 256,
            ..Default::default()
        });
        guest.start();
        assert_eq!(dev.next_event().unwrap(), Some(Event::Started));
        Driver {
            guest,
            dev,
            answers: HashMap::new(),
        }
    }
}

impl Driver {
    pub fn send(&mut self, kind: u32, sector: u64, data: &[u8], reply_len: usize) -> u16 {
        let mut readable = Vec::new();
        readable.extend_from_slice(&kind.to_le_bytes());
        readable.extend_from_slice(&[0; 4]);
        readable.extend_from_slice(&sector.to_le_bytes());
        readable.extend_from_slice(data);
        self.send_raw(readable, reply_len + 1)
    }

    /// The header, the data and the status byte are cut at odd places
    pub fn send_raw(&mut self, readable: Vec<u8>, writable: usize) -> u16 {
        let (a, b) = readable.split_at(readable.len().min(7));
        let readable: Vec<_> = [a, b].into_iter().filter(|p| !p.is_empty()).collect();
        let part = (writable / 50).max(333);
        let writable: Vec<_> = (0..writable)
            .step_by(part)
            .map(|at| part.min(writable - at))
            .collect();
        self.guest.send(0, &readable, &writable)
    }

    pub fn run(&self, engine: &mut Engine) -> io::Result<()> {
        engine.run(&self.dev.queue(0).unwrap())
    }

    pub fn answered(&mut self, head: u16) -> bool {
        if let Some(mut reply) = self.guest.reply(0, head) {
            let answer = Answer {
                status: reply.data.pop().unwrap(),
                data: reply.data,
                written: reply.written,
            };
            self.answers.insert(head, answer);
        }
        self.answers.contains_key(&head)
    }

    pub fn interrupts(&self) -> u32 {
        self.guest.interrupts(0)
    }

    pub fn wait(&mut self, engine: &mut Engine, head: u16) -> Answer {
        let end = Instant::now() + Duration::from_secs(10);
        while !self.answered(head) {
            assert!(Instant::now() < end, "no answer to {head}");
            self.run(engine).unwrap();
            wait_readable(engine.completion_fd(), 5);
        }
        self.answers.remove(&head).unwrap()
    }

    pub fn call(
        &mut self,
        engine: &mut Engine,
        kind: u32,
        sector: u64,
        data: &[u8],
        reply: usize,
    ) -> Answer {
        let head = self.send(kind, sector, data, reply);
        self.wait(engine, head)
    }
}

pub fn wait_readable(fd: BorrowedFd, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, ms) == 1 }
}

/// Memory whose requests can be held up or made to fail
pub struct TestDisk {
    pub data: Mutex<Vec<u8>>,
    held: Mutex<bool>,
    released: Condvar,
    pub entered: AtomicU32,
    pub fail_flush: AtomicBool,
    pub log: Mutex<Vec<&'static str>>,
}

impl TestDisk {
    pub fn new(size: usize) -> Arc<TestDisk> {
        Arc::new(TestDisk {
            data: Mutex::new(vec![0; size]),
            held: Mutex::new(false),
            released: Condvar::new(),
            entered: AtomicU32::new(0),
            fail_flush: AtomicBool::new(false),
            log: Mutex::new(Vec::new()),
        })
    }

    pub fn hold(&self, on: bool) {
        *self.held.lock().unwrap() = on;
        self.released.notify_all();
    }

    pub fn wait_entered(&self, n: u32) {
        while self.entered.load(Ordering::SeqCst) < n {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn enter(&self, what: &'static str) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let mut held = self.held.lock().unwrap();
        while *held {
            held = self.released.wait(held).unwrap();
        }
        self.log.lock().unwrap().push(what);
    }
}

impl Disk for TestDisk {
    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.enter("read");
        let at = offset as usize;
        buf.copy_from_slice(&self.data.lock().unwrap()[at..at + buf.len()]);
        Ok(())
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.enter("write");
        let at = offset as usize;
        self.data.lock().unwrap()[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn write_zeroes(&self, offset: u64, len: u64, _: bool) -> io::Result<()> {
        self.enter("zeroes");
        self.data.lock().unwrap()[offset as usize..(offset + len) as usize].fill(0);
        Ok(())
    }

    fn discard(&self, _: u64, _: u64) -> io::Result<()> {
        self.enter("discard");
        Ok(())
    }

    fn can_discard(&self) -> bool {
        false
    }

    fn flush(&self) -> io::Result<()> {
        self.enter("flush");
        if self.fail_flush.load(Ordering::SeqCst) {
            return Err(io::Error::other("lost power"));
        }
        Ok(())
    }
}
