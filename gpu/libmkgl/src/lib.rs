// SPDX-License-Identifier: Apache-2.0
//! What mk-gpud and mk-viewer both do with the GL: draw frames, and pass them
//! from one to the other

// The handles of EGL are pointers, but it is EGL that knows what to do with them
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod dmabuf;
pub mod egl;
pub mod gl;
pub mod headless;
pub mod library;
