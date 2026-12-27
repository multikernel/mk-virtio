// SPDX-License-Identifier: Apache-2.0
//! The virtio-input devices: a keyboard, a pointer for each output, and
//! devices of the machine that are the instance's as they are

use mkvirtio::{Chain, ConfigHandler, Device, DeviceDesc, Event};
use mkvirtio::{F_EVENT_IDX, F_INDIRECT_DESC};
use std::io;
use std::sync::Arc;

use crate::host_input::Evdev;

const VIRTIO_ID_INPUT: u32 = 18;
const EVENTS: usize = 0;
const STATUS: usize = 1;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const EV_REP: u16 = 0x14;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;
const REL_WHEEL_HI_RES: u16 = 11;
const REL_HWHEEL_HI_RES: u16 = 12;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
/// The last of the keys that a keyboard has
pub const KEY_LAST: u16 = 248;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
const BTN_TOOL_MOUSE: u16 = 0x146;
const BTN_TOUCH: u16 = 0x14a;
const PROP_DIRECT: u16 = 1;

const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

const BUS_VIRTUAL: u16 = 6;
const VENDOR: u16 = 0x1af4;

/// struct virtio_input_config: select, subsel, size, and the answer
const CONFIG: usize = 136;
const ANSWER: usize = 8;

/// Of the positions of a pointer. The instance scales them to its output
pub const RANGE: u16 = 32768;

/// One click of a wheel, in what scrolling is measured in here and by Linux
pub const CLICK: i32 = 120;

/// A touchpad with every finger on it says more in one frame than a mouse
const FRAME_MAX: usize = 96;

pub enum Kind {
    Keyboard,
    /// For an output. A mouse that is held over a touch screen: Android has no
    /// class for a device with positions and mouse buttons alone, and ignores
    /// it. Like this it hovers and clicks where the cursor of the desktop is
    Pointer(usize),
    Machine(Arc<Evdev>),
}

fn bits(codes: impl IntoIterator<Item = u16>) -> Vec<u8> {
    let mut bits = Vec::new();
    for code in codes {
        let at = usize::from(code / 8);
        bits.resize(bits.len().max(at + 1), 0);
        bits[at] |= 1 << (code % 8);
    }
    bits
}

fn devids(ids: [u16; 4]) -> Vec<u8> {
    ids.into_iter().flat_map(u16::to_le_bytes).collect()
}

impl Kind {
    fn answer(&self, select: u8, subsel: u8) -> Vec<u8> {
        let of_type = u16::from(subsel);
        match (self, select) {
            (Kind::Machine(evdev), CFG_ID_NAME) => evdev.name(),
            (Kind::Machine(evdev), CFG_ID_DEVIDS) => devids(evdev.ids()),
            (Kind::Machine(evdev), CFG_PROP_BITS) => evdev.properties(),
            (Kind::Machine(evdev), CFG_EV_BITS) => evdev.codes(subsel),
            (Kind::Machine(evdev), CFG_ABS_INFO) => evdev.axis(subsel),
            (Kind::Keyboard, CFG_ID_NAME) => b"mk-gpud keyboard".to_vec(),
            (Kind::Pointer(0), CFG_ID_NAME) => b"mk-gpud pointer".to_vec(),
            // Or they would look like one device that is there several times
            (Kind::Pointer(n), CFG_ID_NAME) => format!("mk-gpud pointer {n}").into(),
            (Kind::Pointer(n @ 1..), CFG_ID_SERIAL) => n.to_string().into(),
            (Kind::Keyboard, CFG_ID_DEVIDS) => devids([BUS_VIRTUAL, VENDOR, 1, 1]),
            (Kind::Pointer(_), CFG_ID_DEVIDS) => devids([BUS_VIRTUAL, VENDOR, 2, 1]),
            (Kind::Keyboard, CFG_EV_BITS) => match of_type {
                EV_KEY => bits(1..=KEY_LAST),
                EV_REP => bits([0, 1]),
                _ => vec![],
            },
            (Kind::Pointer(_), CFG_EV_BITS) => match of_type {
                EV_KEY => bits([BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_TOOL_MOUSE, BTN_TOUCH]),
                EV_ABS => bits([ABS_X, ABS_Y]),
                EV_REL => bits([REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES]),
                _ => vec![],
            },
            (Kind::Pointer(_), CFG_PROP_BITS) => bits([PROP_DIRECT]),
            (Kind::Pointer(_), CFG_ABS_INFO) if of_type <= ABS_Y => {
                let info = [0, u32::from(RANGE) - 1, 0, 0, 0];
                info.into_iter().flat_map(u32::to_le_bytes).collect()
            }
            _ => vec![],
        }
    }

