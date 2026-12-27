// SPDX-License-Identifier: Apache-2.0
//! One virtio device over VDUSE
//!
//! A thread of its own answers the kernel, which waits for a second at most.
//! The daemon learns of what has happened when it gets to it. Until then its
//! requests are of a generation that is over: they lead to memory that is no
//! longer the instance's, and answers to them go nowhere.

use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::eventfd::{EfdFlags, EventFd};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::instance::Broker;
use crate::memory::{Buffer, Region};
use crate::protocol::{MAX_CONFIG, MAX_QUEUES};
use crate::queue::{Chain, Memory, Queue};
use crate::vduse::{parse_request, response, Kernel, Request, MESSAGE_SIZE};

const S_DRIVER_OK: u8 = 4;
const F_ACCESS_PLATFORM: u64 = 1 << 33;

/// Called when the driver has written to the configuration, with all of it.
/// What it changes is there before the driver goes on. It runs on the thread
/// that answers the kernel, so it must not wait for anything
pub type ConfigHandler = Box<dyn FnMut(&mut [u8]) + Send>;

#[derive(Default)]
pub struct DeviceDesc<'a> {
    /// As the instance calls it
    pub name: &'a str,
    pub device_id: u32,
    /// VERSION_1 and ACCESS_PLATFORM are added
    pub features: u64,
    pub num_queues: usize,
    pub queue_size: u16,
    pub config: &'a [u8],
    pub on_config_write: Option<ConfigHandler>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    /// A driver uses the device: its queues are there
    Started,
    /// The driver is gone, and nobody waits for the requests that are held
    Stopped,
    /// The kernel has taken the device away
    Gone,
}

#[derive(Default)]
struct Regions(Vec<Region>);

impl Memory for Regions {
    fn translate(&self, addr: u64, len: u64) -> Option<Buffer> {
        self.0.iter().find_map(|r| r.buffer(addr, len))
    }
}

