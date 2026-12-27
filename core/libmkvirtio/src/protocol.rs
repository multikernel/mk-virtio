// SPDX-License-Identifier: Apache-2.0
//! Between a daemon and `mk-virtio run`, which has started it
//!
//! The daemon inherits a SOCK_SEQPACKET socket. Each of its messages is
//! answered by an errno (a native `i32`), and a device comes with it as a
//! descriptor (SCM_RIGHTS). Numbers in messages are in native byte order:
//!
//! | message | bytes                                                         |
//! |---------|---------------------------------------------------------------|
//! | create  | `u32` 1, `u32` virtio device ID, `u64` features, `u32` queues, `u32` queue size, `u32` length of the configuration, the configuration, the name of the device |
//! | ready   | `u32` 2                                                       |
//! | screen  | `u32` 3: the display device given by --screen comes with the answer |
//! | master  | `u32` 4, `u32` 1 to become the DRM master of that device, 0 to end it |
//!
//! The devices go away with the socket. A daemon that wants to wait for that
//! closes them, shuts its writing side down and reads until the end.

/// The number of the socket
pub const ENV_SOCKET: &str = "MK_VIRTIO_SOCKET";
/// What the daemon may create, separated by commas
pub const ENV_DEVICES: &str = "MK_VIRTIO_DEVICES";

pub const MAX_QUEUES: usize = 56;
pub const MAX_CONFIG: usize = 256;
/// With the byte that terminates it
pub const NAME_MAX: usize = 256;
pub const MAX_MESSAGE: usize = CREATE_HEADER + MAX_CONFIG + NAME_MAX;

const CREATE: u32 = 1;
const READY: u32 = 2;
const SCREEN: u32 = 3;
const MASTER: u32 = 4;
const CREATE_HEADER: usize = 28;

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Create(Create),
    Ready,
    Screen,
    Master(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Create {
    pub device: String,
    pub device_id: u32,
    pub features: u64,
    pub num_queues: u32,
    pub queue_size: u32,
    pub config: Vec<u8>,
}

pub fn is_device_name(name: &str) -> bool {
    !name.is_empty() && name.len() < NAME_MAX && !name.contains(['/', ',', '\0'])
}

impl Create {
    pub fn is_valid(&self) -> bool {
        is_device_name(&self.device)
            && (1..=MAX_QUEUES as u32).contains(&self.num_queues)
            && (1..=32768).contains(&self.queue_size)
            && self.config.len() <= MAX_CONFIG
    }
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let c = match self {
            Request::Create(c) => c,
            Request::Ready => return READY.to_ne_bytes().to_vec(),
            Request::Screen => return SCREEN.to_ne_bytes().to_vec(),
            Request::Master(on) => {
                return [MASTER, u32::from(*on)].map(u32::to_ne_bytes).concat();
            }
        };
        let mut m = CREATE.to_ne_bytes().to_vec();
        m.extend(c.device_id.to_ne_bytes());
        m.extend(c.features.to_ne_bytes());
        for v in [c.num_queues, c.queue_size, c.config.len() as u32] {
            m.extend(v.to_ne_bytes());
        }
        m.extend(&c.config);
        m.extend(c.device.as_bytes());
        m
    }

    /// None if anything about it is wrong
    pub fn decode(m: &[u8]) -> Option<Request> {
        let u32_at = |at: usize| Some(u32::from_ne_bytes(m.get(at..at + 4)?.try_into().ok()?));
        match u32_at(0)? {
            READY if m.len() == 4 => return Some(Request::Ready),
            SCREEN if m.len() == 4 => return Some(Request::Screen),
            MASTER if m.len() == 8 => return Some(Request::Master(u32_at(4)? != 0)),
            CREATE => {}
            _ => return None,
        }
        let (header, rest) = m.split_at_checked(CREATE_HEADER)?;
        let (config, device) = rest.split_at_checked(u32_at(24)? as usize)?;
        let create = Create {
            device_id: u32_at(4)?,
            features: u64::from_ne_bytes(header[8..16].try_into().ok()?),
            num_queues: u32_at(16)?,
            queue_size: u32_at(20)?,
            config: config.to_vec(),
            device: String::from_utf8(device.to_vec()).ok()?,
        };
        create.is_valid().then_some(Request::Create(create))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create() -> Create {
        Create {
            device: "blk@0".into(),
            device_id: 2,
            features: 1 << 40 | 3,
            num_queues: 1,
            queue_size: 256,
            config: vec![1, 2, 3],
        }
    }

    #[test]
    fn requests_survive_the_socket() {
        let largest = Create {
            device: "d".repeat(255),
            config: vec![7; 256],
            ..create()
        };
        for r in [
            Request::Ready,
            Request::Screen,
            Request::Master(true),
            Request::Master(false),
            Request::Create(create()),
            Request::Create(largest),
        ] {
            let m = r.encode();
            assert!(m.len() <= MAX_MESSAGE);
            assert_eq!(Request::decode(&m), Some(r));
        }
    }

    #[test]
    fn bad_requests_are_refused() {
        let named = |device: &str| Create {
            device: device.into(),
            ..create()
        };
        let sized = |num_queues, queue_size| Create {
            num_queues,
            queue_size,
            ..create()
        };
        let bad = [
            named(""),
            named("../rng"),
            named("a\0b"),
            named("a,b"),
            named(&"d".repeat(256)),
            sized(0, 256),
            sized(57, 256),
            sized(1, 0),
            sized(1, 32769),
            Create {
                config: vec![0; 257],
                ..create()
            },
        ];
        for c in bad {
            assert_eq!(
                Request::decode(&Request::Create(c.clone()).encode()),
                None,
                "{c:?}"
            );
        }
        let good = Request::Create(create()).encode();
        for len in 0..CREATE_HEADER + 4 {
            assert_eq!(Request::decode(&good[..len]), None);
        }
        let mut long_config = good;
        long_config[24..28].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert_eq!(Request::decode(&long_config), None);
        assert_eq!(Request::decode(&[9, 0, 0, 0]), None);
        assert_eq!(Request::decode(&[2, 0, 0, 0, 0]), None);
        assert_eq!(Request::decode(&[4, 0, 0, 0]), None);
    }
}
