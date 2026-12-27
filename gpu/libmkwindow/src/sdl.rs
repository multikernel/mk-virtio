// SPDX-License-Identifier: Apache-2.0
//! Windows on the desktop

use mkgl::gl::{letterbox, Frame, Gl};
use mkgl::library;
use mkgl::library::Symbol;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::io;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

type Handle = *mut c_void;

// As in linux/input-event-codes.h
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
/// Of the positions on an output
const RANGE: u16 = 32768;
/// One click of a wheel
const CLICK: i32 = 120;

pub struct Window {
    pub width: u32,
    pub height: u32,
    pub title: String,
    /// The desktop file of the application, by which desktops group windows
    pub app_id: String,
}

/// What the user does to a window, or in it
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UserEvent {
    CloseRequested,
    /// It has had another size for a moment
    Resized(u32, u32),
    Focused,
    /// Its content is lost or no longer fits
    Redraw,
    Key {
        code: u16,
        pressed: bool,
    },
    /// Across what is shown, from 0 to 32767
    Moved(u16, u16),
    Left,
    Button {
        code: u16,
        pressed: bool,
    },
    /// In 120ths of a click of a wheel
    Scrolled {
        vertical: i32,
        horizontal: i32,
    },
}

const INIT_VIDEO: u32 = 0x20;
const WINDOWPOS_UNDEFINED: c_int = 0x1FFF_0000;
const WINDOW_OPENGL: u32 = 0x2;
const WINDOW_HIDDEN: u32 = 0x8;
const WINDOW_RESIZABLE: u32 = 0x20;
const WINDOW_FULLSCREEN_DESKTOP: u32 = 0x1001;
const WINDOW_ALLOW_HIGHDPI: u32 = 0x2000;

const GL_DOUBLEBUFFER: c_int = 0x5;
const GL_CONTEXT_MAJOR_VERSION: c_int = 0x11;
const GL_CONTEXT_MINOR_VERSION: c_int = 0x12;
const GL_CONTEXT_PROFILE_MASK: c_int = 0x15;
const GL_CONTEXT_PROFILE_CORE: c_int = 1;

const WINDOWEVENT: u32 = 0x200;
const KEYDOWN: u32 = 0x300;
const KEYUP: u32 = 0x301;
const MOUSEMOTION: u32 = 0x400;
const MOUSEBUTTONDOWN: u32 = 0x401;
const MOUSEBUTTONUP: u32 = 0x402;
const MOUSEWHEEL: u32 = 0x403;
const WINDOWEVENT_EXPOSED: u8 = 0x3;
const WINDOWEVENT_SIZE_CHANGED: u8 = 0x6;
const WINDOWEVENT_LEAVE: u8 = 0xb;
const WINDOWEVENT_FOCUS_GAINED: u8 = 0xc;
const WINDOWEVENT_CLOSE: u8 = 0xe;

const KMOD_CTRL: u16 = 0xC0;
const KMOD_ALT: u16 = 0x300;
const SCANCODE_G: i32 = 10;
const SCANCODE_F11: i32 = 68;

const SYSWM_WAYLAND: u32 = 6;
/// The request xdg_toplevel.set_app_id
const SET_APP_ID: u32 = 3;

/// The codes of Linux by those of USB, which are SDL's
#[rustfmt::skip]
const KEYS: [u8; 232] = [
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38,
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3,
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26,
    27, 43, 0, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64,
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106,
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71,
    72, 73, 82, 83, 86, 127, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 113,
    115, 114, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    29, 42, 56, 125, 97, 54, 100, 126,
];

