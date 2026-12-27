// SPDX-License-Identifier: Apache-2.0
//! virglrenderer, which executes the GL commands of the instance

use mkvirtio::Buffer;
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{c_int, c_uint, c_void};
use std::io;
use std::ptr::{null_mut, NonNull};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use mkgl::headless::Contexts;
use mkgl::library;

/// The renderer has taken no part of a command that it refuses
#[derive(Debug, PartialEq)]
pub struct Refused;

pub type Result = std::result::Result<(), Refused>;

fn accepted(code: c_int) -> Result {
    (code == 0).then_some(()).ok_or(Refused)
}

/// struct virgl_renderer_resource_create_args
#[repr(C)]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResourceDesc {
    pub id: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub samples: u32,
    pub flags: u32,
}

/// Between a resource and its backing
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transfer {
    pub resource: u32,
    pub context: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
    /// x, y, z, width, height, depth
    pub area: [u32; 6],
    pub offset: u64,
}

pub struct Texture {
    /// 0 for a resource that is none
    pub name: c_uint,
    pub size: (u32, u32),
    pub first_row_at_bottom: bool,
}

/// It may leave any of its contexts current, and takes the one it has used
/// last for the current one
pub trait Renderer {
    /// The latest version of a set of capabilities, and its size, 0 for none
    fn capabilities(&self, set: u32) -> (u32, u32);
    fn read_capabilities(&self, set: u32, version: u32) -> Vec<u8>;
    fn create_resource(&mut self, desc: &ResourceDesc) -> Result;
    fn destroy_resource(&mut self, resource: u32);
    /// None if there is no such resource
    fn texture(&self, resource: u32) -> Option<Texture>;
    fn attach_backing(&mut self, resource: u32, backing: Vec<Buffer>) -> Result;
    fn detach_backing(&mut self, resource: u32);
    fn write(&mut self, transfer: &Transfer) -> Result;
    fn read(&mut self, transfer: &Transfer) -> Result;
    fn create_context(&mut self, context: u32, name: &[u8]) -> Result;
    fn destroy_context(&mut self, context: u32);
    fn attach_resource(&mut self, context: u32, resource: u32);
    fn detach_resource(&mut self, context: u32, resource: u32);
    fn submit(&mut self, context: u32, commands: &mut [u32]) -> Result;
    /// Ask to be told when everything up to here is done
    fn create_fence(&mut self, fence: u32, context: u32) -> Result;
    /// The last fence that was reached, if any was since the last call
    fn reached_fence(&mut self) -> Option<u32>;
    /// Somebody else has made another context current
    fn forget_current(&mut self);
    /// Everything of the instance goes
    fn reset(&mut self);
}

#[repr(C)]
struct ContextParam {
    version: c_int,
    shared: bool,
    major: c_int,
    minor: c_int,
    compat: c_int,
}

/// struct virgl_renderer_callbacks, of which later versions have more
#[repr(C)]
struct Callbacks {
    version: c_int,
    write_fence: extern "C" fn(*mut c_void, u32),
    create_context: extern "C" fn(*mut c_void, c_int, *mut ContextParam) -> *mut c_void,
    destroy_context: extern "C" fn(*mut c_void, *mut c_void),
    make_current: extern "C" fn(*mut c_void, c_int, *mut c_void) -> c_int,
}

static CALLBACKS: Callbacks = Callbacks {
    version: 1,
    write_fence,
    create_context,
    destroy_context,
    make_current,
};

#[repr(C)]
#[derive(Default)]
struct ResourceInfo {
    id: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    flags: u32,
    texture: u32,
    stride: u32,
    /// What there is depends on the version
    rest: [u64; 8],
}

const FLAG_Y_0_TOP: u32 = 1;

library! {
    Functions {
        fn virgl_renderer_init(*mut c_void, c_int, *const Callbacks) -> c_int;
        fn virgl_renderer_cleanup(*mut c_void);
        fn virgl_renderer_reset();
        fn virgl_renderer_poll();
        fn virgl_renderer_force_ctx_0();
        fn virgl_renderer_get_cap_set(u32, *mut u32, *mut u32);
        fn virgl_renderer_fill_caps(u32, u32, *mut c_void);
        fn virgl_renderer_resource_create(*mut ResourceDesc, *mut libc::iovec, u32) -> c_int;
        fn virgl_renderer_resource_unref(u32);
        fn virgl_renderer_resource_get_info(c_int, *mut ResourceInfo) -> c_int;
        fn virgl_renderer_resource_attach_iov(c_int, *mut libc::iovec, c_int) -> c_int;
        fn virgl_renderer_resource_detach_iov(c_int, *mut *mut libc::iovec, *mut c_int);
        fn virgl_renderer_transfer_write_iov(
            u32, u32, c_int, u32, u32, *mut [u32; 6], u64, *mut libc::iovec, c_uint,
        ) -> c_int;
        fn virgl_renderer_transfer_read_iov(
            u32, u32, u32, u32, u32, *mut [u32; 6], u64, *mut libc::iovec, c_int,
        ) -> c_int;
        fn virgl_renderer_context_create(u32, u32, *const u8) -> c_int;
        fn virgl_renderer_context_destroy(u32);
        fn virgl_renderer_ctx_attach_resource(c_int, c_int);
        fn virgl_renderer_ctx_detach_resource(c_int, c_int);
        fn virgl_renderer_submit_cmd(*mut c_void, c_int, c_int) -> c_int;
        fn virgl_renderer_create_fence(c_int, u32) -> c_int;
    }
}