impl Regions {
    /// Bring the mappings in line with the memory the instance has now
    fn sync(&mut self, kernel: &dyn Kernel) -> io::Result<()> {
        let mut now = Vec::new();
        let mut result = Ok(());
        let mut next = Some(0);
        while let Some(range) = next.and_then(|start| kernel.iotlb(start)) {
            next = range.last.checked_add(1);
            let len = (range.last - range.start).saturating_add(1);
            let same = |r: &Region| (r.start, r.len, r.offset) == (range.start, len, range.offset);
            let region = match self.0.iter().position(same) {
                Some(i) => Ok(self.0.swap_remove(i)),
                None => Region::map(range.fd.as_fd(), range.start, len, range.offset),
            };
            match region {
                Ok(region) => now.push(region),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        // What is left of the old ones is lost, and taken from its users
        self.0 = now;
        result
    }
}

#[derive(Default)]
struct State {
    started: bool,
    /// Counts the starts
    generation: u64,
    features: u64,
    config: Vec<u8>,
    // Before the memory they are in
    queues: Vec<Option<Queue>>,
    memory: Regions,
    /// Nobody answers the kernel any more: the device is gone, or an error
    ended: Option<io::Result<()>>,
}

struct Shared {
    name: String,
    kernel: Box<dyn Kernel>,
    file: File,
    max_queue_size: u16,
    kicks: Vec<EventFd>,
    /// For the daemon: there is something for next_event()
    wake: EventFd,
    /// For our thread: the daemon is done with the device
    quit: EventFd,
    state: Mutex<State>,
}

pub struct Device {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// The generation the daemon knows of, 0 for none
    generation: u64,
    features: u64,
    // Last, as the devices have to be closed before it
    _broker: Option<Arc<Broker>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.shared.quit.write(1);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The kernel lets interrupts through a moment after it was told that the
    /// device has started
    fn interrupt(&self, send: impl Fn() -> io::Result<()>) {
        for _ in 0..100 {
            match send() {
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && self.state().started => {
                    std::thread::sleep(Duration::from_micros(100));
                }
                // A driver that has just gone does not miss it
                _ => return,
            }
        }
    }

    fn answer_kernel(&self, mut handler: Option<ConfigHandler>) -> io::Result<()> {
        loop {
            let (gone, quit) = {
                let fds = [self.file.as_fd(), self.quit.as_fd()];
                let mut fds = fds.map(|fd| PollFd::new(fd, PollFlags::POLLIN));
                match poll(&mut fds, PollTimeout::NONE) {
                    Err(Errno::EINTR) => continue,
                    result => result?,
                };
                let events = fds[0].revents().unwrap_or(PollFlags::empty());
                let gone = events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP);
                (gone, fds[1].any().unwrap_or(true))
            };
            if quit {
                return Ok(());
            }
            match self.answer_all(&mut handler) {
                _ if gone => return Ok(()),
                result => result?,
            }
        }
    }

    fn answer_all(&self, handler: &mut Option<ConfigHandler>) -> io::Result<()> {
        let mut message = [0; MESSAGE_SIZE];
        loop {
            match (&self.file).read(&mut message) {
                Ok(MESSAGE_SIZE) => {}
                Ok(_) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            let (id, request) = parse_request(&message);
            let mut queue = None;
            let result = match request {
                Request::Status(status) => self.set_status(status & S_DRIVER_OK != 0),
                Request::MemoryChanged => {
                    let mut state = self.state();
                    match state.started {
                        true => state.memory.sync(&*self.kernel),
                        false => Ok(()),
                    }
                }
                Request::ConfigWrite { offset, data } => {
                    self.config_written(offset as usize, &data, handler)
                }
                Request::QueueState { index } => {
                    let state = self.state();
                    let used = state.queues.get(index as usize).and_then(Option::as_ref);
                    queue = Some((index, used.map_or(0, Queue::position)));
                    Ok(())
                }
                Request::Other => Ok(()),
                Request::Invalid => Err(io::ErrorKind::InvalidData.into()),
            };
            // Without an answer the kernel gives the device up, which shows
            let _ = (&self.file).write(&response(id, result.is_ok(), queue));
            if let Err(e) = result {
                eprintln!("mk-virtio: {}: {e}", self.name);
            }
        }
    }

    fn set_status(&self, driver_ok: bool) -> io::Result<()> {
        let mut state = self.state();
        if driver_ok == state.started {
            return Ok(());
        }
        let result = match driver_ok {
            true => self.set_up(&mut state),
            false => Ok(()),
        };
        state.started = driver_ok && result.is_ok();
        if state.started {
            state.generation += 1;
        } else {
            state.queues.clear();
            state.memory.0.clear();
        }
        drop(state);
        let _ = self.wake.write(1);
        result
    }

    fn set_up(&self, state: &mut State) -> io::Result<()> {
        state.features = self.kernel.features()?;
        state.memory.sync(&*self.kernel)?;
        for (i, kick) in self.kicks.iter().enumerate() {
            let index = i as u32;
            // A reset has taken it from the queue
            self.kernel.set_kick_fd(index, kick.as_fd())?;
            let queue = match self.kernel.queue(index)? {
                Some(layout) if layout.size > self.max_queue_size.into() => {
                    let what = "a queue is too long";
                    return Err(io::Error::new(io::ErrorKind::InvalidData, what));
                }
                Some(layout) => Some(Queue::new(&state.memory, &layout, state.features)?),
                None => None,
            };
            state.queues.push(queue);
        }
        Ok(())
    }

    fn config_written(
        &self,
        offset: usize,
        data: &[u8],
        handler: &mut Option<ConfigHandler>,
    ) -> io::Result<()> {
        let mut state = self.state();
        let part = state.config.get_mut(offset..);
        let part = part.and_then(|c| c.get_mut(..data.len()));
        part.ok_or(io::ErrorKind::InvalidInput)?
            .copy_from_slice(data);
        let Some(handler) = handler else {
            return Ok(());
        };
        let written = state.config.clone();
        handler(&mut state.config);
        match state.config == written {
            true => Ok(()),
            false => self.kernel.set_config(&state.config),
        }
    }
}

/// Tells the daemon that nobody answers any more, even after a panic
struct Ending<'a>(&'a Shared);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let panicked = || Err(io::Error::other("the thread of a device has panicked"));
        self.0.state().ended.get_or_insert_with(panicked);
        let _ = self.0.wake.write(1);
    }
}

impl Device {
    /// Take over an open VDUSE device whose queues are set up. It must not
    /// block
    pub(crate) fn new(
        kernel: Box<dyn Kernel>,
        file: File,
        desc: DeviceDesc,
        broker: Option<Arc<Broker>>,
    ) -> io::Result<Device> {
        if !(1..=MAX_QUEUES).contains(&desc.num_queues) || desc.config.len() > MAX_CONFIG {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let eventfd = || EventFd::from_flags(EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK);
        let kicks: Result<_, _> = (0..desc.num_queues).map(|_| eventfd()).collect();
        let shared = Arc::new(Shared {
            name: desc.name.to_string(),
            kernel,
            file,
            max_queue_size: desc.queue_size,
            kicks: kicks?,
            wake: eventfd()?,
            quit: eventfd()?,
            state: Mutex::new(State {
                config: desc.config.to_vec(),
                ..Default::default()
            }),
        });
        let theirs = shared.clone();
        let handler = desc.on_config_write;
        let thread = std::thread::Builder::new()
            .name(desc.name.chars().take(15).collect())
            .spawn(move || {
                let ending = Ending(&theirs);
                let result = theirs.answer_kernel(handler);
                ending.0.state().ended = Some(result);
            })?;
        Ok(Device {
            shared,
            thread: Some(thread),
            generation: 0,
            features: 0,
            _broker: broker,
        })
    }

    /// Readable when there is something to do: for [`Device::next_event`], or
    /// in a queue
    pub fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        std::iter::once(self.shared.wake.as_fd()).chain(self.shared.kicks.iter().map(AsFd::as_fd))
    }

