// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::control::Refusal;
use crate::export::Exports;
use crate::renderer::Virgl;
use crate::testing::{FakeRenderer, FakeViewers, State, TEXTURES};
use mkgl::dmabuf::Sharing;
use mkgl::headless::Headless;
use mkvirtio::testing::{Guest, Reply};
use std::cell::RefCell;
use std::sync::Mutex;

struct Setup {
    guest: Guest,
    dev: Device,
    gpu: Gpu,
}

fn header(kind: u32, context: u32) -> Vec<u8> {
    bytes(&[kind, 0, 0, 0, context, 0])
}

impl Setup {
    fn new(viewers: Box<dyn Viewers>, renderer: Box<dyn Renderer>, outputs: usize) -> Setup {
        let gpu = Gpu::new(viewers, renderer, outputs, (800, 600));
        let config = gpu.config();
        let (mut guest, dev) = Guest::new(Gpu::desc("gpu", &config));
        guest.start();
        let mut setup = Setup { guest, dev, gpu };
        setup.pass_events();
        setup
    }

    fn pass_events(&mut self) {
        while let Some(event) = self.dev.next_event().unwrap() {
            self.gpu.event(&self.dev, event).unwrap();
        }
    }

    fn send(&mut self, command: &[u8]) -> u16 {
        // Linux has the header and the rest of a command in different places
        let (header, rest) = command.split_at(command.len().min(HEADER));
        let parts = [header, rest];
        let parts = &parts[..1 + usize::from(!rest.is_empty())];
        let head = self.guest.send(CONTROL, parts, &[2048]);
        self.gpu.run(&self.dev).unwrap();
        head
    }

    fn reply(&mut self, head: u16) -> Option<(u32, Vec<u8>)> {
        let Reply { written, mut data } = self.guest.reply(CONTROL, head)?;
        data.truncate(written as usize);
        Some((u32_at(&data, 0), data.split_off(HEADER)))
    }

    fn ask(&mut self, kind: u32, context: u32, fields: &[u32]) -> (u32, Vec<u8>) {
        let command = [header(kind, context), bytes(fields)].concat();
        let head = self.send(&command);
        self.reply(head).expect("no answer")
    }

    fn done(&mut self, kind: u32, context: u32, fields: &[u32]) {
        assert_eq!(self.ask(kind, context, fields), (OK_NODATA, vec![]));
    }

    fn submit(&mut self, context: u32, words: &[u32]) -> u32 {
        let fields = [&[4 * words.len() as u32, 0], words].concat();
        self.ask(SUBMIT_3D, context, &fields).0
    }

    fn create_context(&mut self, context: u32, capset: u32) -> u32 {
        let fields = [&[4, capset][..], &[0x74736574; 16]].concat();
        self.ask(CTX_CREATE, context, &fields).0
    }
}

fn fakes(outputs: usize) -> (Setup, Rc<State>) {
    let state = Rc::new(State::default());
    let viewers = Box::new(FakeViewers::new(&state));
    let renderer = Box::new(FakeRenderer(state.clone()));
    (Setup::new(viewers, renderer, outputs), state)
}

/// The textures that were shown since the last call
fn shown(state: &State) -> Vec<(usize, u32)> {
    let shown = state.shown.take();
    let texture = |f: Option<Frame>| f.map_or(0, |f| f.texture);
    shown.into_iter().map(|(n, f)| (n, texture(f))).collect()
}

fn code<T: std::fmt::Debug>(result: Result<T, Refusal>) -> i32 {
    result.unwrap_err().code
}