    /// The driver writes what it wants to know, and then reads it
    fn config_handler(self) -> ConfigHandler {
        Box::new(move |config| {
            let answer = self.answer(config[0], config[1]);
            config[2..].fill(0);
            config[2] = answer.len() as u8;
            config[ANSWER..ANSWER + answer.len()].copy_from_slice(&answer);
        })
    }

    pub fn desc(self, name: &str) -> DeviceDesc<'_> {
        DeviceDesc {
            name,
            device_id: VIRTIO_ID_INPUT,
            features: F_EVENT_IDX | F_INDIRECT_DESC,
            num_queues: 2,
            queue_size: 256,
            config: &[0; CONFIG],
            on_config_write: Some(self.config_handler()),
        }
    }
}

/// One direction of scrolling
#[derive(Default)]
struct Wheel {
    /// Scrolled since the last whole click
    since: i32,
}

impl Wheel {
    /// The fine steps, and the clicks for a driver that knows only those
    fn turn(&mut self, distance: i32, fine: u16, click: u16) -> Vec<(u16, u16, i32)> {
        // What is left of the way up is no part of the way down
        if self.since.signum() == -distance.signum() {
            self.since = 0;
        }
        let whole = self.since.saturating_add(distance);
        self.since = whole % CLICK;
        let mut events = vec![(EV_REL, fine, distance), (EV_REL, click, whole / CLICK)];
        events.retain(|(_, _, value)| *value != 0);
        events
    }
}

/// The events of one device
#[derive(Default)]
struct Input {
    /// Not told yet
    frame: Vec<(u16, u16, i32)>,
    /// Of the driver, one for each event
    buffers: Vec<Chain>,
    vertical: Wheel,
    horizontal: Wheel,
}

impl Input {
    /// Tell the driver of the frame, or of nothing if it has no room for all of
    /// it: a part would be worse
    fn sync(&mut self, dev: &Device) -> io::Result<()> {
        let mut frame = std::mem::take(&mut self.frame);
        let Some(queue) = dev.queue(EVENTS) else {
            return Ok(());
        };
        if frame.is_empty() || frame.len() >= FRAME_MAX {
            return Ok(());
        }
        frame.push((EV_SYN, 0, 0));
        while self.buffers.len() < frame.len() {
            match queue.pop()? {
                Some(buffer) if buffer.writable_len() >= 8 => self.buffers.push(buffer),
                Some(_) => return Err(io::Error::other("a buffer too small for an event")),
                None => return Ok(()),
            }
        }
        for ((kind, code, value), buffer) in frame.iter().zip(self.buffers.drain(..frame.len())) {
            // struct virtio_input_event
            let mut event = [kind.to_le_bytes(), code.to_le_bytes()].concat();
            event.extend(value.to_le_bytes());
            buffer.write(0, &event);
            queue.push(&buffer, 8);
        }
        queue.notify();
        Ok(())
    }
}

/// All input devices, by their positions among the devices of the daemon
#[derive(Default)]
pub struct Inputs {
    all: Vec<Option<Input>>,
    keyboard: Option<usize>,
    /// By output
    pointers: Vec<Option<usize>>,
}

