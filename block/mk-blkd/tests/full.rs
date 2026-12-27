// SPDX-License-Identifier: Apache-2.0
//! In a process of its own, as the limit holds for all of it
mod common;
#[path = "common/ring.rs"]
mod ring;

use blkd::disk::{open, Format};
use blkd::engine::Engine;
use common::{have_qemu, image, Tmp};
use ring::*;
use std::process::Command;

#[test]
fn write_error_reaches_the_guest_and_image_survives() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    image(&tmp, "disk", &[], "64M");
    let path = tmp.path("disk");
    let mut engine = Engine::new(
        open(&path, Format::Qcow2, false).unwrap().into(),
        false,
        "d",
        4,
    );
    let mut d = Driver::default();
    engine.started();

    // Room for a few clusters, then none, as on a full file system
    let limit = libc::rlimit {
        rlim_cur: 5 << 20,
        rlim_max: libc::RLIM_INFINITY,
    };
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
    let write = |d: &mut Driver, engine: &mut Engine, i: u64| {
        d.call(engine, OUT, i * 128, &[i as u8 + 1; 65536], 0)
            .status
    };
    assert_eq!(write(&mut d, &mut engine, 0), OK);
    assert_eq!(d.call(&mut engine, FLUSH, 0, &[], 0).status, OK);
    let failed = (1..200)
        .filter(|i| write(&mut d, &mut engine, *i) == IOERR)
        .count();
    assert!(failed > 100, "{failed} failed");
    let a = d.call(&mut engine, IN, 0, &[], 65536);
    assert!(a.status == OK && a.data.iter().all(|b| *b == 1));
    let _ = engine.shutdown();

    let out = Command::new("qemu-img")
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(matches!(out.status.code(), Some(0 | 3)), "{text}");
}