#[test]
fn outputs_come_and_go() {
    let (mut s, _) = fakes(3);
    assert_eq!(s.guest.read_config(), bytes(&[0, 0, 3, 3]));
    let sizes = |s: &mut Setup| {
        let (kind, info) = s.ask(GET_DISPLAY_INFO, 0, &[]);
        assert_eq!((kind, info.len()), (OK_DISPLAY_INFO, 16 * 24));
        let output = |o: &[u8]| (u32_at(o, 8), u32_at(o, 12), u32_at(o, 16));
        let outputs: Vec<_> = info.chunks(24).map(output).collect();
        assert!(outputs[3..].iter().all(|o| *o == (0, 0, 0)));
        outputs[..3].to_vec()
    };
    assert_eq!(sizes(&mut s), [(800, 600, 1), (0, 0, 0), (0, 0, 0)]);

    s.gpu.connect(&s.dev, 2, 1024, 768).unwrap();
    assert_eq!(s.guest.read_config()[..4], [1, 0, 0, 0]);
    assert_eq!(s.guest.config_interrupts(), 1);
    s.guest.write_config(4, &[1, 0, 0, 0]);
    assert_eq!(s.guest.read_config()[..8], [0; 8]);
    assert_eq!(sizes(&mut s), [(800, 600, 1), (0, 0, 0), (1024, 768, 1)]);

    assert_eq!(code(s.gpu.connect(&s.dev, 2, 800, 600)), 1);
    assert_eq!(code(s.gpu.connect(&s.dev, 1, 100, 600)), -32602);
    assert_eq!(code(s.gpu.connect(&s.dev, 3, 800, 600)), -32602);
    assert_eq!(code(s.gpu.disconnect(&s.dev, 1)), 2);
    assert_eq!(code(s.gpu.disconnect(&s.dev, 0)), -32602);
    s.gpu.disconnect(&s.dev, 2).unwrap();
    // The flag may still be there from the time before
    s.gpu.connect(&s.dev, 1, 800, 600).unwrap();
    s.gpu.disconnect(&s.dev, 1).unwrap();
    assert_eq!(s.guest.config_interrupts(), 4);
    assert_eq!(sizes(&mut s)[2], (0, 0, 0));

    let (kind, answer) = s.ask(GET_EDID, 0, &[0, 0]);
    assert_eq!((kind, answer.len()), (OK_EDID, 1032));
    assert_eq!(answer[8..16], [0, 255, 255, 255, 255, 255, 255, 0]);
    assert_eq!(s.ask(GET_EDID, 0, &[1, 0]).0, OK_EDID);
    assert_eq!(s.ask(GET_EDID, 0, &[3, 0]).0, ERR_INVALID_SCANOUT_ID);
}

#[test]
fn capability_sets() {
    let (mut s, _) = fakes(1);
    for (index, expected) in [
        (0, [1, 1, 308, 0]),
        (1, [2, 2, 1000, 0]),
        (2, [30, 1, 4, 0]),
        (3, [0; 4]),
        (u32::MAX, [0; 4]),
    ] {
        let info = s.ask(GET_CAPSET_INFO, 0, &[index, 0]);
        assert_eq!(info, (OK_CAPSET_INFO, bytes(&expected)));
    }
    assert_eq!(s.ask(GET_CAPSET, 0, &[2, 2]), (OK_CAPSET, vec![2; 1000]));
    assert_eq!(s.ask(GET_CAPSET, 0, &[30, 1]), (OK_CAPSET, vec![0; 4]));
    assert_eq!(s.ask(GET_CAPSET, 0, &[3, 0]).0, ERR_INVALID_PARAMETER);
}

