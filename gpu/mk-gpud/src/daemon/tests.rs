// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::host_input::Evdev;
use crate::input::{Kind, BTN_LEFT};
use crate::testing::{FakeRenderer, FakeViewers, State, SKIPPED};
use mkvirtio::testing::Guest;
use nix::sys::socket::{connect, recv, send, socket, AddressFamily, MsgFlags};
use nix::sys::socket::{SockFlag, SockType, UnixAddr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

const KEYBOARD: usize = 0;
const GPU: usize = 1;
const POINTER: usize = 2;

struct Setup {
    daemon: Daemon,
    guests: Vec<Guest>,
    devices: Vec<Device>,
    state: Rc<State>,
    path: PathBuf,
    client: OwnedFd,
}

fn client(path: &PathBuf) -> OwnedFd {
    let flags = SockFlag::SOCK_NONBLOCK;
    let client = socket(AddressFamily::Unix, SockType::SeqPacket, flags, None).unwrap();
    connect(client.as_raw_fd(), &UnixAddr::new(path).unwrap()).unwrap();
    client
}

fn read(client: &OwnedFd) -> Option<Value> {
    let mut message = vec![0; 65536];
    let n = recv(client.as_raw_fd(), &mut message, MsgFlags::empty()).ok()?;
    Some(serde_json::from_slice(&message[..n]).unwrap())
}

impl Setup {
    /// Three outputs, the last with no pointer
    fn new(name: &str) -> Setup {
        let state = Rc::new(State::default());
        let viewers = Box::new(FakeViewers::new(&state));
        let renderer = Box::new(FakeRenderer(state.clone()));
        let gpu = Gpu::new(viewers, renderer, 3, (800, 600));
        let mut inputs = Inputs::default();
        inputs.add(KEYBOARD, &Kind::Keyboard);
        inputs.add(POINTER, &Kind::Pointer(1));
        let config = gpu.config();
        let made = [
            Guest::new(Kind::Keyboard.desc("keyboard")),
            Guest::new(Gpu::desc("gpu", &config)),
            Guest::new(Kind::Pointer(1).desc("pointer1")),
        ];
        let (guests, devices) = made.into_iter().unzip();
        let path = std::env::temp_dir().join(format!("mk-gpud-{}-{name}", std::process::id()));
        let server = Server::new(&path).unwrap();
        let host = HostInput::new(vec![193]);
        let daemon = Daemon::new((GPU, gpu), inputs, host, None, server).unwrap();
        let client = client(&path);
        let mut setup = Setup {
            daemon,
            guests,
            devices,
            state,
            path,
            client,
        };
        setup.run();
        assert_eq!(read(&setup.client).unwrap()["method"], "hello");
        setup
    }

    fn start(&mut self) {
        self.guests.iter_mut().for_each(Guest::start);
        self.pass_events();
        self.run();
    }

    fn pass_events(&mut self) {
        for i in 0..self.devices.len() {
            while let Some(event) = self.devices[i].next_event().unwrap() {
                self.daemon.event(&self.devices, i, event);
            }
        }
    }

    fn run(&mut self) {
        self.daemon.run(&self.devices).unwrap();
    }

    fn send(&self, message: Value) {
        let text = message.to_string();
        send(self.client.as_raw_fd(), text.as_bytes(), MsgFlags::empty()).unwrap();
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}));
        self.run();
        let answer = read(&self.client).unwrap();
        assert_eq!(
            (&answer["jsonrpc"], &answer["id"]),
            (&"2.0".into(), &7.into())
        );
        match &answer["error"] {
            Value::Null => answer["result"].clone(),
            error => error["code"].clone(),
        }
    }

    fn event(&self) -> Option<(String, Value)> {
        let event = read(&self.client)?;
        assert!(event.get("id").is_none());
        Some((event["method"].as_str()?.into(), event["params"].clone()))
    }
}

