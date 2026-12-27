// SPDX-License-Identifier: Apache-2.0
//! The virtio-gpu device: its commands become calls of the renderer, and what
//! it shows goes to viewers or onto the screen

use mkgl::gl::{Frame, Image};
use mkgl::headless::Contexts;
use mkvirtio::{Chain, Device, DeviceDesc, DeviceQueue, Event};
use mkvirtio::{F_EVENT_IDX, F_INDIRECT_DESC};
use std::io;
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::Duration;

use crate::control::Refusal;
use crate::edid::{self, edid};
use crate::export::{Exported, Viewers};
use crate::renderer::{Refused, Renderer, ResourceDesc, Transfer};

const VIRTIO_ID_GPU: u32 = 16;
const F_VIRGL: u64 = 1 << 0;
const F_EDID: u64 = 1 << 1;
const F_CONTEXT_INIT: u64 = 1 << 4;

const CONTROL: usize = 0;
const CURSOR: usize = 1;

const GET_DISPLAY_INFO: u32 = 0x100;
const RESOURCE_CREATE_2D: u32 = 0x101;
const RESOURCE_UNREF: u32 = 0x102;
const SET_SCANOUT: u32 = 0x103;
const RESOURCE_FLUSH: u32 = 0x104;
const TRANSFER_TO_HOST_2D: u32 = 0x105;
const RESOURCE_ATTACH_BACKING: u32 = 0x106;
const RESOURCE_DETACH_BACKING: u32 = 0x107;
const GET_CAPSET_INFO: u32 = 0x108;
const GET_CAPSET: u32 = 0x109;
const GET_EDID: u32 = 0x10a;
const CTX_CREATE: u32 = 0x200;
const CTX_DESTROY: u32 = 0x201;
const CTX_ATTACH_RESOURCE: u32 = 0x202;
const CTX_DETACH_RESOURCE: u32 = 0x203;
const RESOURCE_CREATE_3D: u32 = 0x204;
const TRANSFER_TO_HOST_3D: u32 = 0x205;
const TRANSFER_FROM_HOST_3D: u32 = 0x206;
const SUBMIT_3D: u32 = 0x207;

const OK_NODATA: u32 = 0x1100;
const OK_DISPLAY_INFO: u32 = 0x1101;
const OK_CAPSET_INFO: u32 = 0x1102;
const OK_CAPSET: u32 = 0x1103;
const OK_EDID: u32 = 0x1104;
const ERR_UNSPEC: u32 = 0x1200;
const ERR_OUT_OF_MEMORY: u32 = 0x1201;
const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const ERR_INVALID_PARAMETER: u32 = 0x1205;

const FLAG_FENCE: u32 = 1;
/// struct virtio_gpu_ctrl_hdr, in front of commands and answers
const HEADER: usize = 24;
const MAX_COMMAND: usize = 4 << 20;
const MAX_BACKING: usize = 16384;
/// In the answer to GET_DISPLAY_INFO
const MAX_SCANOUTS: usize = 16;

// As Gallium and virgl have them, for resources of the 2D commands
const PIPE_TEXTURE_2D: u32 = 2;
const BIND_RENDER_TARGET: u32 = 1 << 1;
const FLAG_Y_0_TOP: u32 = 1 << 0;

/// The capability sets of virgl
const CAPSET_VIRGL: u32 = 1;
const CAPSET_VIRGL2: u32 = 2;
/// A context of this one is not the renderer's: it gives surfaces to viewers, see PROTOCOL.md. The number is a low one because Linux keeps a mask of them
/// in an int
const CAPSET_SURFACES: u32 = 30;
const CAPSET_MASK: u32 = 0xff;
const MAX_SURFACE_CONTEXTS: usize = 4;

const CONFIG_EVENT_DISPLAY: u8 = 1;

/// How long it takes at most to see that a fence was reached
const FENCE_INTERVAL: Duration = Duration::from_millis(5);