#[test]
fn scanouts_are_shown_when_they_are_flushed() {
    let (mut s, state) = fakes(2);
    s.gpu.watch(0).unwrap();
    assert_eq!(shown(&state), [(0, 0)]);
    s.done(RESOURCE_CREATE_2D, 0, &[7, 2, 1600, 600]);
    let right = [800, 0, 800, 600];
    let scanout = |output, resource| [&right[..], &[output, resource]].concat();
    s.done(SET_SCANOUT, 0, &scanout(0, 7));
    assert_eq!(shown(&state), []);
    s.done(RESOURCE_FLUSH, 0, &[0, 0, 1600, 600, 7, 0]);
    let frame = Frame::new(7 + TEXTURES, (1600, 600), false, right);
    assert_eq!(state.shown.take(), [(0, frame)]);
    s.done(RESOURCE_FLUSH, 0, &[0, 0, 1600, 600, 8, 0]);
    s.done(RESOURCE_FLUSH, 0, &[0, 0, 1600, 600, 0, 0]);
    assert_eq!(shown(&state), []);

    assert_eq!(
        s.ask(SET_SCANOUT, 0, &scanout(0, 8)).0,
        ERR_INVALID_RESOURCE_ID
    );
    assert_eq!(
        s.ask(SET_SCANOUT, 0, &scanout(2, 7)).0,
        ERR_INVALID_SCANOUT_ID
    );
    // Not connected
    s.done(SET_SCANOUT, 0, &scanout(1, 7));
    s.done(RESOURCE_FLUSH, 0, &[0, 0, 1600, 600, 7, 0]);
    assert_eq!(shown(&state), [(0, 7 + TEXTURES)]);

    s.done(RESOURCE_UNREF, 0, &[7, 0]);
    assert_eq!(shown(&state), [(0, 0)]);
    assert_eq!(code(s.gpu.capture(0)), 2);
    assert_eq!(s.gpu.frames(), 2);
}

#[test]
fn backings_are_memory_of_the_instance() {
    let (mut s, state) = fakes(1);
    s.done(RESOURCE_CREATE_2D, 0, &[1, 2, 64, 64]);
    let [a, b] = [0, 1].map(|_| s.guest.allocate(&[0; 8192]));
    let entry = |addr: u64, len| [addr as u32, (addr >> 32) as u32, len, 0];
    let attach = |resource, count, entries: &[[u32; 4]]| {
        [&[resource, count], &entries.concat()[..]].concat()
    };
    let both = [entry(a, 8192), entry(b, 4096)];
    s.done(RESOURCE_ATTACH_BACKING, 0, &attach(1, 2, &both));
    assert_eq!(state.backings.borrow()[&1], 2);
    let outside = entry(1 << 40, 4096);
    let wraps = entry(u64::MAX - 100, 4096);
    for bad in [
        attach(1, 3, &both),
        attach(1, 0, &both),
        attach(1, u32::MAX, &both),
        attach(2, 2, &both),
        attach(1, 2, &[both[0], outside]),
        attach(1, 1, &[wraps]),
        attach(1, 1, &[entry(a, 0)]),
    ] {
        let answer = s.ask(RESOURCE_ATTACH_BACKING, 0, &bad).0;
        assert_eq!(answer, ERR_INVALID_PARAMETER, "{bad:?}");
    }
    assert_eq!(state.backings.borrow()[&1], 2);
    s.done(RESOURCE_DETACH_BACKING, 0, &[1, 0]);
    assert!(state.backings.borrow().is_empty());
}

