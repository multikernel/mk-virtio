// SPDX-License-Identifier: Apache-2.0
//! What the outputs show, for viewers in other processes
//!
//! A viewer gets copies that the GPU makes: an instance may draw into the
//! buffer that it shows. There are a few of them, and one that is with the
//! viewer is left alone. If all are, the frame is skipped and the newest one
//! follows later, so the instance never waits for a viewer.

use mkgl::dmabuf::{DmaBuf, Sharing};
use mkgl::gl::{Frame, Gl};
use mkgl::headless::Contexts;
use std::collections::BTreeMap;
use std::io;
use std::os::fd::OwnedFd;
use std::rc::Rc;

/// One that is shown, one on its way, and one to draw into
const BUFFERS: usize = 3;

pub struct Exported {
    pub buffer: u32,
    pub size: (i32, i32),
    /// If the viewer has not seen the buffer yet
    pub new: Option<DmaBuf>,
    pub fence: OwnedFd,
}

/// Those who look at the outputs. Except for contexts(), all of this wants the
/// display's own context to be current
pub trait Viewers {
    fn contexts(&self) -> Rc<dyn Contexts>;
    /// Nobody looks at the output yet
    fn add(&mut self, output: usize) -> io::Result<()>;
    fn remove(&mut self, output: usize);
    fn show(&mut self, output: usize, frame: Option<&Frame>);
    /// The viewer reads a buffer no more. True if a frame was skipped, which
    /// is then to be shown again
    fn release(&mut self, output: usize, buffer: u32) -> bool;
    /// What has been shown since the last call, by output. None is black
    fn frames(&mut self) -> Vec<(usize, Option<Exported>)>;
}

struct Buffer {
    id: u32,
    texture: u32,
    size: (i32, i32),
    with_viewer: bool,
}

#[derive(Default)]
struct Export {
    buffers: Vec<Buffer>,
    ids: u32,
    skipped: bool,
}

impl Export {
    /// None if there is no buffer for it
    fn copy(&mut self, sharing: &Sharing, gl: &Gl, frame: &Frame) -> io::Result<Option<Exported>> {
        let size = (frame.width(), frame.height());
        self.buffers.retain(|b| {
            if b.size != size {
                gl.delete_texture(b.texture);
            }
            b.size == size
        });
        let mut new = None;
        let at = match self.buffers.iter().position(|b| !b.with_viewer) {
            Some(at) => at,
            None if self.buffers.len() == BUFFERS => return Ok(None),
            None => {
                let texture = gl.new_target(size.0, size.1);
                let exported = sharing.export(texture, size);
                new = Some(exported.inspect_err(|_| gl.delete_texture(texture))?);
                self.ids += 1;
                self.buffers.push(Buffer {
                    id: self.ids,
                    texture,
                    size,
                    with_viewer: false,
                });
                self.buffers.len() - 1
            }
        };
        let buffer = &mut self.buffers[at];
        gl.draw_into(buffer.texture, frame);
        let fence = sharing.fence(gl)?;
        buffer.with_viewer = true;
        Ok(Some(Exported {
            buffer: buffer.id,
            size,
            new,
            fence,
        }))
    }
}

pub struct Exports {
    contexts: Rc<dyn Contexts>,
    sharing: Sharing,
    outputs: BTreeMap<usize, Export>,
    frames: Vec<(usize, Option<Exported>)>,
}

impl Exports {
    pub fn new(contexts: Rc<dyn Contexts>) -> io::Result<Exports> {
        Ok(Exports {
            contexts,
            sharing: Sharing::new()?,
            outputs: BTreeMap::new(),
            frames: Vec::new(),
        })
    }
}

impl Viewers for Exports {
    fn contexts(&self) -> Rc<dyn Contexts> {
        self.contexts.clone()
    }

    fn add(&mut self, output: usize) -> io::Result<()> {
        self.outputs.insert(output, Export::default());
        Ok(())
    }

    fn remove(&mut self, output: usize) {
        self.frames.retain(|(n, _)| *n != output);
        for buffer in self
            .outputs
            .remove(&output)
            .into_iter()
            .flat_map(|e| e.buffers)
        {
            self.contexts.gl().delete_texture(buffer.texture);
        }
    }

    fn show(&mut self, output: usize, frame: Option<&Frame>) {
        let Some(export) = self.outputs.get_mut(&output) else {
            return;
        };
        export.skipped = false;
        let copy = |f| export.copy(&self.sharing, self.contexts.gl(), f);
        match frame.map(copy) {
            None => self.frames.push((output, None)),
            Some(Ok(Some(exported))) => self.frames.push((output, Some(exported))),
            Some(Ok(None)) => export.skipped = true,
            Some(Err(e)) => eprintln!("mk-gpud: output {output}: {e}"),
        }
    }

    fn release(&mut self, output: usize, buffer: u32) -> bool {
        let Some(export) = self.outputs.get_mut(&output) else {
            return false;
        };
        let mut buffers = export.buffers.iter_mut();
        if let Some(buffer) = buffers.find(|b| b.id == buffer) {
            buffer.with_viewer = false;
        }
        export.skipped
    }

    fn frames(&mut self) -> Vec<(usize, Option<Exported>)> {
        std::mem::take(&mut self.frames)
    }
}