/// An error of any of these means that the driver has broken a queue
impl Inputs {
    pub fn add(&mut self, index: usize, kind: &Kind) {
        self.all.resize_with(self.all.len().max(index + 1), || None);
        self.all[index] = Some(Input::default());
        match kind {
            Kind::Keyboard => self.keyboard = Some(index),
            Kind::Pointer(output) => {
                let pointers = self.pointers.len().max(output + 1);
                self.pointers.resize(pointers, None);
                self.pointers[*output] = Some(index);
            }
            Kind::Machine(_) => {}
        }
    }

    pub fn has_keyboard(&self) -> bool {
        self.keyboard.is_some()
    }

    fn pointer(&self, output: usize) -> Option<usize> {
        self.pointers.get(output).copied().flatten()
    }

    pub fn has_pointer(&self, output: usize) -> bool {
        self.pointer(output).is_some()
    }

    pub fn event(&mut self, index: usize, event: Event) {
        if let (Some(input), true) = (&mut self.all[index], event != Event::Started) {
            *input = Input::default();
        }
    }

    /// Lights and the like, which nobody here has
    pub fn run(&mut self, devices: &[Device]) -> io::Result<()> {
        let inputs = devices.iter().zip(&self.all).filter(|(_, i)| i.is_some());
        for queue in inputs.filter_map(|(dev, _)| dev.queue(STATUS)) {
            while let Some(chain) = queue.pop()? {
                queue.push(&chain, 0);
                queue.notify();
            }
        }
        Ok(())
    }

    /// Add to the frame of a device
    pub fn add_event(&mut self, index: usize, kind: u16, code: u16, value: i32) {
        if let Some(Some(input)) = self.all.get_mut(index) {
            if input.frame.len() < FRAME_MAX {
                input.frame.push((kind, code, value));
            }
        }
    }

    pub fn sync(&mut self, devices: &[Device], index: usize) -> io::Result<()> {
        match self.all.get_mut(index) {
            Some(Some(input)) => input.sync(&devices[index]),
            _ => Ok(()),
        }
    }

    fn send(
        &mut self,
        devices: &[Device],
        index: Option<usize>,
        events: &[(u16, u16, i32)],
    ) -> io::Result<()> {
        let Some(index) = index else { return Ok(()) };
        for (kind, code, value) in events {
            self.add_event(index, *kind, *code, *value);
        }
        self.sync(devices, index)
    }

    pub fn key(&mut self, devices: &[Device], code: u16, pressed: bool) -> io::Result<()> {
        if !(1..=KEY_LAST).contains(&code) {
            return Ok(());
        }
        self.send(devices, self.keyboard, &[(EV_KEY, code, pressed.into())])
    }

    pub fn moved(&mut self, devices: &[Device], output: usize, x: u16, y: u16) -> io::Result<()> {
        let events = [
            (EV_KEY, BTN_TOOL_MOUSE, 1),
            (EV_ABS, ABS_X, x.into()),
            (EV_ABS, ABS_Y, y.into()),
        ];
        self.send(devices, self.pointer(output), &events)
    }

    pub fn left(&mut self, devices: &[Device], output: usize) -> io::Result<()> {
        let events = [(EV_KEY, BTN_TOOL_MOUSE, 0)];
        self.send(devices, self.pointer(output), &events)
    }

    pub fn button(
        &mut self,
        devices: &[Device],
        output: usize,
        code: u16,
        pressed: bool,
    ) -> io::Result<()> {
        let mut events = vec![(EV_KEY, code, pressed.into())];
        if code == BTN_LEFT {
            events.insert(0, (EV_KEY, BTN_TOUCH, pressed.into()));
        }
        self.send(devices, self.pointer(output), &events)
    }