#[test]
fn commands_reach_the_renderer() {
    let (mut s, state) = fakes(1);
    assert_eq!(s.create_context(3, 2), OK_NODATA);
    assert_eq!(s.create_context(0, 2), ERR_INVALID_PARAMETER);
    let fields = [3, 2, 8, 2, 64, 32, 1, 1, 0, 0, 1, 0];
    s.done(RESOURCE_CREATE_3D, 0, &fields);
    s.done(CTX_ATTACH_RESOURCE, 3, &[3, 0]);
    s.done(CTX_DETACH_RESOURCE, 3, &[3, 0]);
    assert!(state.attached.borrow().is_empty());
    let transfer = [1, 2, 3, 4, 5, 6, 7, 1, 3, 8, 9, 10];
    s.done(TRANSFER_TO_HOST_3D, 3, &transfer);
    let expected = Transfer {
        resource: 3,
        context: 3,
        level: 8,
        stride: 9,
        layer_stride: 10,
        area: [1, 2, 3, 4, 5, 6],
        offset: 1 << 32 | 7,
    };
    assert_eq!(state.transfers.take(), [expected]);
    // Linux does not do that itself for what a file has opened
    assert_eq!(state.attached.take(), [(3, 3)]);

    assert_eq!(s.submit(3, &[1, 2, 3]), OK_NODATA);
    assert_eq!(state.submitted.take(), [(3, vec![1, 2, 3])]);
    assert_eq!(s.submit(4, &[1]), ERR_INVALID_PARAMETER);
    for size in [8, 3, u32::MAX] {
        let answer = s.ask(SUBMIT_3D, 3, &[size, 0, 1]).0;
        assert_eq!(answer, ERR_INVALID_PARAMETER);
    }
    assert_eq!(s.ask(0x999, 0, &[]).0, ERR_UNSPEC);
    for short in [&[][..], &header(RESOURCE_CREATE_2D, 0), &[0; 23]] {
        if !short.is_empty() {
            let head = s.send(short);
            assert_eq!(s.reply(head).unwrap().0, ERR_INVALID_PARAMETER);
        }
    }
}

#[test]
fn fences_hold_answers_back() {
    let (mut s, state) = fakes(1);
    let fenced = |fence: u64| {
        let fence = [fence as u32, (fence >> 32) as u32];
        bytes(&[GET_DISPLAY_INFO, FLAG_FENCE, fence[0], fence[1], 0, 0])
    };
    let first = (1 << 32) - 2;
    let heads: Vec<_> = (first..first + 4).map(|f| s.send(&fenced(f))).collect();
    assert_eq!(state.fences.take(), [u32::MAX - 1, u32::MAX, 0, 1]);
    assert!(s.gpu.interval().is_some());
    assert!(heads.iter().all(|h| s.guest.reply(CONTROL, *h).is_none()));
    // The renderer counts with 32 bits
    state.reached.set(Some(0));
    s.gpu.run(&s.dev).unwrap();
    for (head, fence) in heads.iter().zip(first..first + 3) {
        let reply = s.guest.reply(CONTROL, *head).unwrap();
        assert_eq!(reply.data[4..8], [1, 0, 0, 0]);
        assert_eq!(reply.data[8..16], fence.to_le_bytes());
    }
    assert_eq!(s.guest.reply(CONTROL, heads[3]), None);

    // What waits is not answered after a reset
    s.guest.stop();
    s.pass_events();
    assert!(!s.gpu.is_running());
    assert_eq!(s.gpu.interval(), None);
    s.guest.start();
    s.pass_events();
    state.reached.set(Some(1));
    s.done(CTX_DESTROY, 9, &[]);
}

#[test]
fn surfaces_go_to_viewers() {
    let (mut s, state) = fakes(3);
    assert_eq!(s.create_context(5, CAPSET_SURFACES), OK_NODATA);
    assert!(state.contexts.borrow().is_empty());
    for resource in [1, 2] {
        s.done(RESOURCE_CREATE_2D, 0, &[resource, 2, 64, 64]);
    }
    s.done(CTX_ATTACH_RESOURCE, 5, &[1, 0]);
    assert!(state.attached.borrow().is_empty());
    s.gpu.watch(1).unwrap();
    s.gpu.watch(2).unwrap();
    s.gpu.connect(&s.dev, 2, 800, 600).unwrap();
    state.shown.take();
    // 2 is connected, 7 does not exist, 0 has no viewer
    assert_eq!(s.submit(5, &[1, 1, 2, 1, 7, 1, 0, 1]), OK_NODATA);
    assert_eq!(shown(&state), [(1, 1 + TEXTURES)]);
    assert_eq!(s.submit(5, &[1, 9]), ERR_INVALID_RESOURCE_ID);
    assert_eq!(s.submit(5, &[1]), ERR_INVALID_PARAMETER);
    assert_eq!(s.submit(5, &[1, 2, 1, 0]), OK_NODATA);
    assert_eq!(shown(&state), [(1, 2 + TEXTURES), (1, 0)]);

    // The next viewer sees another surface
    assert_eq!(s.submit(5, &[1, 1]), OK_NODATA);
    s.gpu.unwatch(1).unwrap();
    assert_eq!(code(s.gpu.unwatch(1)), 2);
    state.shown.take();
    s.gpu.watch(1).unwrap();
    assert_eq!(code(s.gpu.watch(1)), 1);
    assert_eq!(shown(&state), [(1, 0)]);

    for context in 6..6 + MAX_SURFACE_CONTEXTS as u32 - 1 {
        assert_eq!(s.create_context(context, CAPSET_SURFACES), OK_NODATA);
    }
    assert_eq!(s.create_context(20, CAPSET_SURFACES), ERR_OUT_OF_MEMORY);
    s.done(CTX_DESTROY, 5, &[]);
    assert_eq!(s.create_context(20, CAPSET_SURFACES), OK_NODATA);
    assert_eq!(s.submit(5, &[1, 1]), ERR_INVALID_PARAMETER);
}