/// Of an output. The height is also limited by the EDID
pub const MIN_SIZE: (u32, u32) = (320, 240);
pub const MAX_SIZE: (u32, u32) = (3840, 2160);

pub fn size_is_valid(width: u32, height: u32) -> bool {
    (MIN_SIZE.0..=MAX_SIZE.0).contains(&width) && (MIN_SIZE.1..=MAX_SIZE.1).contains(&height)
}

/// Another way to show output 0: the screen of the machine
pub trait Panel {
    /// The display's own context is current, and is it again afterwards
    fn present(&mut self, frame: Option<&Frame>);
    /// A texture is gone, or all of them. Another one may get its name
    fn forget(&mut self, texture: Option<u32>);
}

/// An output of the device, and what a viewer sees of it
#[derive(Default)]
struct Slot {
    connected: Option<(u32, u32)>,
    watched: bool,
    /// 0 for nothing
    resource: u32,
    /// x, y, width and height, if it is not all of the resource
    area: Option<[u32; 4]>,
}

/// A command whose answer waits for the renderer
struct Pending {
    chain: Chain,
    fence: u32,
    answer: Vec<u8>,
}

pub struct Gpu {
    viewers: Box<dyn Viewers>,
    contexts: Rc<dyn Contexts>,
    renderer: Box<dyn Renderer>,
    panel: Option<Box<dyn Panel>>,
    slots: Vec<Slot>,
    surface_contexts: Vec<u32>,
    pending: Vec<Pending>,
    running: bool,
    frames: u64,
}

