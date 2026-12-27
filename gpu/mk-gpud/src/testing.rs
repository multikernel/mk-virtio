// SPDX-License-Identifier: Apache-2.0
//! Viewers and a renderer for tests, neither of which draws anything

use mkgl::gl::{Frame, Gl};
use mkgl::headless::Contexts;
use mkvirtio::Buffer;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_int, c_void};
use std::io;
use std::ptr::NonNull;
use std::rc::Rc;

use crate::export::{Exported, Viewers};
use crate::renderer::{Refused, Renderer, ResourceDesc, Result, Texture, Transfer};

/// What the tests look at, and what they decide
#[derive(Default)]
pub struct State {
    pub watched: RefCell<BTreeSet<usize>>,
    /// The output and the texture, for each time
    pub shown: RefCell<Vec<(usize, Option<Frame>)>>,
    pub resources: RefCell<BTreeMap<u32, (u32, u32)>>,
    /// By resource, how many buffers
    pub backings: RefCell<BTreeMap<u32, usize>>,
    pub contexts: RefCell<BTreeSet<u32>>,
    pub attached: RefCell<Vec<(u32, u32)>>,
    pub transfers: RefCell<Vec<Transfer>>,
    pub submitted: RefCell<Vec<(u32, Vec<u32>)>>,
    pub fences: RefCell<Vec<u32>>,
    pub reached: Cell<Option<u32>>,
}

struct NoGl(Gl);

unsafe extern "C" fn nothing() -> c_int {
    0
}

impl Contexts for NoGl {
    fn create(&self, _: (c_int, c_int)) -> *mut c_void {
        std::ptr::null_mut()
    }
    fn destroy(&self, _: *mut c_void) {}
    fn make_current(&self, _: *mut c_void) -> bool {
        true
    }
    fn gl(&self) -> &Gl {
        &self.0
    }
    fn is_gles(&self) -> bool {
        false
    }
}

pub struct FakeViewers {
    state: Rc<State>,
    contexts: Rc<NoGl>,
    frames: Vec<(usize, Option<Exported>)>,
}

impl FakeViewers {
    pub fn new(state: &Rc<State>) -> FakeViewers {
        // SAFETY: the C ABI lets a function ignore its arguments, and none of
        // those that this stands for returns more than an int
        let gl = unsafe { Gl::load(|_| NonNull::new(nothing as *mut c_void)) };
        FakeViewers {
            state: state.clone(),
            contexts: Rc::new(NoGl(gl.unwrap())),
            frames: Vec::new(),
        }
    }
}

impl Viewers for FakeViewers {
    fn contexts(&self) -> Rc<dyn Contexts> {
        self.contexts.clone()
    }

    fn add(&mut self, n: usize) -> io::Result<()> {
        assert!(self.state.watched.borrow_mut().insert(n));
        Ok(())
    }

    fn remove(&mut self, n: usize) {
        assert!(self.state.watched.borrow_mut().remove(&n));
    }

    fn show(&mut self, n: usize, frame: Option<&Frame>) {
        assert!(self.state.watched.borrow().contains(&n));
        self.state.shown.borrow_mut().push((n, frame.copied()));
        self.frames.push((n, None));
    }

    fn release(&mut self, n: usize, buffer: u32) -> bool {
        assert!(self.state.watched.borrow().contains(&n));
        // Any number will do for a frame that was skipped
        buffer == SKIPPED
    }

    fn frames(&mut self) -> Vec<(usize, Option<Exported>)> {
        std::mem::take(&mut self.frames)
    }
}

pub const SKIPPED: u32 = 99;

/// The texture of a resource has its number and this
pub const TEXTURES: u32 = 1000;

/// It asserts what virglrenderer takes for granted
pub struct FakeRenderer(pub Rc<State>);

impl FakeRenderer {
    fn known(&self, resource: u32) -> Result {
        let known = self.0.resources.borrow().contains_key(&resource);
        known.then_some(()).ok_or(Refused)
    }
}

impl Renderer for FakeRenderer {
    fn capabilities(&self, set: u32) -> (u32, u32) {
        match set {
            1 => (1, 308),
            2 => (2, 1000),
            _ => (0, 0),
        }
    }

    fn read_capabilities(&self, set: u32, _version: u32) -> Vec<u8> {
        vec![set as u8; self.capabilities(set).1 as usize]
    }

    fn create_resource(&mut self, desc: &ResourceDesc) -> Result {
        assert_ne!(desc.id, 0);
        if self.known(desc.id).is_ok() || desc.width == 0 || desc.height == 0 {
            return Err(Refused);
        }
        let size = (desc.width, desc.height);
        self.0.resources.borrow_mut().insert(desc.id, size);
        Ok(())
    }

    fn destroy_resource(&mut self, resource: u32) {
        self.detach_backing(resource);
        self.0.resources.borrow_mut().remove(&resource);
    }

    fn texture(&self, resource: u32) -> Option<Texture> {
        let resources = self.0.resources.borrow();
        Some(Texture {
            name: resource.wrapping_add(TEXTURES),
            size: *resources.get(&resource)?,
            first_row_at_bottom: false,
        })
    }

    fn attach_backing(&mut self, resource: u32, backing: Vec<Buffer>) -> Result {
        self.known(resource)?;
        assert!(!backing.is_empty());
        let mut data = Vec::new();
        backing.iter().for_each(|b| b.read(0, b.len(), &mut data));
        let mut backings = self.0.backings.borrow_mut();
        backings.insert(resource, backing.len());
        Ok(())
    }

    fn detach_backing(&mut self, resource: u32) {
        self.0.backings.borrow_mut().remove(&resource);
    }

    fn write(&mut self, transfer: &Transfer) -> Result {
        self.known(transfer.resource)?;
        self.0.transfers.borrow_mut().push(transfer.clone());
        Ok(())
    }

    fn read(&mut self, transfer: &Transfer) -> Result {
        self.write(transfer)
    }

    fn create_context(&mut self, context: u32, name: &[u8]) -> Result {
        assert!(context != 0 && name.len() <= 64);
        self.0.contexts.borrow_mut().insert(context);
        Ok(())
    }

    fn destroy_context(&mut self, context: u32) {
        self.0.contexts.borrow_mut().remove(&context);
    }

    fn attach_resource(&mut self, context: u32, resource: u32) {
        self.0.attached.borrow_mut().push((context, resource));
    }

    fn detach_resource(&mut self, context: u32, resource: u32) {
        let mut attached = self.0.attached.borrow_mut();
        attached.retain(|a| *a != (context, resource));
    }

    fn submit(&mut self, context: u32, commands: &mut [u32]) -> Result {
        if !self.0.contexts.borrow().contains(&context) {
            return Err(Refused);
        }
        let commands = (context, commands.to_vec());
        self.0.submitted.borrow_mut().push(commands);
        Ok(())
    }

    fn create_fence(&mut self, fence: u32, _context: u32) -> Result {
        self.0.fences.borrow_mut().push(fence);
        Ok(())
    }

    fn reached_fence(&mut self) -> Option<u32> {
        self.0.reached.take()
    }

    fn forget_current(&mut self) {}

    fn reset(&mut self) {
        self.0.resources.borrow_mut().clear();
        self.0.backings.borrow_mut().clear();
        self.0.contexts.borrow_mut().clear();
        self.0.attached.borrow_mut().clear();
    }
}