library! {
    Functions {
        fn SDL_CreateWindow(*const c_char, c_int, c_int, c_int, c_int, u32) -> Handle;
        fn SDL_DestroyWindow(Handle);
        fn SDL_GL_CreateContext(Handle) -> Handle;
        fn SDL_GL_DeleteContext(Handle);
        fn SDL_GL_GetDrawableSize(Handle, *mut c_int, *mut c_int);
        fn SDL_GL_GetProcAddress(*const c_char) -> Handle;
        fn SDL_GL_MakeCurrent(Handle, Handle) -> c_int;
        fn SDL_GL_SetAttribute(c_int, c_int) -> c_int;
        fn SDL_GL_SetSwapInterval(c_int) -> c_int;
        fn SDL_GL_SwapWindow(Handle);
        fn SDL_GetError() -> *const c_char;
        fn SDL_GetWindowID(Handle) -> u32;
        fn SDL_GetWindowSize(Handle, *mut c_int, *mut c_int);
        fn SDL_GetWindowWMInfo(Handle, *mut SysWmInfo) -> c_int;
        fn SDL_Init(u32) -> c_int;
        fn SDL_PollEvent(*mut Event) -> c_int;
        fn SDL_Quit();
        fn SDL_SetHint(*const c_char, *const c_char) -> c_int;
        fn SDL_SetWindowFullscreen(Handle, u32) -> c_int;
        fn SDL_SetWindowKeyboardGrab(Handle, c_int);
        fn SDL_SetWindowSize(Handle, c_int, c_int);
        fn SDL_SetWindowTitle(Handle, *const c_char);
        fn SDL_StopTextInput();
    }
}

library! {
    Wayland {
        fn wl_proxy_marshal(Handle, u32, *const c_char);
    }
}

/// union SDL_Event
#[repr(C, align(8))]
struct Event([u8; 56]);

impl Event {
    fn i32_at(&self, at: usize) -> i32 {
        i32::from_ne_bytes(self.0[at..at + 4].try_into().unwrap())
    }

    /// A touchpad scrolls by fractions of a click
    fn scrolled_at(&self, at: usize) -> i32 {
        (f32::from_bits(self.u32_at(at)) * CLICK as f32).round() as i32
    }

    fn u32_at(&self, at: usize) -> u32 {
        self.i32_at(at) as u32
    }
}

#[repr(C)]
struct SysWmInfo {
    version: [u8; 3],
    subsystem: u32,
    /// For Wayland the sixth is the xdg_toplevel. Later versions have more
    handles: [Handle; 16],
}

struct Sdl {
    f: Functions,
    gl: Gl,
    /// Never seen: a context needs a window
    anchor: Handle,
    own: Handle,
}

fn error(f: &Functions) -> io::Error {
    // SAFETY: a string, until the next call
    let text = unsafe { CStr::from_ptr((f.SDL_GetError)()) };
    io::Error::other(format!("SDL: {}", text.to_string_lossy()))
}

impl Sdl {
    /// Without a window, for all but drawing into one
    fn make_current(&self) {
        // SAFETY: both are ours
        unsafe { (self.f.SDL_GL_MakeCurrent)(self.anchor, self.own) };
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        // SAFETY: nothing of it is left
        unsafe {
            (self.f.SDL_GL_DeleteContext)(self.own);
            (self.f.SDL_DestroyWindow)(self.anchor);
            (self.f.SDL_Quit)();
        }
    }
}

/// While a window is dragged to a new size, it has many
const SETTLED: Duration = Duration::from_millis(300);
/// How long an application may take to draw for the new size. Its last frame is
/// blurred until then. One that never does gets it back, with bars
const PATIENCE: Duration = Duration::from_secs(3);
/// The desktop has its own units for the sizes of windows, and rounds
const SLACK: i32 = 2;

fn same_size(a: (i32, i32), b: (i32, i32)) -> bool {
    (a.0 - b.0).abs() <= SLACK && (a.1 - b.1).abs() <= SLACK
}

struct Shown {
    window: Handle,
    title: String,
    app_id: String,
    /// What its owner knows of
    size: (i32, i32),
    /// Until it has settled
    resizing: bool,
    resized_at: Option<Instant>,
    /// Of the frame, if there is one
    content: Option<(i32, i32)>,
    blurred: bool,
    fullscreen: bool,
    /// All keys go to the instance, even those of the desktop
    grabbed: bool,
}

pub struct Desktop {
    sdl: Sdl,
    wayland: RefCell<Option<Wayland>>,
    windows: BTreeMap<usize, Shown>,
}