#[test]
fn a_reset_leaves_the_viewers_black() {
    let (mut s, state) = fakes(2);
    s.gpu.watch(0).unwrap();
    s.gpu.connect(&s.dev, 1, 800, 600).unwrap();
    s.done(RESOURCE_CREATE_2D, 0, &[1, 2, 800, 600]);
    s.done(SET_SCANOUT, 0, &[0, 0, 800, 600, 0, 1]);
    state.shown.take();
    s.guest.stop();
    s.pass_events();
    assert_eq!(shown(&state), [(0, 0)]);
    assert!(state.resources.borrow().is_empty());
    // These are the daemon's and not the instance's
    let outputs: Vec<_> = s.gpu.outputs().collect();
    assert_eq!(
        outputs,
        [(Some((800, 600)), true), (Some((800, 600)), false)]
    );
    assert_eq!(s.guest.read_config()[..4], [0; 4]);
}

#[derive(Default)]
struct FakePanel(Rc<RefCell<Vec<String>>>);

impl Panel for FakePanel {
    fn present(&mut self, frame: Option<&Frame>) {
        let texture = frame.map_or(0, |f| f.texture);
        self.0.borrow_mut().push(format!("show {texture}"));
    }

    fn forget(&mut self, texture: Option<u32>) {
        self.0.borrow_mut().push(format!("forget {texture:?}"));
    }
}

#[test]
fn viewers_rest_while_there_is_a_panel() {
    let (mut s, state) = fakes(2);
    s.gpu.watch(0).unwrap();
    s.gpu.watch(1).unwrap();
    s.done(RESOURCE_CREATE_2D, 0, &[1, 2, 800, 600]);
    s.done(SET_SCANOUT, 0, &[0, 0, 800, 600, 0, 1]);
    state.shown.take();
    let panel = FakePanel::default();
    let calls = panel.0.clone();
    s.gpu.set_panel(Some(Box::new(panel)));
    s.done(RESOURCE_FLUSH, 0, &[0, 0, 800, 600, 1, 0]);
    s.done(RESOURCE_UNREF, 0, &[1, 0]);
    assert_eq!(shown(&state), []);
    // Another texture may have the name before the panel shows it
    let expected = ["show 1001", "show 1001", "forget Some(1001)", "show 0"];
    assert_eq!(calls.take(), expected);
    s.gpu.set_panel(None);
    assert_eq!(shown(&state), [(0, 0), (1, 0)]);
}

/// xorshift64
fn random(state: &mut u64) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    (*state >> 16) as u32
}