    /// By so many 120ths of a click
    pub fn scrolled(
        &mut self,
        devices: &[Device],
        output: usize,
        vertical: i32,
        horizontal: i32,
    ) -> io::Result<()> {
        let Some(index) = self.pointer(output) else {
            return Ok(());
        };
        if let Some(Some(input)) = self.all.get_mut(index) {
            let up = input.vertical.turn(vertical, REL_WHEEL_HI_RES, REL_WHEEL);
            let right = input
                .horizontal
                .turn(horizontal, REL_HWHEEL_HI_RES, REL_HWHEEL);
            input.frame.extend(up.into_iter().chain(right));
        }
        self.sync(devices, index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mkvirtio::testing::Guest;

    fn ask(kind: Kind, select: u8, subsel: u8) -> Vec<u8> {
        let (mut guest, _dev) = Guest::new(kind.desc("input"));
        guest.write_config(0, &[select]);
        guest.write_config(1, &[subsel]);
        let config = guest.read_config();
        assert_eq!((config.len(), &config[..2]), (136, &[select, subsel][..]));
        let (answer, rest) = config[8..].split_at(config[2].into());
        assert!(config[3..8].iter().chain(rest).all(|b| *b == 0));
        answer.to_vec()
    }

    fn has(bits: &[u8], code: u16) -> bool {
        bits.get(usize::from(code / 8))
            .is_some_and(|b| b & 1 << (code % 8) != 0)
    }

    #[test]
    fn devices_say_what_they_are() {
        assert_eq!(ask(Kind::Keyboard, CFG_ID_NAME, 0), b"mk-gpud keyboard");
        assert_eq!(ask(Kind::Pointer(0), CFG_ID_NAME, 0), b"mk-gpud pointer");
        assert_eq!(
            ask(Kind::Pointer(12), CFG_ID_NAME, 0),
            b"mk-gpud pointer 12"
        );
        assert_eq!(ask(Kind::Pointer(12), CFG_ID_SERIAL, 0), b"12");
        assert_eq!(ask(Kind::Pointer(0), CFG_ID_SERIAL, 0), b"");
        assert_eq!(
            ask(Kind::Pointer(0), CFG_ID_DEVIDS, 0),
            [6, 0, 0xf4, 0x1a, 2, 0, 1, 0]
        );

        let keys = ask(Kind::Keyboard, CFG_EV_BITS, EV_KEY as u8);
        assert!(has(&keys, 1) && has(&keys, KEY_LAST));
        assert!(!has(&keys, 0) && !has(&keys, BTN_LEFT));
        assert_eq!(ask(Kind::Keyboard, CFG_EV_BITS, EV_REP as u8), [3]);
        assert!(ask(Kind::Keyboard, CFG_EV_BITS, EV_ABS as u8).is_empty());
        assert!(ask(Kind::Keyboard, CFG_ABS_INFO, 0).is_empty());

        let buttons = ask(Kind::Pointer(0), CFG_EV_BITS, EV_KEY as u8);
        assert!([BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_TOUCH, BTN_TOOL_MOUSE]
            .iter()
            .all(|b| has(&buttons, *b)));
        assert_eq!(ask(Kind::Pointer(0), CFG_EV_BITS, EV_ABS as u8), [3]);
        assert_eq!(ask(Kind::Pointer(0), CFG_PROP_BITS, 0), [2]);
        let axis = ask(Kind::Pointer(0), CFG_ABS_INFO, 1);
        assert_eq!(axis.len(), 20);
        assert_eq!(axis[4..8], 32767u32.to_le_bytes());
        assert!(ask(Kind::Pointer(0), CFG_ABS_INFO, 2).is_empty());
        assert!(ask(Kind::Pointer(0), 0x77, 0).is_empty());
    }

    struct Setup {
        guest: Guest,
        devices: [Device; 1],
        inputs: Inputs,
    }

    fn setup(kind: Kind) -> Setup {
        let mut inputs = Inputs::default();
        inputs.add(0, &kind);
        let (mut guest, mut dev) = Guest::new(kind.desc("input"));
        guest.start();
        dev.next_event().unwrap();
        Setup {
            guest,
            devices: [dev],
            inputs,
        }
    }

    impl Setup {
        fn give(&mut self, count: usize) -> Vec<u16> {
            (0..count)
                .map(|_| self.guest.send(EVENTS, &[], &[8]))
                .collect()
        }

        fn got(&mut self, heads: &[u16]) -> Vec<(u16, u16, i32)> {
            let replies = heads.iter().map_while(|h| self.guest.reply(EVENTS, *h));
            let event = |d: Vec<u8>| {
                let u16_at = |at| u16::from_le_bytes([d[at], d[at + 1]]);
                let value = i32::from_le_bytes(d[4..].try_into().unwrap());
                (u16_at(0), u16_at(2), value)
            };
            replies.map(|r| event(r.data)).collect()
        }
    }

    #[test]
    fn a_frame_is_told_as_a_whole_or_not() {
        let mut s = setup(Kind::Pointer(0));
        let first = s.give(3);
        s.inputs.moved(&s.devices, 0, 5, 6).unwrap();
        assert_eq!(s.got(&first), [], "it takes 4 buffers");
        let second = s.give(4);
        s.inputs.button(&s.devices, 0, BTN_LEFT, true).unwrap();
        let expected = [(1, BTN_TOUCH, 1), (1, BTN_LEFT, 1), (0, 0, 0)];
        assert_eq!(s.got(&first), expected);
        s.inputs.scrolled(&s.devices, 0, -CLICK, 0).unwrap();
        let expected = [(2, REL_WHEEL_HI_RES, -CLICK), (2, REL_WHEEL, -1), (0, 0, 0)];
        assert_eq!(s.got(&second), expected);
        // Nobody has such a pointer
        s.inputs.moved(&s.devices, 1, 5, 6).unwrap();
        assert_eq!(s.got(&second[3..]), []);
    }

    #[test]
    fn fine_scrolling_adds_up_to_clicks() {
        let mut wheel = Wheel::default();
        let mut turn = |distance| wheel.turn(distance, REL_WHEEL_HI_RES, REL_WHEEL);
        let fine = |distance| (EV_REL, REL_WHEEL_HI_RES, distance);
        let clicks = |count| (EV_REL, REL_WHEEL, count);
        assert_eq!(turn(70), [fine(70)]);
        assert_eq!(turn(70), [fine(70), clicks(1)]);
        assert_eq!(turn(-110), [fine(-110)], "20 up are forgotten");
        assert_eq!(turn(-250), [fine(-250), clicks(-3)]);
        assert_eq!(turn(0), []);
    }

    #[test]
    fn buffers_do_not_survive_a_reset() {
        let mut s = setup(Kind::Keyboard);
        s.give(1);
        s.inputs.key(&s.devices, 30, true).unwrap();
        s.guest.stop();
        s.guest.start();
        while let Some(event) = s.devices[0].next_event().unwrap() {
            s.inputs.event(0, event);
        }
        let heads = s.give(2);
        s.inputs.key(&s.devices, 30, false).unwrap();
        assert_eq!(s.got(&heads), [(1, 30, 0), (0, 0, 0)]);
        s.give(1);
        s.inputs.key(&s.devices, 0, true).unwrap();
        s.inputs.key(&s.devices, KEY_LAST + 1, true).unwrap();
    }

    #[test]
    fn small_buffers_break_the_queue() {
        let mut s = setup(Kind::Keyboard);
        s.guest.send(EVENTS, &[], &[7]);
        assert!(s.inputs.key(&s.devices, 30, true).is_err());
    }

    #[test]
    fn lights_are_acknowledged() {
        let mut s = setup(Kind::Keyboard);
        let head = s.guest.send(STATUS, &[&[0; 8]], &[]);
        s.inputs.run(&s.devices).unwrap();
        assert_eq!(s.guest.reply(STATUS, head).unwrap().written, 0);
    }
}