struct Cookie {
    contexts: Rc<dyn Contexts>,
    reached: Cell<Option<u32>>,
}

fn cookie<'a>(cookie: *mut c_void) -> &'a Cookie {
    // SAFETY: what virgl_renderer_init() was given, which outlives the calls
    unsafe { &*cookie.cast() }
}

extern "C" fn write_fence(c: *mut c_void, fence: u32) {
    cookie(c).reached.set(Some(fence));
}

extern "C" fn create_context(
    c: *mut c_void,
    _scanout: c_int,
    param: *mut ContextParam,
) -> *mut c_void {
    // SAFETY: the renderer's, for this call
    let version = unsafe { ((*param).major, (*param).minor) };
    cookie(c).contexts.create(version)
}

extern "C" fn destroy_context(c: *mut c_void, context: *mut c_void) {
    cookie(c).contexts.destroy(context);
}

extern "C" fn make_current(c: *mut c_void, _scanout: c_int, context: *mut c_void) -> c_int {
    match cookie(c).contexts.make_current(context) {
        true => 0,
        false => -libc::EIO,
    }
}

/// Memory of the instance that the renderer uses, by its address
struct Backing {
    _iov: Box<[libc::iovec]>,
    /// Keeps the addresses valid, even if the instance has lost the memory
    _buffers: Vec<Buffer>,
}

/// The library has one state for the process, so there is only one of these
pub struct Virgl {
    f: Functions,
    backings: HashMap<u32, Backing>,
    cookie: NonNull<Cookie>,
}

static EXISTS: AtomicBool = AtomicBool::new(false);

impl Virgl {
    pub fn new(contexts: Rc<dyn Contexts>) -> io::Result<Virgl> {
        // SAFETY: the types are those of virglrenderer.h
        let f = unsafe { Functions::load(library::open(c"libvirglrenderer.so.1")?)? };
        assert!(!EXISTS.swap(true, Ordering::Relaxed), "a second renderer");
        contexts.make_current(null_mut());
        let cookie = NonNull::from(Box::leak(Box::new(Cookie {
            contexts,
            reached: Cell::new(None),
        })));
        // SAFETY: both pointers stay valid until drop()
        let code = unsafe { (f.virgl_renderer_init)(cookie.as_ptr().cast(), 0, &CALLBACKS) };
        let virgl = Virgl {
            f,
            backings: HashMap::new(),
            cookie,
        };
        match code {
            0 => Ok(virgl),
            _ => Err(io::Error::other("virglrenderer does not initialize")),
        }
    }
}

impl Drop for Virgl {
    fn drop(&mut self) {
        // SAFETY: the cookie is ours again once the renderer is gone
        unsafe {
            for (id, _backing) in self.backings.drain() {
                (self.f.virgl_renderer_resource_detach_iov)(id as c_int, null_mut(), null_mut());
            }
            (self.f.virgl_renderer_cleanup)(self.cookie.as_ptr().cast());
            drop(Box::from_raw(self.cookie.as_ptr()));
        }
        EXISTS.store(false, Ordering::Relaxed);
    }
}

// SAFETY, for all of these calls: what they point to is valid until they
// return, or as long as the backing is there. The renderer checks numbers
impl Renderer for Virgl {
    fn capabilities(&self, set: u32) -> (u32, u32) {
        let (mut version, mut size) = (0, 0);
        unsafe { (self.f.virgl_renderer_get_cap_set)(set, &mut version, &mut size) };
        (version, size)
    }

    fn read_capabilities(&self, set: u32, version: u32) -> Vec<u8> {
        let (_, size) = self.capabilities(set);
        let mut data = vec![0u64; (size as usize).div_ceil(8)];
        if size > 0 {
            unsafe { (self.f.virgl_renderer_fill_caps)(set, version, data.as_mut_ptr().cast()) };
        }
        let mut data: Vec<u8> = data.into_iter().flat_map(u64::to_le_bytes).collect();
        data.truncate(size as usize);
        data
    }