struct Header {
    kind: u32,
    flags: u32,
    fence: u64,
    context: u32,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// What an answer consists of after its header, and the type for there
type Answer = Result<(u32, Vec<u8>), u32>;

const DONE: Answer = Ok((OK_NODATA, Vec::new()));

/// The fields of a command after its header
fn fields<const N: usize>(command: &[u8]) -> Result<[u32; N], u32> {
    let bytes = command.get(HEADER..HEADER + 4 * N);
    let bytes = bytes.ok_or(ERR_INVALID_PARAMETER)?;
    Ok(std::array::from_fn(|i| u32_at(bytes, 4 * i)))
}

fn bytes(fields: &[u32]) -> Vec<u8> {
    fields.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn invalid(_: Refused) -> u32 {
    ERR_INVALID_PARAMETER
}

fn u64_from([low, high]: [u32; 2]) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

impl Gpu {
    /// With output 0 connected at a size, and more that are not
    pub fn new(
        viewers: Box<dyn Viewers>,
        renderer: Box<dyn Renderer>,
        outputs: usize,
        size: (u32, u32),
    ) -> Gpu {
        assert!((1..=MAX_SCANOUTS).contains(&outputs));
        let mut slots: Vec<_> = (0..outputs).map(|_| Slot::default()).collect();
        slots[0].connected = Some(size);
        Gpu {
            contexts: viewers.contexts(),
            viewers,
            renderer,
            panel: None,
            slots,
            surface_contexts: Vec::new(),
            pending: Vec::new(),
            running: false,
            frames: 0,
        }
    }

    fn virgl_capsets(&self) -> u32 {
        match self.renderer.capabilities(CAPSET_VIRGL2).1 {
            0 => CAPSET_VIRGL,
            _ => CAPSET_VIRGL2,
        }
    }

    /// struct virtio_gpu_config
    pub fn config(&self) -> Vec<u8> {
        bytes(&[0, 0, self.slots.len() as u32, self.virgl_capsets() + 1])
    }

    pub fn desc<'a>(name: &'a str, config: &'a [u8]) -> DeviceDesc<'a> {
        DeviceDesc {
            name,
            device_id: VIRTIO_ID_GPU,
            features: F_VIRGL | F_EDID | F_CONTEXT_INIT | F_EVENT_IDX | F_INDIRECT_DESC,
            num_queues: 2,
            queue_size: 256,
            config,
            // The driver writes what it has seen of events_read to events_clear
            on_config_write: Some(Box::new(|config| {
                for i in 0..4 {
                    config[i] &= !config[i + 4];
                    config[i + 4] = 0;
                }
            })),
        }
    }

    pub fn event(&mut self, dev: &Device, event: Event) -> io::Result<()> {
        self.running = event == Event::Started;
        if self.running {
            return Ok(());
        }
        self.pending.clear();
        self.surface_contexts.clear();
        self.renderer.reset();
        if let Some(panel) = &mut self.panel {
            panel.forget(None);
        }
        for n in 0..self.slots.len() {
            self.put(n, 0, None);
        }
        dev.update_config(|config| config[..4].fill(0))
    }

    /// An error means that the driver has broken a queue
    pub fn run(&mut self, dev: &Device) -> io::Result<()> {
        if let Some(queue) = dev.queue(CONTROL) {
            while let Some(chain) = queue.pop()? {
                self.command(dev, &queue, chain);
            }
            self.answer_pending(&queue);
        }
        if let Some(queue) = dev.queue(CURSOR) {
            // There is none: the driver was not told of a size for it
            while let Some(chain) = queue.pop()? {
                queue.push(&chain, 0);
                queue.notify();
            }
        }
        Ok(())
    }

    /// When run() is to be called even if nothing has happened
    pub fn interval(&self) -> Option<Duration> {
        (!self.pending.is_empty()).then_some(FENCE_INTERVAL)
    }

    fn answer_pending(&mut self, queue: &DeviceQueue) {
        if self.pending.is_empty() {
            return;
        }
        let Some(reached) = self.renderer.reached_fence() else {
            return;
        };
        // They count on beyond what the renderer's have room for
        let is_reached = |p: &mut Pending| reached.wrapping_sub(p.fence) as i32 >= 0;
        for p in self.pending.extract_if(.., is_reached) {
            respond(queue, &p.chain, &p.answer);
        }
    }

    fn command(&mut self, dev: &Device, queue: &DeviceQueue, chain: Chain) {
        let length = chain.readable_len();
        // A copy, which the driver cannot change any more
        let command = match length <= MAX_COMMAND {
            true => chain.read(0, length),
            false => Vec::new(),
        };
        if command.len() < HEADER {
            return respond(queue, &chain, &answer(None, ERR_INVALID_PARAMETER, &[]));
        }
        let header = Header {
            kind: u32_at(&command, 0),
            flags: u32_at(&command, 4),
            fence: u64_from([u32_at(&command, 8), u32_at(&command, 12)]),
            context: u32_at(&command, 16),
        };
        let result = self.execute(dev, &header, &command);
        let fenced = (header.flags & FLAG_FENCE != 0).then_some(&header);
        let (kind, data) = match result {
            Ok((kind, data)) => (kind, data),
            Err(error) => return respond(queue, &chain, &answer(fenced, error, &[])),
        };
        let answer = answer(fenced, kind, &data);
        if fenced.is_some() {
            let fence = header.fence as u32;
            if self.renderer.create_fence(fence, header.context).is_ok() {
                self.pending.push(Pending {
                    chain,
                    fence,
                    answer,
                });
                return;
            }
        }
        respond(queue, &chain, &answer);
    }

    fn execute(&mut self, dev: &Device, header: &Header, command: &[u8]) -> Answer {
        let context = header.context;
        let has_surfaces = self.surface_contexts.contains(&context);
        match header.kind {
            GET_DISPLAY_INFO => Ok((OK_DISPLAY_INFO, self.display_info())),
            GET_EDID => {
                let [output, _] = fields(command)?;
                let slot = self.slots.get(output as usize);
                // Linux asks about all of them, connected or not
                let slot = slot.ok_or(ERR_INVALID_SCANOUT_ID)?;
                let (w, h) = slot.connected.unwrap_or(MIN_SIZE);
                // struct virtio_gpu_resp_edid has room for more
                let mut data = bytes(&[edid::SIZE as u32, 0]);
                data.extend(edid(output as usize, w, h));
                data.resize(8 + 1024, 0);
                Ok((OK_EDID, data))
            }
            GET_CAPSET_INFO => {
                let [index, _] = fields(command)?;
                // Those of virgl have the numbers 1 and 2
                let virgl = self.virgl_capsets();
                let (id, version, size) = match index {
                    i if i < virgl => {
                        let (version, size) = self.renderer.capabilities(i + 1);
                        (i + 1, version, size)
                    }
                    i if i == virgl => (CAPSET_SURFACES, 1, 4),
                    _ => (0, 0, 0),
                };
                Ok((OK_CAPSET_INFO, bytes(&[id, version, size, 0])))
            }
            GET_CAPSET => {
                let data = match fields(command)? {
                    [CAPSET_SURFACES, _] => vec![0; 4],
                    [id, version] => self.renderer.read_capabilities(id, version),
                };
                match data.is_empty() {
                    true => Err(ERR_INVALID_PARAMETER),
                    false => Ok((OK_CAPSET, data)),
                }
            }
            RESOURCE_CREATE_2D => {
                let [id, format, width, height] = fields(command)?;
                self.create_resource(&ResourceDesc {
                    id,
                    target: PIPE_TEXTURE_2D,
                    format,
                    bind: BIND_RENDER_TARGET,
                    width,
                    height,
                    depth: 1,
                    array_size: 1,
                    flags: FLAG_Y_0_TOP,
                    ..Default::default()
                })
            }
            RESOURCE_CREATE_3D => {
                let [id, target, format, bind, width, height, depth, array_size, last_level, samples, flags, _] =
                    fields(command)?;
                self.create_resource(&ResourceDesc {
                    id,
                    target,
                    format,
                    bind,
                    width,
                    height,
                    depth,
                    array_size,
                    last_level,
                    samples,
                    flags,
                })
            }
            RESOURCE_UNREF => {
                let [resource, _] = fields(command)?;
                if let Some(panel) = &mut self.panel {
                    if let Some(texture) = self.renderer.texture(resource) {
                        panel.forget(Some(texture.name));
                    }
                }
                self.renderer.destroy_resource(resource);
                for n in self.showing(resource) {
                    self.put(n, 0, None);
                }
                DONE
            }
            RESOURCE_ATTACH_BACKING => self.attach_backing(dev, command),
            RESOURCE_DETACH_BACKING => {
                let [resource, _] = fields(command)?;
                self.renderer.detach_backing(resource);
                DONE
            }
            SET_SCANOUT => self.set_scanout(command),
            RESOURCE_FLUSH => {
                let [_, _, _, _, resource, _] = fields(command)?;
                for n in self.showing(resource) {
                    self.show(n);
                }
                DONE
            }
            TRANSFER_TO_HOST_2D => {
                let [x, y, width, height, low, high, resource, _] = fields(command)?;
                let transfer = Transfer {
                    resource,
                    area: [x, y, 0, width, height, 1],
                    offset: u64_from([low, high]),
                    ..Default::default()
                };
                self.renderer.write(&transfer).map_err(invalid)?;
                DONE
            }
            kind @ (TRANSFER_TO_HOST_3D | TRANSFER_FROM_HOST_3D) => {
                let [x, y, z, w, h, d, low, high, resource, level, stride, layer_stride] =
                    fields(command)?;
                // With F_CONTEXT_INIT Linux makes the context of a file at its
                // first command. It never attaches what the file has opened
                // before that, such as a buffer to draw into with the CPU
                if context != 0 {
                    self.renderer.attach_resource(context, resource);
                }
                let transfer = Transfer {
                    resource,
                    context,
                    level,
                    stride,
                    layer_stride,
                    area: [x, y, z, w, h, d],
                    offset: u64_from([low, high]),
                };
                let result = match kind {
                    TRANSFER_TO_HOST_3D => self.renderer.write(&transfer),
                    _ => self.renderer.read(&transfer),
                };
                result.map_err(invalid)?;
                DONE
            }
            CTX_CREATE => self.create_context(context, command),
            CTX_DESTROY => {
                match has_surfaces {
                    true => self.surface_contexts.retain(|c| *c != context),
                    false => self.renderer.destroy_context(context),
                }
                DONE
            }
            CTX_ATTACH_RESOURCE | CTX_DETACH_RESOURCE if has_surfaces => DONE,
            CTX_ATTACH_RESOURCE => {
                let [resource, _] = fields(command)?;
                self.renderer.attach_resource(context, resource);
                DONE
            }
            CTX_DETACH_RESOURCE => {
                let [resource, _] = fields(command)?;
                self.renderer.detach_resource(context, resource);
                DONE
            }
            SUBMIT_3D => {
                let [size, _] = fields(command)?;
                let words = command[HEADER + 8..].get(..size as usize);
                let words = words.filter(|w| w.len().is_multiple_of(4));
                let words = words.ok_or(ERR_INVALID_PARAMETER)?.chunks_exact(4);
                let mut words: Vec<_> = words.map(|w| u32_at(w, 0)).collect();
                match has_surfaces {
                    true => self.show_surfaces(&words),
                    false => {
                        let submitted = self.renderer.submit(context, &mut words);
                        submitted.map_err(invalid)?;
                        DONE
                    }
                }
            }
            _ => Err(ERR_UNSPEC),
        }
    }

    fn create_resource(&mut self, desc: &ResourceDesc) -> Answer {
        if desc.id == 0 {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        self.renderer.create_resource(desc).map_err(invalid)?;
        DONE
    }

    fn attach_backing(&mut self, dev: &Device, command: &[u8]) -> Answer {
        let [resource, count] = fields(command)?;
        let entries = command[HEADER + 8..].chunks_exact(16);
        let count = count as usize;
        if !(1..=MAX_BACKING).contains(&count) || count > entries.len() {
            return Err(ERR_INVALID_PARAMETER);
        }
        // struct virtio_gpu_mem_entry
        let buffers = entries.take(count).map(|e| {
            let addr = u64_from([u32_at(e, 0), u32_at(e, 4)]);
            dev.translate(addr, u32_at(e, 8).into())
        });
        let buffers: Option<Vec<_>> = buffers.collect();
        let buffers = buffers.ok_or(ERR_INVALID_PARAMETER)?;
        let attached = self.renderer.attach_backing(resource, buffers);
        attached.map_err(invalid)?;
        DONE
    }

    fn set_scanout(&mut self, command: &[u8]) -> Answer {
        let [x, y, width, height, output, resource] = fields(command)?;
        let n = output as usize;
        let slot = self.slots.get_mut(n).ok_or(ERR_INVALID_SCANOUT_ID)?;
        if resource != 0 && self.renderer.texture(resource).is_none() {
            return Err(ERR_INVALID_RESOURCE_ID);
        }
        // A driver that has not noticed yet that it was disconnected
        if slot.connected.is_none() {
            return DONE;
        }
        // The flush that follows shows it. Shown here as well, each frame would
        // wait for the screen twice
        match resource {
            0 => self.put(n, 0, None),
            _ => (slot.resource, slot.area) = (resource, Some([x, y, width, height])),
        }
        DONE
    }

    fn create_context(&mut self, context: u32, command: &[u8]) -> Answer {
        let [length, init] = fields(command)?;
        let name = command.get(HEADER + 8..HEADER + 8 + 64);
        let name = name.and_then(|n| n.get(..length as usize));
        let name = name.filter(|_| context != 0).ok_or(ERR_INVALID_PARAMETER)?;
        if init & CAPSET_MASK == CAPSET_SURFACES {
            if self.surface_contexts.len() == MAX_SURFACE_CONTEXTS {
                return Err(ERR_OUT_OF_MEMORY);
            }
            self.surface_contexts.push(context);
            return DONE;
        }
        let created = self.renderer.create_context(context, name);
        // It leaves the new one current, and still takes the one before for
        // that, whose next commands would go into the new one
        self.renderer.forget_current();
        created.map_err(invalid)?;
        DONE
    }

    /// struct virtio_gpu_resp_display_info
    fn display_info(&self) -> Vec<u8> {
        let mut info = Vec::new();
        for slot in &self.slots {
            let (w, h) = slot.connected.unwrap_or_default();
            info.extend([0, 0, w, h, slot.connected.is_some().into(), 0]);
        }
        info.resize(6 * MAX_SCANOUTS, 0);
        bytes(&info)
    }

    /// Pairs of an output and the resource its viewer sees from now on
    fn show_surfaces(&mut self, pairs: &[u32]) -> Answer {
        if !pairs.len().is_multiple_of(2) {
            return Err(ERR_INVALID_PARAMETER);
        }
        for pair in pairs.chunks_exact(2) {
            let (n, resource) = (pair[0] as usize, pair[1]);
            // The viewer may have gone a moment ago
            let takes_surfaces = |s: &Slot| s.watched && s.connected.is_none();
            if !self.slots.get(n).is_some_and(takes_surfaces) {
                continue;
            }
            if resource != 0 && self.renderer.texture(resource).is_none() {
                return Err(ERR_INVALID_RESOURCE_ID);
            }
            self.put(n, resource, None);
        }
        DONE
    }

    /// The outputs that show a resource
    fn showing(&self, resource: u32) -> Vec<usize> {
        let shows = |n: &usize| resource != 0 && self.slots[*n].resource == resource;
        (0..self.slots.len()).filter(shows).collect()
    }

    fn put(&mut self, n: usize, resource: u32, area: Option<[u32; 4]>) {
        let slot = &mut self.slots[n];
        (slot.resource, slot.area) = (resource, area);
        self.show(n);
    }

    fn frame(&self, n: usize) -> Option<Frame> {
        let slot = &self.slots[n];
        let texture = self.renderer.texture(slot.resource)?;
        let (w, h) = texture.size;
        let area = slot.area.unwrap_or([0, 0, w, h]);
        let frame = Frame::new(texture.name, (w, h), texture.first_row_at_bottom, area);
        frame.filter(|_| texture.name != 0)
    }

    /// Make the display's own context current. What others have drawn must have
    /// reached the GL before that
    fn enter(&self) {
        self.contexts.gl().flush();
        self.contexts.make_current(null_mut());
    }

    /// Show again what is there. While the screen is ours the viewers rest: a
    /// desktop without a screen may be frozen, and they with it
    pub fn show(&mut self, n: usize) {
        let frame = self.frame(n);
        self.frames += u64::from(frame.is_some());
        let on_panel = self.panel.is_some();
        if on_panel && n != 0 || !on_panel && !self.slots[n].watched {
            return;
        }
        self.enter();
        match &mut self.panel {
            Some(panel) => panel.present(frame.as_ref()),
            None => self.viewers.show(n, frame.as_ref()),
        }
        self.renderer.forget_current();
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The size of each if it is connected, and whether it has a viewer
    pub fn outputs(&self) -> impl Iterator<Item = (Option<(u32, u32)>, bool)> + '_ {
        self.slots.iter().map(|s| (s.connected, s.watched))
    }

    fn slot(&mut self, n: usize) -> Result<&mut Slot, Refusal> {
        let no_such = || Refusal::invalid(format!("there is no output {n}"));
        self.slots.get_mut(n).ok_or_else(no_such)
    }

    fn outputs_changed(&mut self, dev: &Device, n: usize) -> Result<(), Refusal> {
        self.put(n, 0, None);
        let told = dev.update_config(|config| config[0] |= CONFIG_EVENT_DISPLAY);
        told.map_err(Refusal::failed)
    }

    pub fn connect(
        &mut self,
        dev: &Device,
        n: usize,
        width: u32,
        height: u32,
    ) -> Result<(), Refusal> {
        let slot = self.slot(n)?;
        if !size_is_valid(width, height) {
            return Err(Refusal::invalid("no size for an output"));
        }
        if slot.connected.is_some() {
            return Err(Refusal::already("the output is connected"));
        }
        slot.connected = Some((width, height));
        self.outputs_changed(dev, n)
    }

    pub fn disconnect(&mut self, dev: &Device, n: usize) -> Result<(), Refusal> {
        let slot = self.slot(n)?;
        if n == 0 {
            return Err(Refusal::invalid("output 0 is always connected"));
        }
        if slot.connected.take().is_none() {
            return Err(Refusal::absent("the output is not connected"));
        }
        self.outputs_changed(dev, n)
    }

    pub fn capture(&mut self, n: usize) -> Result<Image, Refusal> {
        self.slot(n)?;
        let nothing = || Refusal::absent("the output shows nothing");
        let frame = self.frame(n).ok_or_else(nothing)?;
        self.enter();
        let image = self.contexts.gl().read(&frame);
        self.renderer.forget_current();
        image.map_err(Refusal::failed)
    }

    /// Let a viewer see the output, or the surface with its number
    pub fn watch(&mut self, n: usize) -> Result<(), Refusal> {
        if self.slot(n)?.watched {
            return Err(Refusal::already("the output has a viewer"));
        }
        self.enter();
        let added = self.viewers.add(n);
        self.renderer.forget_current();
        added.map_err(Refusal::failed)?;
        self.slots[n].watched = true;
        self.show(n);
        Ok(())
    }

    pub fn unwatch(&mut self, n: usize) -> Result<(), Refusal> {
        if !self.slot(n)?.watched {
            return Err(Refusal::absent("the output has no viewer"));
        }
        self.enter();
        self.viewers.remove(n);
        self.renderer.forget_current();
        let slot = &mut self.slots[n];
        slot.watched = false;
        if slot.connected.is_none() {
            // The next viewer sees another surface
            slot.resource = 0;
        }
        Ok(())
    }

    /// The viewer reads a buffer no more
    pub fn release(&mut self, n: usize, buffer: u32) {
        if self.viewers.release(n, buffer) {
            self.show(n);
        }
    }

    pub fn exported(&mut self) -> Vec<(usize, Option<Exported>)> {
        self.viewers.frames()
    }

    pub fn contexts(&self) -> &Rc<dyn Contexts> {
        &self.contexts
    }

    /// Show output 0 on the screen, or everything to viewers again
    pub fn set_panel(&mut self, panel: Option<Box<dyn Panel>>) {
        self.enter();
        self.panel = panel;
        self.renderer.forget_current();
        for n in 0..self.slots.len() {
            self.show(n);
        }
    }
}

fn answer(fenced: Option<&Header>, kind: u32, data: &[u8]) -> Vec<u8> {
    let mut answer = bytes(&match fenced {
        Some(h) => [
            kind,
            FLAG_FENCE,
            h.fence as u32,
            (h.fence >> 32) as u32,
            h.context,
            0,
        ],
        None => [kind, 0, 0, 0, 0, 0],
    });
    answer.extend(data);
    answer
}

fn respond(queue: &DeviceQueue, chain: &Chain, answer: &[u8]) {
    chain.write(0, answer);
    queue.push(chain, chain.writable_len().min(answer.len()) as u32);
    queue.notify();
}

#[cfg(test)]
mod tests;