fn text(text: &str) -> CString {
    CString::new(text).unwrap_or_default()
}

impl Desktop {
    pub fn new() -> io::Result<Desktop> {
        // SAFETY: the types are those of SDL.h, and the strings are strings
        let sdl = unsafe {
            let f = Functions::load(library::open(c"libSDL2-2.0.so.0")?)?;
            // SIGTERM and SIGINT end us as they do others
            (f.SDL_SetHint)(c"SDL_NO_SIGNAL_HANDLERS".as_ptr(), c"1".as_ptr());
            let compositor = c"SDL_VIDEO_X11_NET_WM_BYPASS_COMPOSITOR";
            (f.SDL_SetHint)(compositor.as_ptr(), c"0".as_ptr());
            if (f.SDL_Init)(INIT_VIDEO) != 0 {
                return Err(error(&f));
            }
            for (attribute, value) in [
                (GL_CONTEXT_PROFILE_MASK, GL_CONTEXT_PROFILE_CORE),
                (GL_CONTEXT_MAJOR_VERSION, 3),
                (GL_CONTEXT_MINOR_VERSION, 3),
                (GL_DOUBLEBUFFER, 1),
            ] {
                (f.SDL_GL_SetAttribute)(attribute, value);
            }
            let flags = WINDOW_OPENGL | WINDOW_ALLOW_HIGHDPI | WINDOW_HIDDEN;
            let anchor = new_window(&f, "mkwindow", (640, 480), flags)?;
            let own = (f.SDL_GL_CreateContext)(anchor);
            if own.is_null() {
                return Err(error(&f));
            }
            let symbol = |name: &CStr| Symbol::new((f.SDL_GL_GetProcAddress)(name.as_ptr()));
            Sdl {
                gl: Gl::load(symbol)?,
                f,
                anchor,
                own,
            }
        };
        Ok(Desktop {
            sdl,
            wayland: RefCell::new(None),
            windows: BTreeMap::new(),
        })
    }

    /// In the units of the desktop, and in pixels
    fn sizes(&self, window: Handle) -> ((i32, i32), (i32, i32)) {
        let (mut size, mut pixels) = ((0, 0), (0, 0));
        // SAFETY: one of our windows
        unsafe {
            (self.sdl.f.SDL_GetWindowSize)(window, &mut size.0, &mut size.1);
            (self.sdl.f.SDL_GL_GetDrawableSize)(window, &mut pixels.0, &mut pixels.1);
        }
        (size, pixels)
    }

    /// Pixels to the units of the desktop
    fn units(&self, (width, height): (i32, i32), window: Handle) -> (i32, i32) {
        let ((w, _), (pixels, _)) = self.sizes(window);
        let scale = match w > 0 && pixels > 0 {
            true => f64::from(pixels) / f64::from(w),
            false => 1.0,
        };
        let units = |n: i32| ((f64::from(n) / scale).round() as i32).max(1);
        (units(width), units(height))
    }

    fn set_title(&self, shown: &Shown) {
        let hint = match shown.grabbed {
            true => " (keys grabbed, Ctrl+Alt+G releases)",
            false => "",
        };
        let title = text(&format!("{}{hint}", shown.title));
        // SAFETY: one of our windows
        unsafe { (self.sdl.f.SDL_SetWindowTitle)(shown.window, title.as_ptr()) }
    }

    /// SDL has one application for all windows of a process, so the desktop is
    /// asked directly. Only Wayland can do that later than at the start
    fn set_app_id(&self, shown: &Shown) {
        if shown.app_id.is_empty() {
            return;
        }
        let mut info = SysWmInfo {
            // The first one that knows the xdg_toplevel
            version: [2, 0, 22],
            subsystem: 0,
            handles: [null_mut(); 16],
        };
        // SAFETY: one of our windows, and room for what SDL says of it
        let known = unsafe { (self.sdl.f.SDL_GetWindowWMInfo)(shown.window, &mut info) != 0 };
        let toplevel = info.handles[5];
        if !known || info.subsystem != SYSWM_WAYLAND || toplevel.is_null() {
            return;
        }
        let mut wayland = self.wayland.borrow_mut();
        // SAFETY: the types are those of wayland-client-core.h, and what the
        // request takes
        unsafe {
            let load = || Wayland::load(library::open(c"libwayland-client.so.0")?);
            if wayland.is_none() {
                *wayland = load().ok();
            }
            if let Some(wayland) = &*wayland {
                let app_id = text(&shown.app_id);
                (wayland.wl_proxy_marshal)(toplevel, SET_APP_ID, app_id.as_ptr());
            }
        }
    }

