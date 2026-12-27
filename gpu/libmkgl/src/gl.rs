// SPDX-License-Identifier: Apache-2.0
//! What we draw ourselves: the frames of the instance, into windows and onto
//! the screen
//!
//! Everything here works on the GL context that is current, which must be one
//! of the display's own.

use std::ffi::{c_int, c_uint, c_void};
use std::io;

use crate::library;
use crate::library::Symbol;

const COLOR_BUFFER_BIT: c_uint = 0x4000;
const COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const DRAW_FRAMEBUFFER: c_uint = 0x8CA9;
const DRAW_FRAMEBUFFER_BINDING: c_uint = 0x8CA6;
const FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
const LINEAR: c_uint = 0x2601;
const PACK_ALIGNMENT: c_uint = 0x0D05;
const READ_FRAMEBUFFER: c_uint = 0x8CA8;
const RENDERBUFFER: c_uint = 0x8D41;
const RGBA: c_uint = 0x1908;
const RGBA8: c_uint = 0x8058;
pub const TEXTURE_2D: c_uint = 0x0DE1;
const TEXTURE_MAG_FILTER: c_uint = 0x2800;
const TEXTURE_MIN_FILTER: c_uint = 0x2801;
const UNSIGNED_BYTE: c_uint = 0x1401;

library! {
    Functions {
        fn glBindFramebuffer(c_uint, c_uint);
        fn glBindRenderbuffer(c_uint, c_uint);
        fn glBindTexture(c_uint, c_uint);
        fn glBlitFramebuffer(c_int, c_int, c_int, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint);
        fn glCheckFramebufferStatus(c_uint) -> c_uint;
        fn glClear(c_uint);
        fn glClearColor(f32, f32, f32, f32);
        fn glDeleteFramebuffers(c_int, *const c_uint);
        fn glDeleteRenderbuffers(c_int, *const c_uint);
        fn glDeleteTextures(c_int, *const c_uint);
        fn glFlush();
        fn glFramebufferRenderbuffer(c_uint, c_uint, c_uint, c_uint);
        fn glFramebufferTexture2D(c_uint, c_uint, c_uint, c_uint, c_int);
        fn glGenFramebuffers(c_int, *mut c_uint);
        fn glGenRenderbuffers(c_int, *mut c_uint);
        fn glGenTextures(c_int, *mut c_uint);
        fn glGetIntegerv(c_uint, *mut c_int);
        fn glPixelStorei(c_uint, c_int);
        fn glReadPixels(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void);
        fn glRenderbufferStorage(c_uint, c_uint, c_int, c_int);
        fn glTexImage2D(c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void);
        fn glTexParameteri(c_uint, c_uint, c_int);
        fn glViewport(c_int, c_int, c_int, c_int);
    }
}

/// A picture in a texture. @top and @bottom are the rows of the texture where
/// it begins and ends: some textures have their first row at the bottom
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub texture: c_uint,
    /// Of all of the texture
    pub size: (i32, i32),
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

impl Frame {
    /// The part of a texture at @x, @y from its upper left corner, or none if
    /// that is outside
    pub fn new(
        texture: c_uint,
        size: (u32, u32),
        first_row_at_bottom: bool,
        [x, y, width, height]: [u32; 4],
    ) -> Option<Frame> {
        let (w, h) = (i32::try_from(size.0).ok()?, i32::try_from(size.1).ok()?);
        let end = |at: u32, len: u32, max: i32| at.saturating_add(len).min(max as u32) as i32;
        let (right, bottom) = (end(x, width, w), end(y, height, h));
        let (left, top) = (i32::try_from(x).ok()?, i32::try_from(y).ok()?);
        let (top, bottom) = match first_row_at_bottom {
            _ if left >= right || top >= bottom => return None,
            true => (h - top, h - bottom),
            false => (top, bottom),
        };
        Some(Frame {
            texture,
            size: (w, h),
            left,
            right,
            top,
            bottom,
        })
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).abs()
    }
}

/// Pixels in rows from top to bottom: red, green, blue, and one that is unused
#[derive(Debug, PartialEq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

/// Where a picture of one size goes in an area of another if it keeps its
/// shape: x, y, width, height
pub fn letterbox(width: i32, height: i32, area_w: i32, area_h: i32) -> (i32, i32, i32, i32) {
    let [w, h, area_w, area_h] = [width, height, area_w, area_h].map(i64::from);
    if w <= 0 || h <= 0 {
        return (0, 0, 0, 0);
    }
    let (fit_w, fit_h) = match area_w * h <= area_h * w {
        true => (area_w, area_w * h / w),
        false => (area_h * w / h, area_h),
    };
    let (x, y) = ((area_w - fit_w) / 2, (area_h - fit_h) / 2);
    (x as i32, y as i32, fit_w as i32, fit_h as i32)
}