    pub(crate) fn clear_kicks(&self) {
        for kick in &self.shared.kicks {
            // Fails when there was none
            let _ = kick.read();
        }
    }

    /// What has happened since the last call. The queues are those of a driver
    /// only after its [`Event::Started`]
    pub fn next_event(&mut self) -> io::Result<Option<Event>> {
        let _ = self.shared.wake.read();
        let state = self.shared.state();
        let current = if state.started { state.generation } else { 0 };
        if self.generation != current {
            if self.generation != 0 {
                self.generation = 0;
                return Ok(Some(Event::Stopped));
            }
            self.generation = current;
            self.features = state.features;
            return Ok(Some(Event::Started));
        }
        match &state.ended {
            None => Ok(None),
            Some(Ok(())) => Ok(Some(Event::Gone)),
            Some(Err(e)) => Err(io::Error::new(e.kind(), e.to_string())),
        }
    }

    /// What the driver has accepted, of the features the device offers
    pub fn features(&self) -> u64 {
        self.features & !F_ACCESS_PLATFORM
    }

    pub fn config(&self) -> Vec<u8> {
        self.shared.state().config.clone()
    }

    /// Change the configuration and tell the driver, even if it is the same
    /// again: a flag for an event may still be there from the last one
    pub fn update_config(&self, change: impl FnOnce(&mut [u8])) -> io::Result<()> {
        let mut state = self.shared.state();
        let mut config = state.config.clone();
        change(&mut config);
        self.shared.kernel.set_config(&config)?;
        state.config = config;
        drop(state);
        self.shared
            .interrupt(|| self.shared.kernel.config_interrupt());
        Ok(())
    }

    /// Memory whose address a request contains. None if the driver that has
    /// sent it is gone, or if any of the memory is not the instance's
    pub fn translate(&self, addr: u64, len: u64) -> Option<Buffer> {
        let state = self.shared.state();
        let current = state.started && state.generation == self.generation;
        current.then(|| state.memory.translate(addr, len))?
    }

    /// None for a queue that the driver does not use
    pub fn queue(&self, index: usize) -> Option<DeviceQueue<'_>> {
        let queue = DeviceQueue { dev: self, index };
        queue.with(|_, _| ()).map(|()| queue)
    }
}

/// A queue of a device
///
/// Once the driver is gone it is empty, even if the daemon was not told yet.
pub struct DeviceQueue<'a> {
    dev: &'a Device,
    index: usize,
}

impl DeviceQueue<'_> {
    fn with<T>(&self, f: impl FnOnce(&mut Queue, &Regions) -> T) -> Option<T> {
        let mut state = self.dev.shared.state();
        if !state.started || state.generation != self.dev.generation {
            return None;
        }
        let State { queues, memory, .. } = &mut *state;
        queues.get_mut(self.index)?.as_mut().map(|q| f(q, memory))
    }

    /// An error means that the driver has broken the queue
    pub fn pop(&self) -> io::Result<Option<Chain>> {
        let chain = self.with(|queue, memory| queue.pop(memory));
        let mut chain = chain.transpose()?.flatten();
        if let Some(chain) = &mut chain {
            chain.generation = self.dev.generation;
        }
        Ok(chain)
    }

    /// Give a request back, with @written bytes in its writable buffers. One of
    /// a driver that is gone is dropped
    pub fn push(&self, chain: &Chain, written: u32) {
        if chain.generation == self.dev.generation {
            self.with(|queue, _| queue.push(chain, written));
        }
    }

    /// Tell the driver what was pushed, if it wants to know
    pub fn notify(&self) {
        if self.with(|queue, _| queue.needs_interrupt()) == Some(true) {
            let shared = &self.dev.shared;
            shared.interrupt(|| shared.kernel.interrupt(self.index as u32));
        }
    }
}
