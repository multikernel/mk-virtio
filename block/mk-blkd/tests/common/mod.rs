// SPDX-License-Identifier: Apache-2.0
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// A directory that goes away with the test
pub struct Tmp(PathBuf);

impl Tmp {
    pub fn new() -> Tmp {
        Tmp::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")))
    }

    /// In memory where there is any
    pub fn new_fast() -> Tmp {
        match Path::new("/dev/shm") {
            shm if shm.is_dir() => Tmp::new_in(shm),
            _ => Tmp::new(),
        }
    }

    fn new_in(parent: &Path) -> Tmp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("mk-blkd-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Tmp(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// xorshift, for runs that can be repeated
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

pub fn have_qemu() -> bool {
    let found = ["qemu-img", "qemu-io"]
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !found {
        eprintln!("skipped: no qemu-img and qemu-io");
    }
    found
}

pub fn qemu_img(args: &[&str]) {
    let out = Command::new("qemu-img").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "qemu-img {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An empty qcow2 image
pub fn image(tmp: &Tmp, name: &str, options: &[&str], size: &str) {
    let path = tmp.path(name);
    let mut args = vec!["create", "-q", "-f", "qcow2"];
    args.extend_from_slice(options);
    args.extend_from_slice(&[path.to_str().unwrap(), size]);
    qemu_img(&args);
}