#[test]
fn nonsense_is_answered() {
    let (mut s, state) = fakes(4);
    s.gpu.watch(0).unwrap();
    s.gpu.watch(1).unwrap();
    let addr = s.guest.allocate(&[0; 4096]);
    let kinds: Vec<_> = (0x0ff..0x10d).chain(0x1ff..0x209).collect();
    let r = &mut 0x1234_5678_9abc_def1;
    let mut accepted = 0;
    for round in 0..50000 {
        let kind = kinds[random(r) as usize % kinds.len()];
        let small = |r: &mut u64| match random(r) % 16 {
            0 => random(r),
            1 => u32::MAX,
            _ => random(r) % 6,
        };
        let mut command = bytes(&[kind, random(r) % 2, round, 0, small(r), 0]);
        let count = random(r) % 20;
        let mut fields: Vec<_> = (0..count).map(|_| small(r)).collect();
        if kind == RESOURCE_ATTACH_BACKING && random(r).is_multiple_of(2) {
            let count = 1 + random(r) % 4;
            fields = vec![small(r), count];
            for _ in 0..count {
                fields.extend([
                    addr as u32,
                    (addr >> 32) as u32,
                    small(r).wrapping_add(1),
                    0,
                ]);
            }
        }
        if kind == CTX_CREATE && random(r).is_multiple_of(2) {
            fields.resize(18, 0);
        }
        command.extend(bytes(&fields));
        let cut = random(r) as usize % 8;
        command.truncate(command.len() - cut);
        if command.is_empty() {
            continue;
        }
        let head = s.send(&command);
        state.reached.set(Some(round));
        s.gpu.run(&s.dev).unwrap();
        let (kind, _) = s.reply(head).expect("no answer");
        accepted += u32::from(kind < ERR_UNSPEC);
        state.shown.take();
    }
    assert!(accepted > 10000, "only {accepted} made sense");
}

/// The library has one state for the process
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;

/// Red and green in the row at the top, and blue in all others
fn show_picture(s: &mut Setup) {
    // B8G8R8X8, as the console of Linux
    s.done(RESOURCE_CREATE_2D, 0, &[1, 2, WIDTH, HEIGHT]);
    let mut pixels = vec![[255, 0, 0, 0]; (WIDTH * HEIGHT) as usize];
    pixels[0] = [0, 0, 255, 0];
    pixels[1] = [0, 255, 0, 0];
    let pixels = pixels.concat();
    // In two places, as memory is
    let (first, second) = pixels.split_at(4096);
    let [a, b] = [first, second].map(|p| (s.guest.allocate(p), p.len() as u32));
    let entry = |(addr, len): (u64, u32)| [addr as u32, (addr >> 32) as u32, len, 0];
    let fields = [&[1, 2][..], &entry(a), &entry(b)].concat();
    s.done(RESOURCE_ATTACH_BACKING, 0, &fields);
    s.done(TRANSFER_TO_HOST_2D, 0, &[0, 0, WIDTH, HEIGHT, 0, 0, 1, 0]);
    s.done(SET_SCANOUT, 0, &[0, 0, WIDTH, HEIGHT, 0, 1]);
    s.done(RESOURCE_FLUSH, 0, &[0, 0, WIDTH, HEIGHT, 1, 0]);
}

fn pixel(image: &Image, x: usize, y: usize) -> [u8; 3] {
    let at = 4 * (y * image.width + x);
    image.pixels[at..at + 3].try_into().unwrap()
}

fn check_picture(s: &mut Setup) {
    let image = s.gpu.capture(0).unwrap();
    assert_eq!((image.width, image.height), (320, 240));
    assert_eq!(pixel(&image, 0, 0), [255, 0, 0]);
    assert_eq!(pixel(&image, 1, 0), [0, 255, 0]);
    assert_eq!(pixel(&image, 2, 0), [0, 0, 255]);
    assert_eq!(pixel(&image, 0, 1), [0, 0, 255]);
    assert_eq!(pixel(&image, 319, 239), [0, 0, 255]);
}