    fn create_resource(&mut self, desc: &ResourceDesc) -> Result {
        let mut desc = desc.clone();
        accepted(unsafe { (self.f.virgl_renderer_resource_create)(&mut desc, null_mut(), 0) })
    }

    fn destroy_resource(&mut self, resource: u32) {
        self.detach_backing(resource);
        unsafe { (self.f.virgl_renderer_resource_unref)(resource) }
    }

    fn texture(&self, resource: u32) -> Option<Texture> {
        let mut info = ResourceInfo::default();
        let code =
            unsafe { (self.f.virgl_renderer_resource_get_info)(resource as c_int, &mut info) };
        (resource != 0 && code == 0).then_some(Texture {
            name: info.texture,
            size: (info.width, info.height),
            first_row_at_bottom: info.flags & FLAG_Y_0_TOP != 0,
        })
    }

    fn attach_backing(&mut self, resource: u32, backing: Vec<Buffer>) -> Result {
        self.detach_backing(resource);
        let iov = backing.iter().map(|b| libc::iovec {
            iov_base: b.as_ptr().cast(),
            iov_len: b.len(),
        });
        let mut iov: Box<[_]> = iov.collect();
        let count = iov.len() as c_int;
        accepted(unsafe {
            (self.f.virgl_renderer_resource_attach_iov)(resource as c_int, iov.as_mut_ptr(), count)
        })?;
        let backing = Backing {
            _iov: iov,
            _buffers: backing,
        };
        self.backings.insert(resource, backing);
        Ok(())
    }

    fn detach_backing(&mut self, resource: u32) {
        if let Some(backing) = self.backings.remove(&resource) {
            unsafe {
                (self.f.virgl_renderer_resource_detach_iov)(
                    resource as c_int,
                    null_mut(),
                    null_mut(),
                )
            };
            // It may have been written to until now
            drop(backing);
        }
    }

    fn write(&mut self, t: &Transfer) -> Result {
        let (mut area, level) = (t.area, t.level as c_int);
        accepted(unsafe {
            (self.f.virgl_renderer_transfer_write_iov)(
                t.resource,
                t.context,
                level,
                t.stride,
                t.layer_stride,
                &mut area,
                t.offset,
                null_mut(),
                0,
            )
        })
    }

    fn read(&mut self, t: &Transfer) -> Result {
        let mut area = t.area;
        accepted(unsafe {
            (self.f.virgl_renderer_transfer_read_iov)(
                t.resource,
                t.context,
                t.level,
                t.stride,
                t.layer_stride,
                &mut area,
                t.offset,
                null_mut(),
                0,
            )
        })
    }

    fn create_context(&mut self, context: u32, name: &[u8]) -> Result {
        accepted(unsafe {
            (self.f.virgl_renderer_context_create)(context, name.len() as u32, name.as_ptr())
        })
    }

    fn destroy_context(&mut self, context: u32) {
        unsafe { (self.f.virgl_renderer_context_destroy)(context) }
    }

    fn attach_resource(&mut self, context: u32, resource: u32) {
        let (context, resource) = (context as c_int, resource as c_int);
        unsafe { (self.f.virgl_renderer_ctx_attach_resource)(context, resource) }
    }

    fn detach_resource(&mut self, context: u32, resource: u32) {
        let (context, resource) = (context as c_int, resource as c_int);
        unsafe { (self.f.virgl_renderer_ctx_detach_resource)(context, resource) }
    }

    fn submit(&mut self, context: u32, commands: &mut [u32]) -> Result {
        let (start, count) = (commands.as_mut_ptr().cast(), commands.len() as c_int);
        accepted(unsafe { (self.f.virgl_renderer_submit_cmd)(start, context as c_int, count) })
    }

    fn create_fence(&mut self, fence: u32, context: u32) -> Result {
        accepted(unsafe { (self.f.virgl_renderer_create_fence)(fence as c_int, context) })
    }

    fn reached_fence(&mut self) -> Option<u32> {
        unsafe {
            (self.f.virgl_renderer_poll)();
            self.cookie.as_ref().reached.take()
        }
    }

    fn forget_current(&mut self) {
        unsafe { (self.f.virgl_renderer_force_ctx_0)() }
    }

    fn reset(&mut self) {
        for resource in self.backings.keys().copied().collect::<Vec<_>>() {
            self.detach_backing(resource);
        }
        unsafe {
            (self.f.virgl_renderer_reset)();
            self.cookie.as_ref().reached.set(None);
        }
    }
}
