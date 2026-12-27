// SPDX-License-Identifier: Apache-2.0
//! The machine's own input devices, while the instance has the machine's
//! screen and no desktop passes their events on. Keyboards feed the one of the
//! instance, and any other device is the instance's as it is

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use std::collections::BTreeSet;
use std::ffi::c_int;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::Arc;

use crate::input::{EV_KEY, EV_SYN};

const KEY_MAX: u16 = 0x2ff;
/// struct input_event: the time, type, code and value
const EVENT: usize = 24;

/// A device under /dev/input
pub struct Evdev(File);

impl Evdev {
    pub fn new(file: File) -> io::Result<Evdev> {
        let flags = OFlag::from_bits_retain(fcntl(&file, FcntlArg::F_GETFL)?);
        fcntl(&file, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        fcntl(&file, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        Ok(Evdev(file))
    }

    /// What one of the ioctls writes, at most 128 bytes of it
    fn ask(&self, number: u64, size: usize) -> Vec<u8> {
        let mut data = vec![0; size];
        let request = nix::request_code_read!(b'E', number, size);
        // SAFETY: the size is a part of the request
        let n = unsafe { libc::ioctl(self.0.as_raw_fd(), request, data.as_mut_ptr()) };
        data.truncate(Errno::result(n).map_or(0, |n| n as usize));
        data
    }

    /// Without the zeros at the end
    fn ask_bits(&self, number: u64) -> Vec<u8> {
        let mut bits = self.ask(number, 128);
        let end = bits.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        bits.truncate(end);
        bits
    }

    pub fn name(&self) -> Vec<u8> {
        self.ask_bits(0x06)
    }

    /// Bus, vendor, product and version
    pub fn ids(&self) -> [u16; 4] {
        let mut ids = [0u16; 4];
        // SAFETY: EVIOCGID writes a struct input_id, which is that
        unsafe {
            let request = nix::request_code_read!(b'E', 0x02, 8);
            libc::ioctl(self.0.as_raw_fd(), request, &mut ids);
        }
        ids
    }

    pub fn properties(&self) -> Vec<u8> {
        self.ask_bits(0x09)
    }

    pub fn codes(&self, kind: u8) -> Vec<u8> {
        match kind {
            0..0x20 => self.ask_bits(0x20 + u64::from(kind)),
            _ => vec![],
        }
    }

    /// struct virtio_input_absinfo
    pub fn axis(&self, axis: u8) -> Vec<u8> {
        if axis >= 0x40 {
            return vec![];
        }
        let mut info = [0u32; 6];
        // SAFETY: EVIOCGABS writes a struct input_absinfo, which is that
        let result = unsafe {
            let request = nix::request_code_read!(b'E', 0x40 + u64::from(axis), 24);
            libc::ioctl(self.0.as_raw_fd(), request, &mut info)
        };
        match result {
            0 => info[1..].iter().flat_map(|v| v.to_le_bytes()).collect(),
            _ => vec![],
        }
    }

    /// Whether nobody else gets its events
    fn grab(&self, on: bool) {
        // SAFETY: EVIOCGRAB takes a number. It fails only if the device is gone
        unsafe {
            let request = nix::request_code_write!(b'E', 0x90, size_of::<c_int>());
            libc::ioctl(self.0.as_raw_fd(), request, c_int::from(on))
        };
    }

    /// Type, code and value of all there are. An error if the device is gone
    fn read(&self) -> io::Result<Vec<(u16, u16, i32)>> {
        let mut events = Vec::new();
        let mut data = [0; 64 * EVENT];
        loop {
            match (&self.0).read(&mut data) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => events.extend(data[..n].chunks_exact(EVENT).map(|e| {
                    let u16_at = |at| u16::from_ne_bytes([e[at], e[at + 1]]);
                    let value = i32::from_ne_bytes(e[20..].try_into().unwrap());
                    (u16_at(16), u16_at(18), value)
                })),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(events),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HostEvent {
    /// For the keyboard of the instance
    Key(u16, bool),
    /// Type, code and value for the input device at an index
    Input(usize, u16, u16, i32),
    Sync(usize),
    /// The user wants the instance on the screen
    Requested,
    /// The user wants the screen back. The devices are given back already
    Released,
}

struct HostDevice {
    evdev: Arc<Evdev>,
    /// The input device it is for the instance. None for a keyboard
    to: Option<usize>,
}

pub struct HostInput {
    devices: Vec<HostDevice>,
    /// The last of them, while the others are held
    screen_keys: Vec<u16>,
    taken: bool,
    held: BTreeSet<u16>,
    /// What the instance takes for held
    told: BTreeSet<u16>,
}

impl HostInput {
    pub fn new(screen_keys: Vec<u16>) -> HostInput {
        HostInput {
            devices: Vec::new(),
            screen_keys,
            taken: false,
            held: BTreeSet::new(),
            told: BTreeSet::new(),
        }
    }

    pub fn add(&mut self, evdev: Arc<Evdev>, to: Option<usize>) {
        self.devices.push(HostDevice { evdev, to });
    }

    /// Keyboards are listened to all along, for the screen keys
    pub fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let heard = |d: &&HostDevice| self.taken || d.to.is_none();
        self.devices.iter().filter(heard).map(|d| d.evdev.0.as_fd())
    }

    /// Have the devices for the instance alone, or give them back
    pub fn take(&mut self, on: bool) -> Vec<HostEvent> {
        if on == self.taken {
            return Vec::new();
        }
        // What was typed for the desktop is not for the instance
        let mut events = if on { self.read() } else { Vec::new() };
        for device in &self.devices {
            device.evdev.grab(on);
            if on && device.to.is_some() {
                let _ = device.evdev.read();
            }
        }
        self.taken = on;
        if !on {
            // It will not see how they are released
            let told = std::mem::take(&mut self.told);
            events.extend(told.into_iter().map(|code| HostEvent::Key(code, false)));
        }
        events
    }

    pub fn read(&mut self) -> Vec<HostEvent> {
        let mut events = Vec::new();
        let mut gone = Vec::new();
        for i in 0..self.devices.len() {
            let to = self.devices[i].to;
            if to.is_some() && !self.taken {
                continue;
            }
            let Ok(read) = self.devices[i].evdev.read() else {
                gone.push(i);
                continue;
            };
            for (kind, code, value) in read {
                match to {
                    None if kind == EV_KEY => self.key(code, value, &mut events),
                    None => {}
                    // One of an earlier keyboard has ended it
                    Some(_) if !self.taken => break,
                    Some(to) => events.extend(pass_on(to, kind, code, value)),
                }
            }
        }
        for i in gone.into_iter().rev() {
            // Or it would stay readable
            self.devices.remove(i);
        }
        events
    }

    fn are_screen_keys(&self, code: u16) -> bool {
        self.screen_keys.split_last().is_some_and(|(last, others)| {
            code == *last && others.iter().all(|k| self.held.contains(k))
        })
    }

    fn key(&mut self, code: u16, value: i32, events: &mut Vec<HostEvent>) {
        // The instance repeats keys itself
        if code > KEY_MAX || value == 2 {
            return;
        }
        let pressed = value != 0;
        match pressed {
            true => self.held.insert(code),
            false => self.held.remove(&code),
        };
        if pressed && self.are_screen_keys(code) {
            if self.taken {
                events.extend(self.take(false));
                events.push(HostEvent::Released);
            } else {
                events.push(HostEvent::Requested);
            }
            return;
        }
        // One that was pressed before the instance had the keyboard is not
        // released there
        let news = match pressed {
            true => self.taken,
            false => self.told.remove(&code),
        };
        if news {
            if pressed {
                self.told.insert(code);
            }
            events.push(HostEvent::Key(code, pressed));
        }
    }
}

/// The host repeats keys for a device that asks for that, and some touchpads
/// do: a finger that rests is a key that is held. To Android such a frame looks
/// like time that runs backwards, and it loses taps
fn pass_on(to: usize, kind: u16, code: u16, value: i32) -> Option<HostEvent> {
    match (kind, code) {
        (EV_SYN, 0) => Some(HostEvent::Sync(to)),
        (EV_SYN, _) => None,
        (EV_KEY, _) if value == 2 => None,
        _ => Some(HostEvent::Input(to, kind, code, value)),
    }
}

#[cfg(test)]
mod tests {
    use super::HostEvent::*;
    use super::*;
    use std::io::Write;

    const A: u16 = 30;
    const B: u16 = 48;
    const META: u16 = 125;
    const SHIFT: u16 = 42;
    const F23: u16 = 193;

    /// A pipe in place of a device
    struct Source(io::PipeWriter);

    impl Source {
        fn new(host: &mut HostInput, to: Option<usize>) -> Source {
            let (reader, writer) = io::pipe().unwrap();
            let file = File::from(std::os::fd::OwnedFd::from(reader));
            host.add(Arc::new(Evdev::new(file).unwrap()), to);
            Source(writer)
        }

        fn event(&mut self, kind: u16, code: u16, value: i32) {
            let mut e = vec![0; 16];
            e.extend(kind.to_ne_bytes());
            e.extend(code.to_ne_bytes());
            e.extend(value.to_ne_bytes());
            self.0.write_all(&e).unwrap();
        }

        fn keys(&mut self, codes: &[u16], value: i32) {
            codes.iter().for_each(|c| self.event(EV_KEY, *c, value));
        }
    }

    #[test]
    fn the_screen_keys_ask_for_the_screen_and_give_it_back() {
        let mut host = HostInput::new(vec![META, SHIFT, F23]);
        let mut keyboard = Source::new(&mut host, None);
        keyboard.keys(&[A, F23], 1);
        keyboard.keys(&[A, F23], 0);
        assert_eq!(host.read(), []);
        keyboard.keys(&[META, SHIFT, F23], 1);
        assert_eq!(host.read(), [Requested]);

        // Neither what was typed before nor how that is released
        keyboard.keys(&[B], 1);
        assert_eq!(host.take(true), []);
        keyboard.keys(&[F23, SHIFT, META, B], 0);
        keyboard.keys(&[A], 1);
        keyboard.keys(&[A], 2);
        keyboard.keys(&[A], 0);
        assert_eq!(host.read(), [Key(A, true), Key(A, false)]);

        keyboard.keys(&[A, META, SHIFT, F23], 1);
        let pressed = [Key(A, true), Key(META, true), Key(SHIFT, true)];
        let released = [Key(A, false), Key(SHIFT, false), Key(META, false)];
        assert_eq!(host.read(), [&pressed[..], &released, &[Released]].concat());
        keyboard.keys(&[A, META, SHIFT, F23], 0);
        assert_eq!(host.read(), []);
    }

    #[test]
    fn other_devices_are_passed_on_while_taken() {
        let mut host = HostInput::new(vec![]);
        let mut pad = Source::new(&mut host, Some(5));
        assert_eq!(host.fds().count(), 0);
        pad.event(3, 0, 1);
        assert_eq!(host.take(true), []);
        assert_eq!(host.fds().count(), 1);
        assert_eq!(host.read(), []);
        pad.event(3, 0x35, 7);
        pad.event(EV_KEY, 0x145, 2);
        pad.event(EV_SYN, 0, 0);
        assert_eq!(host.read(), [Input(5, 3, 0x35, 7), Sync(5)]);
    }

    #[test]
    fn a_device_that_is_gone_is_forgotten() {
        let mut host = HostInput::new(vec![]);
        drop(Source::new(&mut host, None));
        assert_eq!(host.fds().count(), 1);
        assert_eq!(host.read(), []);
        assert_eq!(host.fds().count(), 0);
    }
}