/// What a driver sends to fill a texture with a colour, fenced
fn clear(s: &mut Setup, resource: u32, [r, g, b]: [f32; 3]) {
    let command = |code: u32, object: u32, words: &[u32]| {
        let header = code | object << 8 | (words.len() as u32) << 16;
        [&[header], words].concat()
    };
    let words = [
        // A surface, 100 plus the resource, of a B8G8R8X8 texture
        command(1, 8, &[100 + resource, resource, 2, 0, 0]),
        // One colour buffer and no depth buffer
        command(5, 0, &[1, 0, 100 + resource]),
        // The first colour buffer
        command(
            7,
            0,
            &[
                4,
                r.to_bits(),
                g.to_bits(),
                b.to_bits(),
                1f32.to_bits(),
                0,
                0,
                0,
            ],
        ),
    ]
    .concat();
    let fields = [&[4 * words.len() as u32, 0], &words[..]].concat();
    let header = [SUBMIT_3D, FLAG_FENCE, 77, 0, 1, 0];
    let head = s.send(&bytes(&[&header, &fields[..]].concat()));
    for _ in 0..1000 {
        if let Some((kind, _)) = s.reply(head) {
            assert_eq!(kind, OK_NODATA);
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
        s.gpu.run(&s.dev).unwrap();
    }
    panic!("the fence is not reached");
}

fn draw_with_gl(s: &mut Setup, resource: u32) {
    let bind = BIND_RENDER_TARGET | 1 << 3;
    let fields = [resource, 2, 2, bind, 64, 64, 1, 1, 0, 0, 1, 0];
    s.done(RESOURCE_CREATE_3D, 0, &fields);
    s.done(CTX_ATTACH_RESOURCE, 1, &[resource, 0]);
    clear(s, resource, [1.0, 0.0, 1.0]);
}

fn real(contexts: Rc<Headless>) -> Setup {
    let viewers = Box::new(Exports::new(contexts.clone()).unwrap());
    let renderer = Box::new(Virgl::new(contexts).unwrap());
    Setup::new(viewers, renderer, 1)
}

#[test]
fn a_viewer_sees_the_picture() {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    let (Ok(contexts), Ok(viewer)) = (Headless::new(), Headless::new()) else {
        return eprintln!("skipped, there is no GL");
    };
    let mut s = real(Rc::new(contexts));
    show_picture(&mut s);
    s.gpu.watch(0).unwrap();
    let mut frames = s.gpu.exported();
    let Some((0, Some(first))) = frames.pop() else {
        return eprintln!("skipped, this GL exports nothing");
    };
    let flush = |s: &mut Setup| {
        s.done(RESOURCE_FLUSH, 0, &[0, 0, WIDTH, HEIGHT, 1, 0]);
        s.gpu
            .exported()
            .into_iter()
            .map(|(_, f)| f.unwrap().buffer)
            .collect::<Vec<_>>()
    };
    assert_eq!(first.buffer, 1);
    assert_eq!([flush(&mut s), flush(&mut s)], [[2], [3]]);
    assert!(flush(&mut s).is_empty(), "all buffers are with the viewer");
    s.gpu.release(0, 2);
    let late = s.gpu.exported().pop().unwrap().1.unwrap();
    assert_eq!((late.buffer, late.new.is_none()), (2, true));
    s.gpu.release(0, 3);
    assert!(s.gpu.exported().is_empty(), "nothing was skipped since");

    viewer.make_current(null_mut());
    let sharing = Sharing::new().unwrap();
    let texture = sharing.import(viewer.gl(), &first.new.unwrap()).unwrap();
    sharing.wait(first.fence).unwrap();
    let frame = Frame::new(texture, (WIDTH, HEIGHT), true, [0, 0, WIDTH, HEIGHT]);
    let image = viewer.gl().read(&frame.unwrap()).unwrap();
    assert_eq!(pixel(&image, 0, 0), [255, 0, 0]);
    assert_eq!(pixel(&image, 1, 0), [0, 255, 0]);
    assert_eq!(pixel(&image, 319, 239), [0, 0, 255]);
    s.gpu.unwatch(0).unwrap();
    check_picture(&mut s);
}

#[test]
fn the_real_renderer() {
    let _one = ONE_AT_A_TIME.lock().unwrap();
    let contexts = match Headless::new() {
        Ok(contexts) => Rc::new(contexts),
        Err(e) => return eprintln!("skipped, there is no GL: {e}"),
    };
    let mut s = real(contexts);
    let (kind, capabilities) = s.ask(GET_CAPSET, 0, &[2, 2]);
    assert_eq!(kind, OK_CAPSET);
    assert!(capabilities.len() > 308 && capabilities.iter().any(|b| *b != 0));
    show_picture(&mut s);
    check_picture(&mut s);

    assert_eq!(s.create_context(1, 2), OK_NODATA);
    draw_with_gl(&mut s, 2);
    s.done(SET_SCANOUT, 0, &[16, 16, 32, 32, 0, 2]);
    let image = s.gpu.capture(0).unwrap();
    assert_eq!((image.width, image.height), (32, 32));
    assert!(image.pixels.chunks(4).all(|p| p[..3] == [255, 0, 255]));
    assert_eq!(s.submit(1, &[0xffff_ffff, 7]), ERR_INVALID_PARAMETER);

    // All of it is gone after a reset, and can be there again
    s.guest.stop();
    s.pass_events();
    s.guest.start();
    s.pass_events();
    assert_eq!(code(s.gpu.capture(0)), 2);
    show_picture(&mut s);
    check_picture(&mut s);
}

/// On a card that nobody else uses, as in a virtual machine. What is on the
/// screen after each step is for the machine's host to see
#[test]
#[ignore = "takes the screen of the card in MK_GPUD_TEST_CARD"]
fn a_screen() {
    use std::os::fd::AsFd;
    let _one = ONE_AT_A_TIME.lock().unwrap();
    let card = std::env::var("MK_GPUD_TEST_CARD").expect("no card is given");
    // The first to open it is the master
    let mut options = std::fs::File::options();
    let card = options.read(true).write(true).open(card).unwrap();
    let step = |name: &str| {
        println!("SCREEN {name}");
        std::thread::sleep(Duration::from_secs(3));
    };
    let mut s = real(Rc::new(Headless::new().unwrap()));
    show_picture(&mut s);
    let take = |s: &mut Setup| {
        s.gpu.contexts().make_current(null_mut());
        let mut kms = crate::kms::Kms::new(card.as_fd(), s.gpu.contexts().is_gles()).unwrap();
        kms.start().unwrap();
        s.gpu.set_panel(Some(Box::new(kms)));
    };
    take(&mut s);
    step("picture");

    assert_eq!(s.create_context(1, 2), OK_NODATA);
    let show = |s: &mut Setup, resource| {
        s.done(SET_SCANOUT, 0, &[0, 0, 64, 64, 0, resource]);
        s.done(RESOURCE_FLUSH, 0, &[0, 0, 64, 64, resource, 0]);
    };
    draw_with_gl(&mut s, 2);
    draw_with_gl(&mut s, 3);
    let start = std::time::Instant::now();
    for i in 0..120 {
        clear(&mut s, 2 + i % 2, [0.0, (i % 2) as f32, 0.0]);
        show(&mut s, 2 + i % 2);
    }
    println!("120 frames in {:?}", start.elapsed());
    step("green");

    // A new resource, whose texture may have the name of an old one
    s.done(RESOURCE_UNREF, 0, &[3, 0]);
    step("black");
    draw_with_gl(&mut s, 4);
    show(&mut s, 4);
    step("magenta");

    s.gpu.set_panel(None);
    take(&mut s);
    step("magenta again");
    let image = s.gpu.capture(0).unwrap();
    assert!(image.pixels.chunks(4).all(|p| p[..3] == [255, 0, 255]));
}