    fn number(&self, id: u32) -> Option<usize> {
        // SAFETY: our windows
        let is_it = |s: &Shown| unsafe { (self.sdl.f.SDL_GetWindowID)(s.window) == id };
        self.windows.iter().find(|(_, s)| is_it(s)).map(|(n, _)| *n)
    }

    /// Where a position in a window is on what it shows
    fn position(&self, n: usize, x: i32, y: i32) -> Option<UserEvent> {
        let shown = &self.windows[&n];
        let (units, pixels) = self.sizes(shown.window);
        let (w, h) = shown.content?;
        let (left, top, w, h) = match shown.blurred {
            true => (0, 0, pixels.0, pixels.1),
            false => letterbox(w, h, pixels.0, pixels.1),
        };
        let across = |at: i32, units: i32, pixels: i32, start: i32, len: i32| {
            let at = i64::from(at) * i64::from(pixels) / i64::from(units.max(1));
            let at = (at - i64::from(start)) * i64::from(RANGE) / i64::from(len.max(1));
            u16::try_from(at).ok().filter(|at| *at < RANGE)
        };
        let x = across(x, units.0, pixels.0, left, w)?;
        let y = across(y, units.1, pixels.1, top, h)?;
        Some(UserEvent::Moved(x, y))
    }

    fn key(&mut self, n: usize, scancode: i32, held: u16, pressed: bool) -> Option<UserEvent> {
        let f = &self.sdl.f;
        let shown = self.windows.get_mut(&n)?;
        // SAFETY: one of our windows
        unsafe {
            if scancode == SCANCODE_G && pressed && held & KMOD_CTRL != 0 && held & KMOD_ALT != 0 {
                shown.grabbed = !shown.grabbed;
                (f.SDL_SetWindowKeyboardGrab)(shown.window, shown.grabbed.into());
                self.set_title(&self.windows[&n]);
                return None;
            }
            if scancode == SCANCODE_F11 && !shown.grabbed {
                if pressed {
                    shown.fullscreen = !shown.fullscreen;
                    let flags = u32::from(shown.fullscreen) * WINDOW_FULLSCREEN_DESKTOP;
                    (f.SDL_SetWindowFullscreen)(shown.window, flags);
                }
                return None;
            }
        }
        let code = *KEYS.get(usize::try_from(scancode).ok()?)?;
        let code = u16::from(code);
        (code != 0).then_some(UserEvent::Key { code, pressed })
    }

    fn window_event(&mut self, n: usize, what: u8) -> Option<UserEvent> {
        match what {
            WINDOWEVENT_CLOSE => Some(UserEvent::CloseRequested),
            WINDOWEVENT_LEAVE => Some(UserEvent::Left),
            WINDOWEVENT_FOCUS_GAINED => Some(UserEvent::Focused),
            WINDOWEVENT_EXPOSED => Some(UserEvent::Redraw),
            WINDOWEVENT_SIZE_CHANGED => {
                let shown = self.windows.get_mut(&n)?;
                shown.resizing = true;
                shown.resized_at = Some(Instant::now());
                Some(UserEvent::Redraw)
            }
            _ => None,
        }
    }