#[test]
fn a_client_watches_an_output() {
    let mut s = Setup::new("watch");
    let one = json!({"output": 1});
    assert_eq!(s.ask("output.watch", one.clone()), json!({}));
    let black = Some(("output.frame".into(), one.clone()));
    assert_eq!(s.event(), black);
    assert_eq!(s.ask("output.watch", one.clone()), 1);
    assert_eq!(s.ask("output.watch", json!({"output": 3})), -32602);
    let expected = json!({
        "running": false,
        "screen": false,
        "frames": 0,
        "outputs": [
            {"output": 0, "watched": false, "connected": true, "width": 800, "height": 600},
            {"output": 1, "watched": true, "connected": false},
            {"output": 2, "watched": false, "connected": false},
        ],
    });
    assert_eq!(s.ask("status", json!({})), expected);

    let release = |output, buffer| json!({"output": output, "buffer": buffer});
    assert_eq!(s.ask("output.release", release(1, 5)), json!({}));
    assert_eq!(s.event(), None);
    assert_eq!(s.ask("output.release", release(1, SKIPPED)), json!({}));
    assert_eq!(s.event(), black);
    assert_eq!(s.ask("output.release", release(0, SKIPPED)), 2);

    assert_eq!(s.ask("output.unwatch", one.clone()), json!({}));
    assert_eq!(s.ask("output.unwatch", one), 2);
}

#[test]
fn an_output_is_free_when_its_viewer_is_gone() {
    let mut s = Setup::new("viewers");
    let output = |n| json!({"output": n});
    let watched = |s: &Setup| s.state.watched.borrow().iter().copied().collect::<Vec<_>>();
    s.ask("output.watch", output(1));
    s.event();
    s.ask("output.watch", output(2));
    s.event();
    let size = json!({"output": 1, "width": 1024, "height": 768});
    assert_eq!(s.ask("output.connect", size), json!({}));

    let first = std::mem::replace(&mut s.client, client(&s.path));
    s.run();
    assert_eq!(s.event().unwrap().0, "hello");
    assert_eq!(s.ask("output.watch", output(0)), json!({}));
    let release = json!({"output": 1, "buffer": SKIPPED});
    s.event();
    assert_eq!(s.ask("output.release", release), 2, "it is not the viewer");
    assert_eq!(watched(&s), [0, 1, 2]);
    drop(first);
    s.run();
    assert_eq!(watched(&s), [0]);

    // Started again after a crash, a program gets its output at once
    s.client = client(&s.path);
    s.send(json!({"jsonrpc": "2.0", "method": "output.watch", "params": output(0)}));
    s.run();
    assert_eq!(watched(&s), [0]);
    let status = s.daemon.status();
    assert_eq!(status["outputs"][1]["connected"], true);
}

#[test]
fn a_client_sees_the_instance() {
    let mut s = Setup::new("instance");
    s.start();
    assert_eq!(s.event(), Some(("instance.started".into(), json!({}))));
    assert_eq!(s.ask("status", json!({}))["running"], true);
    let output = json!({"output": 1, "width": 1024, "height": 768});
    assert_eq!(s.ask("output.connect", output.clone()), json!({}));
    assert_eq!(s.ask("output.connect", output), 1);
    assert_eq!(s.guests[GPU].config_interrupts(), 1);
    assert_eq!(s.ask("output.capture", json!({"output": 1})), 2);
    assert_eq!(s.ask("output.disconnect", json!({"output": 1})), json!({}));
    assert_eq!(s.ask("output.disconnect", json!({"output": 1})), 2);
    assert_eq!(s.ask("output.disconnect", json!({"output": 0})), -32602);
    assert_eq!(s.ask("screen.take", json!({})), 3);
    assert_eq!(s.ask("screen.release", json!({})), 1);
    s.guests[GPU].stop();
    s.pass_events();
    assert_eq!(s.event(), Some(("instance.stopped".into(), json!({}))));
}

#[test]
fn requests_without_an_id_are_executed_in_silence() {
    let mut s = Setup::new("silence");
    for method in ["output.connect", "output.fly"] {
        let params = json!({"output": 1, "width": 800, "height": 600});
        s.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }
    s.run();
    assert_eq!(s.daemon.status()["outputs"][1]["connected"], true);
    assert_eq!(read(&s.client), None);
}