pub struct Gl(Functions);

impl Gl {
    /// # Safety
    /// @symbol must find the functions of a GL
    pub unsafe fn load(symbol: impl Fn(&std::ffi::CStr) -> Option<Symbol>) -> io::Result<Gl> {
        Functions::load(symbol).map(Gl)
    }

    /// Let other contexts see what was drawn in this one
    pub fn flush(&self) {
        // SAFETY: no memory is involved
        unsafe { (self.0.glFlush)() }
    }

    pub fn set_viewport(&self, width: i32, height: i32) {
        // SAFETY: no memory is involved
        unsafe { (self.0.glViewport)(0, 0, width, height) }
    }

    pub fn clear(&self) {
        // SAFETY: no memory is involved
        unsafe {
            (self.0.glClearColor)(0.0, 0.0, 0.0, 1.0);
            (self.0.glClear)(COLOR_BUFFER_BIT);
        }
    }

    /// Call @f with the frame's texture to read from, if that is possible.
    /// Framebuffer objects are not shared between contexts, textures are
    fn reading<T>(&self, frame: &Frame, f: impl FnOnce() -> T) -> Option<T> {
        let gl = &self.0;
        let mut fbo = 0;
        // SAFETY: @fbo has room for the one that is asked for
        unsafe {
            (gl.glGenFramebuffers)(1, &mut fbo);
            (gl.glBindFramebuffer)(READ_FRAMEBUFFER, fbo);
            (gl.glFramebufferTexture2D)(
                READ_FRAMEBUFFER,
                COLOR_ATTACHMENT0,
                TEXTURE_2D,
                frame.texture,
                0,
            );
            let status = (gl.glCheckFramebufferStatus)(READ_FRAMEBUFFER);
            let result = (status == FRAMEBUFFER_COMPLETE).then(f);
            (gl.glBindFramebuffer)(READ_FRAMEBUFFER, 0);
            (gl.glDeleteFramebuffers)(1, &fbo);
            result
        }
    }

    /// Copy between the framebuffers that are bound, given two corners each
    fn copy(&self, from: [i32; 4], to: [i32; 4]) {
        let ([a, b, c, d], [e, f, g, h]) = (from, to);
        // SAFETY: no memory is involved
        unsafe { (self.0.glBlitFramebuffer)(a, b, c, d, e, f, g, h, COLOR_BUFFER_BIT, LINEAR) }
    }

    /// Fill the framebuffer that is drawn to with a frame that keeps its shape
    pub fn draw(&self, frame: &Frame, width: i32, height: i32) {
        self.clear();
        let (x, y, w, h) = letterbox(frame.width(), frame.height(), width, height);
        // A window's first row is at the bottom
        let from = [frame.left, frame.bottom, frame.right, frame.top];
        self.reading(frame, || self.copy(from, [x, y, x + w, y + h]));
    }

    /// Fill the framebuffer that is drawn to with a blurred frame, whose shape
    /// is not kept: for one that no longer fits
    pub fn draw_blurred(&self, frame: &Frame, width: i32, height: i32) {
        /// Each level has half the size of the one before, so that five of them
        /// spread a pixel over some sixty
        const LEVELS: usize = 5;
        let gl = &self.0;
        let half = |n: i32| (n / 2).max(1);
        let mut sizes = [(half(frame.width()), half(frame.height())); LEVELS];
        for i in 1..LEVELS {
            sizes[i] = (half(sizes[i - 1].0), half(sizes[i - 1].1));
        }
        let (mut fbos, mut colors) = ([0; LEVELS], [0; LEVELS]);
        let mut target = 0;
        // SAFETY: the arrays have room for as many as are asked for
        unsafe {
            (gl.glGetIntegerv)(DRAW_FRAMEBUFFER_BINDING, &mut target);
            (gl.glGenFramebuffers)(LEVELS as c_int, fbos.as_mut_ptr());
            (gl.glGenRenderbuffers)(LEVELS as c_int, colors.as_mut_ptr());
            for i in 0..LEVELS {
                (gl.glBindRenderbuffer)(RENDERBUFFER, colors[i]);
                (gl.glRenderbufferStorage)(RENDERBUFFER, RGBA8, sizes[i].0, sizes[i].1);
                (gl.glBindFramebuffer)(DRAW_FRAMEBUFFER, fbos[i]);
                (gl.glFramebufferRenderbuffer)(
                    DRAW_FRAMEBUFFER,
                    COLOR_ATTACHMENT0,
                    RENDERBUFFER,
                    colors[i],
                );
            }
            (gl.glBindRenderbuffer)(RENDERBUFFER, 0);
        }
        let all = |i: usize| [0, 0, sizes[i].0, sizes[i].1];
        let bind = |target, fbo| {
            // SAFETY: no memory is involved
            unsafe { (gl.glBindFramebuffer)(target, fbo) }
        };
        bind(DRAW_FRAMEBUFFER, fbos[0]);
        self.clear();
        let from = [frame.left, frame.bottom, frame.right, frame.top];
        self.reading(frame, || self.copy(from, all(0)));
        let step = |from: usize, to: usize| {
            bind(READ_FRAMEBUFFER, fbos[from]);
            bind(DRAW_FRAMEBUFFER, fbos[to]);
            self.copy(all(from), all(to));
        };
        // Halved with a linear filter, a level has the average of each four
        // pixels, and doubled again it spreads that over their neighbours
        (1..LEVELS).for_each(|i| step(i - 1, i));
        (0..LEVELS - 1).rev().for_each(|i| step(i + 1, i));
        bind(READ_FRAMEBUFFER, fbos[0]);
        bind(DRAW_FRAMEBUFFER, target as c_uint);
        self.copy(all(0), [0, 0, width, height]);
        bind(READ_FRAMEBUFFER, 0);
        // SAFETY: as many as were asked for
        unsafe {
            (gl.glDeleteFramebuffers)(LEVELS as c_int, fbos.as_ptr());
            (gl.glDeleteRenderbuffers)(LEVELS as c_int, colors.as_ptr());
        }
    }