    fn event(&mut self, event: &Event, events: &mut Vec<(usize, UserEvent)>) {
        let kind = event.u32_at(0);
        if !(WINDOWEVENT..=MOUSEWHEEL).contains(&kind) {
            return;
        }
        // All of these have the window there
        let Some(n) = self.number(event.u32_at(8)) else {
            return;
        };
        let mut add = |event: Option<UserEvent>| events.extend(event.map(|e| (n, e)));
        match kind {
            WINDOWEVENT => add(self.window_event(n, event.0[12])),
            // The instance repeats keys itself
            KEYDOWN | KEYUP if event.0[13] == 0 => {
                // What was held then. By now it may be released
                let held = event.u32_at(24) as u16;
                add(self.key(n, event.i32_at(16), held, kind == KEYDOWN));
            }
            MOUSEMOTION => add(self.position(n, event.i32_at(20), event.i32_at(24))),
            MOUSEBUTTONDOWN | MOUSEBUTTONUP => {
                let code = match event.0[16] {
                    1 => BTN_LEFT,
                    2 => BTN_MIDDLE,
                    3 => BTN_RIGHT,
                    _ => return,
                };
                let pressed = kind == MOUSEBUTTONDOWN;
                let position = self.position(n, event.i32_at(20), event.i32_at(24));
                // The bars belong to nobody
                if position.is_some() || !pressed {
                    add(position);
                    add(Some(UserEvent::Button { code, pressed }));
                }
            }
            MOUSEWHEEL => add(Some(UserEvent::Scrolled {
                horizontal: event.scrolled_at(28),
                vertical: event.scrolled_at(32),
            })),
            _ => {}
        }
    }

    /// What only the time brings about
    fn settle(&mut self, events: &mut Vec<(usize, UserEvent)>) {
        for n in self.windows.keys().copied().collect::<Vec<_>>() {
            let (_, pixels) = self.sizes(self.windows[&n].window);
            let Some(shown) = self.windows.get_mut(&n) else {
                continue;
            };
            let since = shown.resized_at.map(|t| t.elapsed());
            if shown.resizing && since >= Some(SETTLED) {
                shown.resizing = false;
                if !same_size(pixels, shown.size) {
                    shown.size = pixels;
                    let [w, h] = [pixels.0, pixels.1].map(|n| n.max(1) as u32);
                    events.push((n, UserEvent::Resized(w, h)));
                }
            }
            if shown.blurred && since >= Some(PATIENCE) {
                events.push((n, UserEvent::Redraw));
            }
        }
    }
}

/// # Safety
/// SDL must be initialized
unsafe fn new_window(
    f: &Functions,
    title: &str,
    (width, height): (i32, i32),
    flags: u32,
) -> io::Result<Handle> {
    let title = text(title);
    let anywhere = WINDOWPOS_UNDEFINED;
    let window = (f.SDL_CreateWindow)(title.as_ptr(), anywhere, anywhere, width, height, flags);
    // SDL takes a new window for a text field, and the desktop then shows its
    // keyboard when the window is touched
    (f.SDL_StopTextInput)();
    (!window.is_null())
        .then_some(window)
        .ok_or_else(|| error(f))
}

impl Desktop {
    /// Its context is current whenever no method of ours runs
    pub fn gl(&self) -> &Gl {
        &self.sdl.gl
    }

    /// The window is not open
    pub fn open(&mut self, number: usize, window: &Window) -> io::Result<()> {
        let f = &self.sdl.f;
        let size = (window.width as i32, window.height as i32);
        let units = self.units(size, self.sdl.anchor);
        let flags = WINDOW_OPENGL | WINDOW_RESIZABLE | WINDOW_ALLOW_HIGHDPI;
        // SAFETY: the window and the context are ours
        let handle = unsafe {
            let handle = new_window(f, &window.title, units, flags)?;
            // The interval is the window's: one that is hidden holds up nothing
            if (f.SDL_GL_MakeCurrent)(handle, self.sdl.own) != 0 {
                let e = error(f);
                (f.SDL_DestroyWindow)(handle);
                return Err(e);
            }
            (f.SDL_GL_SetSwapInterval)(0);
            handle
        };
        self.sdl.make_current();
        let shown = Shown {
            window: handle,
            title: window.title.clone(),
            app_id: window.app_id.clone(),
            size,
            resizing: false,
            resized_at: None,
            content: None,
            blurred: false,
            fullscreen: false,
            grabbed: false,
        };
        self.set_app_id(&shown);
        self.windows.insert(number, shown);
        Ok(())
    }

