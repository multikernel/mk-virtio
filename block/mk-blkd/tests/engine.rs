// SPDX-License-Identifier: Apache-2.0
mod common;
#[path = "common/ring.rs"]
mod ring;

use blkd::disk::{open, Format};
use blkd::engine::Engine;
use common::Tmp;
use ring::*;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const SIZE: usize = 1 << 20;

fn segment(sector: u64, sectors: u32, flags: u32) -> Vec<u8> {
    let mut s = sector.to_le_bytes().to_vec();
    s.extend_from_slice(&sectors.to_le_bytes());
    s.extend_from_slice(&flags.to_le_bytes());
    s
}

#[test]
fn read_write_flush_get_id() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    let data: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();

    let a = d.call(&mut engine, OUT, 3, &data, 0);
    assert_eq!((a.status, a.written), (OK, 1));
    assert!(disk.data.lock().unwrap()[1536..1536 + 4096] == data[..]);
    let a = d.call(&mut engine, IN, 3, &[], 4096);
    assert_eq!((a.status, a.written), (OK, 4097));
    assert!(a.data == data);
    assert_eq!(d.call(&mut engine, FLUSH, 0, &[], 0).status, OK);
    let a = d.call(&mut engine, GET_ID, 0, &[], 20);
    assert_eq!(
        (a.status, &a.data[..]),
        (OK, &b"blk@0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"[..])
    );
    assert!(d.interrupts() >= 4);
}

#[test]
fn write_zeroes_takes_several_segments() {
    let disk = TestDisk::new(SIZE);
    disk.data.lock().unwrap().fill(1);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    let mut data = segment(0, 1, 1);
    data.extend(segment(4, 2, 0));
    assert_eq!(d.call(&mut engine, WRITE_ZEROES, 0, &data, 0).status, OK);
    let got = disk.data.lock().unwrap();
    let zero = |sector: usize| {
        got[sector * 512..(sector + 1) * 512]
            .iter()
            .all(|b| *b == 0)
    };
    assert_eq!(
        [0, 1, 3, 4, 5, 6].map(zero),
        [true, false, false, true, true, false]
    );
}

#[test]
fn request_past_the_end_is_ioerr() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    let end = SIZE as u64 / 512;
    for sector in [end, end - 1, u64::MAX, u64::MAX / 512, 1 << 55] {
        assert_eq!(
            d.call(&mut engine, OUT, sector, &[1; 1024], 0).status,
            IOERR
        );
        assert_eq!(d.call(&mut engine, IN, sector, &[], 1024).status, IOERR);
        let zeroes = segment(sector, 2, 0);
        assert_eq!(
            d.call(&mut engine, WRITE_ZEROES, 0, &zeroes, 0).status,
            IOERR
        );
    }
    assert_eq!(d.call(&mut engine, IN, 0, &[], 100).status, IOERR);
    assert_eq!(
        d.call(&mut engine, WRITE_ZEROES, 0, &[0; 15], 0).status,
        IOERR
    );
    assert_eq!(
        disk.entered.load(Ordering::SeqCst),
        1,
        "only the flush after the start"
    );
}

#[test]
fn unknown_type_is_unsupp() {
    let mut engine = Engine::new(TestDisk::new(SIZE), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    assert_eq!(d.call(&mut engine, 99, 0, &[], 0).status, UNSUPP);
    assert_eq!(
        d.call(&mut engine, WRITE_ZEROES, 0, &segment(0, 1, 2), 0)
            .status,
        UNSUPP
    );
}

#[test]
fn request_without_header_or_status_is_a_bad_queue() {
    for (readable, writable) in [(15, 1), (16, 0)] {
        let mut engine = Engine::new(TestDisk::new(SIZE), false, "blk@0", 2);
        let mut d = Driver::default();
        engine.started();
        d.send_raw(vec![0; readable], writable);
        let end = Instant::now() + Duration::from_secs(5);
        while d.run(&mut engine).is_ok() {
            assert!(Instant::now() < end);
        }
    }
}

#[test]
fn readonly_refuses_writes() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), true, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    assert_eq!(d.call(&mut engine, OUT, 0, &[1; 512], 0).status, IOERR);
    assert_eq!(
        d.call(&mut engine, WRITE_ZEROES, 0, &segment(0, 1, 0), 0)
            .status,
        IOERR
    );
    assert_eq!(d.call(&mut engine, IN, 0, &[], 512).status, OK);
    assert!(disk.data.lock().unwrap().iter().all(|b| *b == 0));
}