    pub fn read(&self, frame: &Frame) -> io::Result<Image> {
        let (width, height) = (frame.width() as usize, frame.height() as usize);
        let mut pixels = Vec::new();
        let enough = pixels.try_reserve_exact(4 * width * height);
        enough.map_err(|_| io::ErrorKind::OutOfMemory)?;
        pixels.resize(4 * width * height, 0);
        let read = self.reading(frame, || {
            let (x, y) = (frame.left, frame.top.min(frame.bottom));
            let (w, h) = (frame.width(), frame.height());
            let to = pixels.as_mut_ptr().cast();
            // SAFETY: there is room for four bytes for each pixel
            unsafe {
                (self.0.glPixelStorei)(PACK_ALIGNMENT, 1);
                (self.0.glReadPixels)(x, y, w, h, RGBA, UNSIGNED_BYTE, to);
            }
        });
        read.ok_or_else(|| io::Error::other("the frame cannot be read"))?;
        if frame.top > frame.bottom {
            let rows: Vec<_> = pixels.chunks_exact(4 * width).rev().collect();
            pixels = rows.concat();
        }
        Ok(Image {
            width,
            height,
            pixels,
        })
    }

    /// A texture, with these pixels if there are any
    pub fn new_texture(&self, image: Option<&Image>) -> c_uint {
        let gl = &self.0;
        let mut texture = 0;
        // SAFETY: @texture has room for one, and the image for its size
        unsafe {
            (gl.glGenTextures)(1, &mut texture);
            (gl.glBindTexture)(TEXTURE_2D, texture);
            for filter in [TEXTURE_MIN_FILTER, TEXTURE_MAG_FILTER] {
                (gl.glTexParameteri)(TEXTURE_2D, filter, LINEAR as c_int);
            }
            if let Some(i) = image {
                assert_eq!(i.pixels.len(), 4 * i.width * i.height);
                let (w, h) = (i.width as c_int, i.height as c_int);
                let pixels = i.pixels.as_ptr().cast();
                let format = RGBA8 as c_int;
                (gl.glTexImage2D)(TEXTURE_2D, 0, format, w, h, 0, RGBA, UNSIGNED_BYTE, pixels);
            }
        }
        texture
    }

    /// A texture to draw into
    pub fn new_target(&self, width: i32, height: i32) -> c_uint {
        let texture = self.new_texture(None);
        let (format, none) = (RGBA8 as c_int, std::ptr::null());
        // SAFETY: the new texture is bound, and has no pixels yet
        unsafe {
            (self.0.glTexImage2D)(
                TEXTURE_2D,
                0,
                format,
                width,
                height,
                0,
                RGBA,
                UNSIGNED_BYTE,
                none,
            )
        }
        texture
    }

    /// Copy a frame into a texture of its size, with the first row at the bottom
    pub fn draw_into(&self, target: c_uint, frame: &Frame) {
        let gl = &self.0;
        let mut fbo = 0;
        // SAFETY: @fbo has room for the one that is asked for
        unsafe {
            (gl.glGenFramebuffers)(1, &mut fbo);
            (gl.glBindFramebuffer)(DRAW_FRAMEBUFFER, fbo);
            (gl.glFramebufferTexture2D)(DRAW_FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, target, 0);
        }
        let from = [frame.left, frame.bottom, frame.right, frame.top];
        self.reading(frame, || {
            self.copy(from, [0, 0, frame.width(), frame.height()])
        });
        // SAFETY: it is ours
        unsafe {
            (gl.glBindFramebuffer)(DRAW_FRAMEBUFFER, 0);
            (gl.glDeleteFramebuffers)(1, &fbo);
        }
    }