    pub fn change(&mut self, number: usize, window: &Window) {
        let Some(shown) = self.windows.get_mut(&number) else {
            return;
        };
        let size = (window.width as i32, window.height as i32);
        let resize = size != shown.size && !shown.fullscreen;
        let renamed = shown.app_id != window.app_id;
        shown.title.clone_from(&window.title);
        shown.app_id.clone_from(&window.app_id);
        shown.size = size;
        let shown = &self.windows[&number];
        self.set_title(shown);
        if renamed {
            self.set_app_id(shown);
        }
        if resize {
            let (w, h) = self.units(size, shown.window);
            // SAFETY: one of our windows
            unsafe { (self.sdl.f.SDL_SetWindowSize)(shown.window, w, h) }
        }
        self.sdl.make_current();
    }

    pub fn close(&mut self, number: usize) {
        self.sdl.make_current();
        if let Some(shown) = self.windows.remove(&number) {
            // SAFETY: it was ours, and is not current
            unsafe { (self.sdl.f.SDL_DestroyWindow)(shown.window) }
        }
    }

    /// Black without a frame
    pub fn show(&mut self, number: usize, frame: Option<&Frame>) {
        let Some(window) = self.windows.get(&number).map(|s| s.window) else {
            return;
        };
        let (f, gl) = (&self.sdl.f, &self.sdl.gl);
        // SAFETY: the window and the context are ours
        if unsafe { (f.SDL_GL_MakeCurrent)(window, self.sdl.own) } != 0 {
            eprintln!("window {number}: {}", error(f));
            self.sdl.make_current();
            return;
        }
        let (_, pixels) = self.sizes(window);
        let shown = self.windows.get_mut(&number).unwrap();
        shown.content = frame.map(|f| (f.width(), f.height()));
        let resized = shown.resized_at.is_some_and(|t| t.elapsed() < PATIENCE);
        // Output 0 has one size for ever
        let outgrown = |f: &&Frame| resized && !same_size(pixels, (f.width(), f.height()));
        shown.blurred = number != 0 && frame.as_ref().is_some_and(outgrown);
        gl.set_viewport(pixels.0, pixels.1);
        match frame {
            Some(frame) if shown.blurred => gl.draw_blurred(frame, pixels.0, pixels.1),
            Some(frame) => gl.draw(frame, pixels.0, pixels.1),
            None => gl.clear(),
        }
        // SAFETY: as before
        unsafe { (f.SDL_GL_SwapWindow)(window) };
        self.sdl.make_current();
    }