#[test]
fn input_reaches_the_instance() {
    let mut s = Setup::new("input");
    s.start();
    let events = |s: &mut Setup, guest: usize, heads: Vec<u16>| {
        let replies = heads.iter().map_while(|h| s.guests[guest].reply(0, *h));
        let event = |d: Vec<u8>| {
            let u16_at = |at| u16::from_le_bytes([d[at], d[at + 1]]);
            (u16_at(0), u16_at(2), d[4])
        };
        replies.map(|r| event(r.data)).collect::<Vec<_>>()
    };
    let give = |s: &mut Setup, guest: usize| -> Vec<u16> {
        (0..8).map(|_| s.guests[guest].send(0, &[], &[8])).collect()
    };
    s.event();
    let heads = give(&mut s, KEYBOARD);
    let key = json!({"code": 30, "pressed": true});
    assert_eq!(s.ask("input.key", key), json!({}));
    let key = json!({"code": 30, "pressed": false});
    assert_eq!(s.ask("input.key", key), json!({}));
    let expected = [(1, 30, 1), (0, 0, 0), (1, 30, 0), (0, 0, 0)];
    assert_eq!(events(&mut s, KEYBOARD, heads), expected);

    let heads = give(&mut s, POINTER);
    let button = |output| json!({"output": output, "code": BTN_LEFT, "pressed": true});
    assert_eq!(s.ask("input.button", button(1)), json!({}));
    assert_eq!(s.ask("input.button", button(2)), 3);
    let scroll = json!({"output": 1, "vertical": 2});
    assert_eq!(s.ask("input.scroll", scroll), json!({}));
    let to = json!({"output": 1, "x": 5, "y": 6});
    assert_eq!(s.ask("input.move", to), json!({}));
    let got = events(&mut s, POINTER, heads.clone());
    // The four of the move do not fit any more
    assert_eq!(got.len(), 6);
    assert_eq!(got[3..], [(2, 11, 240), (2, 8, 2), (0, 0, 0)]);

    // Two buffers are left
    let heads = [&heads[6..], &give(&mut s, POINTER)].concat();
    let fine = json!({"output": 1, "vertical": 30, "fine": true});
    assert_eq!(s.ask("input.scroll", fine), json!({}));
    assert_eq!(s.ask("input.leave", json!({"output": 1})), json!({}));
    assert_eq!(s.ask("input.leave", json!({"output": 2})), 3);
    let expected = [(2, 11, 30), (0, 0, 0), (1, 0x146, 0), (0, 0, 0)];
    assert_eq!(events(&mut s, POINTER, heads)[..], expected);
}

#[test]
fn a_capture_can_be_mapped_but_not_changed() {
    let image = Image {
        width: 2,
        height: 1,
        pixels: vec![1, 2, 3, 4, 5, 6, 7, 8],
    };
    let mut file = image_file(&image).unwrap();
    assert!(file.write(&[0]).is_err());
    assert!(file.set_len(4).is_err());
    assert!(fcntl(&file, FcntlArg::F_ADD_SEALS(SealFlag::empty())).is_err());
    let mut pixels = [0; 9];
    let read = std::os::unix::fs::FileExt::read_at(&file, &mut pixels, 0);
    assert_eq!((read.unwrap(), &pixels[..8]), (8, &image.pixels[..]));
}

#[test]
fn the_screen_keys_are_told() {
    let mut s = Setup::new("keys");
    let (reader, mut writer) = io::pipe().unwrap();
    let evdev = Evdev::new(File::from(OwnedFd::from(reader))).unwrap();
    s.daemon.host_input.add(Arc::new(evdev), None);
    let mut event = [0; 24];
    event[16] = 1;
    event[18] = 193;
    event[20] = 1;
    writer.write_all(&event).unwrap();
    assert_eq!(s.daemon.wake_fds().len(), 4);
    s.run();
    assert_eq!(s.event(), Some(("screen.requested".into(), json!({}))));
    drop(writer);
    s.run();
    assert_eq!(s.daemon.wake_fds().len(), 3);
}