    pub fn delete_texture(&self, texture: c_uint) {
        // SAFETY: it is one
        unsafe { (self.0.glDeleteTextures)(1, &texture) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::{Contexts, Headless};

    #[test]
    fn pictures_keep_their_shape() {
        assert_eq!(letterbox(1920, 1080, 1920, 1200), (0, 60, 1920, 1080));
        assert_eq!(letterbox(100, 200, 400, 200), (150, 0, 100, 200));
        assert_eq!(letterbox(0, 200, 400, 200), (0, 0, 0, 0));
        let huge = letterbox(i32::MAX, 1, i32::MAX, i32::MAX);
        assert_eq!(huge, (0, i32::MAX / 2, i32::MAX, 1));
    }

    #[test]
    fn frames_are_inside_their_texture() {
        let rows = |flipped, area| {
            let frame = Frame::new(1, (100, 50), flipped, area)?;
            Some((frame.left, frame.right, frame.top, frame.bottom))
        };
        assert_eq!(rows(false, [10, 5, 20, 10]), Some((10, 30, 5, 15)));
        assert_eq!(rows(true, [10, 5, 20, 10]), Some((10, 30, 45, 35)));
        assert_eq!(rows(false, [90, 0, u32::MAX, 99]), Some((90, 100, 0, 50)));
        assert_eq!(rows(false, [100, 0, 1, 1]), None);
        assert_eq!(rows(false, [u32::MAX, 0, 1, 1]), None);
        assert_eq!(rows(true, [0, 0, 10, 0]), None);
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const BLACK: [u8; 4] = [0, 0, 0, 255];

    /// The picture that @draw makes, 40 by 40 and as one sees it
    fn drawn(gl: &Gl, draw: impl Fn(&Gl)) -> Image {
        let empty = Image {
            width: 40,
            height: 40,
            pixels: vec![9; 40 * 40 * 4],
        };
        let texture = gl.new_texture(Some(&empty));
        let mut fbo = 0;
        // SAFETY: there is room for one
        unsafe {
            (gl.0.glGenFramebuffers)(1, &mut fbo);
            (gl.0.glBindFramebuffer)(DRAW_FRAMEBUFFER, fbo);
            (gl.0.glFramebufferTexture2D)(
                DRAW_FRAMEBUFFER,
                COLOR_ATTACHMENT0,
                TEXTURE_2D,
                texture,
                0,
            );
        }
        gl.set_viewport(40, 40);
        draw(gl);
        let frame = Frame::new(texture, (40, 40), true, [0, 0, 40, 40]).unwrap();
        let image = gl.read(&frame).unwrap();
        // SAFETY: the one from above
        unsafe { (gl.0.glDeleteFramebuffers)(1, &fbo) };
        gl.delete_texture(texture);
        image
    }

    #[test]
    fn pictures_are_drawn_the_right_way_up() {
        let contexts = match Headless::new() {
            Ok(contexts) => contexts,
            Err(e) => return eprintln!("skipped, there is no GL: {e}"),
        };
        let gl = contexts.gl();
        // Red above blue
        let half = |colour: [u8; 4]| colour.repeat(640 * 160);
        let picture = Image {
            width: 640,
            height: 320,
            pixels: [half(RED), half(BLUE)].concat(),
        };
        let texture = gl.new_texture(Some(&picture));
        let frame = |flipped| Frame::new(texture, (640, 320), flipped, [0, 0, 640, 320]).unwrap();
        let row = |image: &Image, y: usize| -> [u8; 4] {
            let at = 4 * (40 * y + 20);
            image.pixels[at..at + 4].try_into().unwrap()
        };
        assert_eq!(gl.read(&frame(false)).unwrap(), picture);
        for (flipped, above, below) in [(false, RED, BLUE), (true, BLUE, RED)] {
            let image = drawn(gl, |gl| gl.draw(&frame(flipped), 40, 40));
            let rows = [5, 13, 26, 35].map(|y| row(&image, y));
            assert_eq!(rows, [BLACK, above, below, BLACK]);

            let image = drawn(gl, |gl| gl.draw_blurred(&frame(flipped), 40, 40));
            let near = |y: usize, colour: [u8; 4]| {
                let other = if colour == RED { 2 } else { 0 };
                let main = 2 - other;
                let pixel = row(&image, y);
                assert!(pixel[main] > pixel[other], "{y}: {pixel:?}");
                assert!(pixel[other] > 0, "{y} is not blurred: {pixel:?}");
            };
            near(19, above);
            near(20, below);
        }
        assert!(contexts.make_current(std::ptr::null_mut()));
        gl.delete_texture(texture);
    }
}