    pub fn events(&mut self) -> Vec<(usize, UserEvent)> {
        let mut events = Vec::new();
        let mut event = Event([0; 56]);
        // SAFETY: there is room for one
        while unsafe { (self.sdl.f.SDL_PollEvent)(&mut event) } != 0 {
            self.event(&event, &mut events);
        }
        self.settle(&mut events);
        events
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        for number in self.windows.keys().copied().collect::<Vec<_>>() {
            self.close(number);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mkgl::gl::Image;
    use std::process::Command;

    #[test]
    fn a_window_without_a_user() {
        // Not on the desktop of whoever runs the tests
        std::env::set_var("SDL_VIDEODRIVER", "offscreen");
        let mut desktop = match Desktop::new() {
            Ok(desktop) => desktop,
            Err(e) => return eprintln!("skipped, there is no SDL without a screen: {e}"),
        };
        let window = Window {
            width: 640,
            height: 480,
            title: "test".into(),
            app_id: "test".into(),
        };
        desktop.open(0, &window).unwrap();
        let changed = Window {
            width: 200,
            height: 100,
            title: "another".into(),
            app_id: "another".into(),
        };
        desktop.change(0, &changed);
        let end = Instant::now() + SETTLED * 2;
        while Instant::now() < end {
            for (_, event) in desktop.events() {
                assert_ne!(event, UserEvent::CloseRequested);
                // It is the size that was asked for, so there is no news
                assert!(!matches!(event, UserEvent::Resized(..)));
                desktop.show(0, None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        desktop.close(0);
    }

    /// For an X server of its own, such as Xvfb: the mouse moves
    #[test]
    #[ignore = "uses the desktop, by way of xdotool"]
    fn a_user_at_the_desktop() {
        let mut desktop = Desktop::new().unwrap();
        let window = Window {
            width: 400,
            height: 300,
            title: "mkwindow-test".into(),
            app_id: "test".into(),
        };
        desktop.open(3, &window).unwrap();
        let picture = Image {
            width: 200,
            height: 100,
            pixels: [255, 128, 0, 255].repeat(200 * 100),
        };
        let texture = desktop.gl().new_texture(Some(&picture));
        let frame = Frame::new(texture, (200, 100), false, [0, 0, 200, 100]);
        desktop.show(3, frame.as_ref());

        let mut user = |args: &str| {
            let find = "search --sync --name ^mkwindow-test";
            let args = format!("{find} {args}");
            let done = Command::new("xdotool").args(args.split(' ')).status();
            assert!(done.unwrap().success());
            let mut events = Vec::new();
            let end = Instant::now() + SETTLED * 2;
            while Instant::now() < end {
                for (n, event) in desktop.events() {
                    assert_eq!(n, 3);
                    match event {
                        UserEvent::Redraw => desktop.show(3, frame.as_ref()),
                        event => events.push(event),
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            events
        };
        let key = |code, pressed| UserEvent::Key { code, pressed };
        let button = |code, pressed| UserEvent::Button { code, pressed };

        user("windowmove 0 0 windowfocus");
        // The picture has bars of 50 pixels above and below it
        let events = user("mousemove --window %1 200 150");
        assert_eq!(events.last(), Some(&UserEvent::Moved(16384, 16384)));
        assert_eq!(user("mousemove --window %1 200 20"), []);
        assert_eq!(user("click 1").len(), 1, "a release is always told");
        user("mousemove --window %1 100 200");
        let at = UserEvent::Moved(8192, 24576);
        let events = user("click 3");
        let click = [at, button(BTN_RIGHT, true), at, button(BTN_RIGHT, false)];
        assert_eq!(events, click);
        let up = UserEvent::Scrolled {
            vertical: CLICK,
            horizontal: 0,
        };
        assert_eq!(user("click 4"), [up]);
        assert_eq!(user("key a"), [key(30, true), key(30, false)]);

        // F11 is ours, unless all keys are the instance's
        // The window moves under the mouse as well
        let still = |mut events: Vec<UserEvent>| {
            events.retain(|e| !matches!(e, UserEvent::Moved(..) | UserEvent::Left));
            events
        };
        let size = UserEvent::Resized(1024, 768);
        assert_eq!(still(user("key F11")), [size]);
        let size = UserEvent::Resized(400, 300);
        assert_eq!(still(user("key F11")), [size]);
        let grab = |title: &str, user: &mut dyn FnMut(&str) -> Vec<UserEvent>| {
            let events = user("key ctrl+alt+g");
            assert!(!events.contains(&key(34, true)), "{title}: {events:?}");
        };
        grab("on", &mut user);
        assert_eq!(still(user("key F11")), [key(87, true), key(87, false)]);
        grab("off", &mut user);
        assert_eq!(still(user("key F11")).len(), 1);
        assert_eq!(still(user("key F11")).len(), 1);

        let size = UserEvent::Resized(600, 500);
        assert_eq!(still(user("windowsize 600 500")), [size]);
        // Blurred, the picture fills the window, and later it does not
        let events = user("mousemove --window %1 300 1");
        assert!(matches!(events[..], [UserEvent::Moved(16384, _)]));
        std::thread::sleep(PATIENCE);
        user("mousemove --window %1 0 250");
        assert_eq!(user("mousemove --window %1 300 2"), []);
    }
}
