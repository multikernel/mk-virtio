// SPDX-License-Identifier: Apache-2.0
//! The device side of the virtio devices of a multikernel instance
//!
//! `mk-virtio run` starts a daemon without privileges. It connects to the
//! [`Instance`], creates its [`Device`]s and hands them to [`serve`].

#[cfg(target_endian = "big")]
compile_error!("virtio is little endian, and so is this code");

mod device;
#[cfg(test)]
mod device_tests;
mod instance;
mod memory;
pub mod protocol;
mod queue;
mod serve;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod vduse;

pub use device::{ConfigHandler, Device, DeviceDesc, DeviceQueue, Event};
pub use instance::{Instance, Screen};
pub use memory::Buffer;
pub use queue::{Chain, F_EVENT_IDX, F_INDIRECT_DESC, MAX_BUFFERS};
pub use serve::{serve, Backend, Exit};