#[test]
fn slow_disk_does_not_hold_up_the_queue() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    d.call(&mut engine, FLUSH, 0, &[], 0);
    disk.hold(true);
    let t = Instant::now();
    let head = d.send(OUT, 0, &[1; 512], 0);
    d.run(&mut engine).unwrap();
    assert!(t.elapsed() < Duration::from_millis(50) && !d.answered(head));
    disk.hold(false);
    assert_eq!(d.wait(&mut engine, head).status, OK);
}

#[test]
fn stop_does_not_wait_for_the_disk() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    d.call(&mut engine, FLUSH, 0, &[], 0);
    let before = disk.entered.load(Ordering::SeqCst);
    disk.hold(true);
    let head = d.send(IN, 0, &[], 512);
    d.run(&mut engine).unwrap();
    disk.wait_entered(before + 1);
    let t = Instant::now();
    engine.stopped();
    assert!(t.elapsed() < Duration::from_millis(50));
    disk.hold(false);

    // Its memory is gone, so the read must never be completed
    engine.started();
    let mut new = Driver::default();
    new.call(&mut engine, FLUSH, 0, &[], 0);
    assert!(!d.answered(head) && !new.answered(head));
}

#[test]
fn old_write_cannot_overtake_a_new_one() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 4);
    let mut old = Driver::default();
    engine.started();
    old.call(&mut engine, FLUSH, 0, &[], 0);
    let before = disk.entered.load(Ordering::SeqCst);
    disk.log.lock().unwrap().clear();
    disk.hold(true);
    old.send(OUT, 0, &[b'A'; 512], 0);
    old.run(&mut engine).unwrap();
    disk.wait_entered(before + 1);
    engine.stopped();

    engine.started();
    let mut new = Driver::default();
    let head = new.send(OUT, 0, &[b'B'; 512], 0);
    new.run(&mut engine).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        disk.entered.load(Ordering::SeqCst),
        before + 1,
        "B was started before A ended"
    );
    disk.hold(false);
    assert_eq!(new.wait(&mut engine, head).status, OK);
    assert!(disk.data.lock().unwrap()[..512].iter().all(|b| *b == b'B'));
    assert_eq!(*disk.log.lock().unwrap(), ["write", "flush", "write"]);
}

#[test]
fn failed_flush_stays_failed() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    assert_eq!(d.call(&mut engine, FLUSH, 0, &[], 0).status, OK);
    disk.fail_flush.store(true, Ordering::SeqCst);
    assert_eq!(d.call(&mut engine, FLUSH, 0, &[], 0).status, IOERR);
    disk.fail_flush.store(false, Ordering::SeqCst);
    assert_eq!(d.call(&mut engine, FLUSH, 0, &[], 0).status, IOERR);
    engine.stopped();
    engine.started();
    let mut d = Driver::default();
    assert_eq!(d.call(&mut engine, FLUSH, 0, &[], 0).status, IOERR);
    assert!(engine.shutdown().is_err());
}

#[test]
fn discard_only_when_offered() {
    let bit = 1u64 << 13;
    let tmp = Tmp::new();
    std::fs::write(tmp.path("raw"), vec![1u8; SIZE]).unwrap();
    let raw = open(&tmp.path("raw"), Format::Raw, false).unwrap();
    for (disk, offered) in [(raw.into(), true), (TestDisk::new(SIZE) as _, false)] {
        let mut engine = Engine::new(disk, false, "blk@0", 2);
        let mut d = Driver::default();
        assert_eq!(engine.features() & bit != 0, offered);
        engine.started();
        let status = d.call(&mut engine, DISCARD, 0, &segment(0, 8, 0), 0).status;
        assert_eq!(status, if offered { OK } else { UNSUPP });
    }
}

#[test]
fn config_tells_the_capacity() {
    let engine = Engine::new(TestDisk::new(SIZE), true, "blk@0", 2);
    let config = engine.config();
    assert_eq!(config.len(), 60);
    assert_eq!(config[..8], (SIZE as u64 / 512).to_le_bytes());
    assert_eq!(config[20..24], 512u32.to_le_bytes());
    assert!(engine.features() & 1 << 5 != 0, "read-only");
    assert!(engine.features() & 1 << 9 != 0, "flush");
}

#[test]
fn shutdown_flushes() {
    let disk = TestDisk::new(SIZE);
    let mut engine = Engine::new(disk.clone(), false, "blk@0", 2);
    let mut d = Driver::default();
    engine.started();
    d.call(&mut engine, FLUSH, 0, &[], 0);
    disk.hold(true);
    d.send(OUT, 0, &[1; 512], 0);
    d.run(&mut engine).unwrap();
    disk.hold(false);
    engine.shutdown().unwrap();
    let log = disk.log.lock().unwrap();
    assert_eq!(log[log.len() - 2..], ["write", "flush"]);
}
