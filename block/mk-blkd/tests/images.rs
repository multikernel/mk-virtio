// SPDX-License-Identifier: Apache-2.0
//! Images as qemu-img makes and checks them

mod common;

use blkd::disk::{open, Disk, Format};
use common::{have_qemu, image, qemu_img, Rng, Tmp};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const MIB: u64 = 1 << 20;
const THREADS: u64 = 4;
const SPAN: u64 = 8 * MIB;

/// Data, zeroes and holes
fn source(path: &Path) -> Vec<u8> {
    let mut rng = Rng::new(7);
    let mut data = vec![0u8; (THREADS * SPAN) as usize];
    for chunk in data.chunks_mut(100_000) {
        if rng.below(3) > 0 {
            chunk.iter_mut().for_each(|b| *b = rng.below(7) as u8);
        }
    }
    fs::write(path, &data).unwrap();
    data
}

fn random_ops(disk: &dyn Disk, base: u64, model: &mut [u8]) {
    let mut rng = Rng::new(base + 1);
    let mut buf = vec![0u8; 300_000];
    for _ in 0..2500 {
        let len = match rng.below(4) {
            0 => rng.below(300_000),
            _ => 512 * (1 + rng.below(16)),
        };
        let at = rng.below(SPAN - len);
        let (from, to) = (at as usize, (at + len) as usize);
        match rng.below(20) {
            0..=8 => {
                buf[..len as usize].fill(rng.below(256) as u8);
                disk.write_at(&buf[..len as usize], base + at).unwrap();
                model[from..to].copy_from_slice(&buf[..len as usize]);
            }
            9..=16 => {
                disk.read_at(&mut buf[..len as usize], base + at).unwrap();
                assert!(buf[..len as usize] == model[from..to], "read {at}+{len}");
            }
            17 | 18 => {
                disk.write_zeroes(base + at, len, rng.below(2) == 0)
                    .unwrap();
                model[from..to].fill(0);
            }
            _ => disk.flush().unwrap(),
        }
    }
}

fn check_random_ops(tmp: &Tmp, name: &str, format: Format, model: &mut [u8]) {
    let path = tmp.path(name);
    let disk = open(&path, format, false).unwrap();
    assert_eq!(disk.size(), THREADS * SPAN);
    std::thread::scope(|s| {
        for (i, part) in model.chunks_mut(SPAN as usize).enumerate() {
            let disk = &*disk;
            s.spawn(move || random_ops(disk, i as u64 * SPAN, part));
        }
    });
    disk.flush().unwrap();
    drop(disk);

    let want = tmp.path(&format!("{name}.want"));
    fs::write(&want, &model).unwrap();
    let fmt = if format == Format::Raw {
        "raw"
    } else {
        "qcow2"
    };
    if format == Format::Qcow2 {
        qemu_img(&["check", path.to_str().unwrap()]);
    }
    qemu_img(&[
        "compare",
        "-f",
        fmt,
        "-F",
        "raw",
        path.to_str().unwrap(),
        want.to_str().unwrap(),
    ]);
}

fn random_ops_match_model(create: &[&str], format: Format) {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    let raw = tmp.path("source.raw");
    let mut model = source(&raw);
    let image = tmp.path("image");
    let mut args = vec!["convert", "-f", "raw"];
    args.extend_from_slice(create);
    args.extend_from_slice(&[raw.to_str().unwrap(), image.to_str().unwrap()]);
    qemu_img(&args);
    check_random_ops(&tmp, "image", format, &mut model);
}

#[test]
fn random_ops_match_model_raw() {
    random_ops_match_model(&["-O", "raw"], Format::Raw);
}

#[test]
fn random_ops_match_model_qcow2() {
    random_ops_match_model(&["-O", "qcow2"], Format::Qcow2);
}

#[test]
fn random_ops_match_model_compressed() {
    random_ops_match_model(&["-O", "qcow2", "-c"], Format::Qcow2);
}

#[test]
fn random_ops_match_model_old_version() {
    random_ops_match_model(&["-O", "qcow2", "-o", "compat=0.10"], Format::Qcow2);
}

#[test]
fn snapshot_is_untouched() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    let raw = tmp.path("source.raw");
    let mut model = source(&raw);
    let path = tmp.path("image");
    let (r, p) = (raw.to_str().unwrap(), path.to_str().unwrap());
    qemu_img(&["convert", "-f", "raw", "-O", "qcow2", r, p]);
    qemu_img(&["snapshot", "-c", "s1", p]);
    check_random_ops(&tmp, "image", Format::Qcow2, &mut model);
    let old = tmp.path("s1.raw");
    qemu_img(&["convert", "-l", "s1", "-O", "raw", p, old.to_str().unwrap()]);
    assert!(fs::read(old).unwrap() == fs::read(raw).unwrap());
}

fn refused(tmp: &Tmp, name: &str) -> String {
    let path = tmp.path(name);
    let before = fs::read(&path).unwrap();
    let err = open(&path, Format::Qcow2, false)
        .err()
        .expect("opened")
        .to_string();
    assert!(before == fs::read(&path).unwrap());
    assert!(err.contains(path.to_str().unwrap()), "{err}");
    err
}

#[test]
fn refuses_backing_file() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    image(&tmp, "base", &[], "1M");
    let base = tmp.path("base");
    image(
        &tmp,
        "top",
        &["-b", base.to_str().unwrap(), "-F", "qcow2"],
        "1M",
    );
    assert!(refused(&tmp, "top").contains("backing file"));
}

#[test]
fn refuses_external_data_file() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    let opt = format!("data_file={}", tmp.path("data").to_str().unwrap());
    image(&tmp, "top", &["-o", &opt], "1M");
    assert!(refused(&tmp, "top").contains("external data file"));
}

#[test]
fn refuses_zstd() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    image(&tmp, "top", &["-o", "compression_type=zstd"], "1M");
    assert!(refused(&tmp, "top").contains("zstd"));
}

/// Served as it is, the guest would see the ciphertext and write over it
#[test]
fn refuses_encryption() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    let secret = [
        "--object",
        "secret,id=s,data=abc",
        "-o",
        "encrypt.format=luks,encrypt.key-secret=s,encrypt.iter-time=10",
    ];
    image(&tmp, "top", &secret, "1M");
    assert!(refused(&tmp, "top").contains("encrypted"));
}

#[test]
fn refuses_what_is_no_qcow2() {
    let tmp = Tmp::new();
    fs::write(tmp.path("raw"), vec![0u8; 4096]).unwrap();
    assert!(refused(&tmp, "raw").contains("not a qcow2 image"));
    fs::write(tmp.path("short"), b"QFI").unwrap();
    assert!(refused(&tmp, "short").contains("not a qcow2 image"));
}

/// A guest that owns a raw disk can write any header into it
#[test]
fn raw_with_qcow2_header_stays_raw() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    image(&tmp, "top", &["-b", "/etc/passwd", "-F", "raw", "-u"], "1M");
    let bytes = fs::read(tmp.path("top")).unwrap();
    let disk = open(&tmp.path("top"), Format::Raw, false).unwrap();
    let mut buf = vec![0u8; 4096];
    disk.read_at(&mut buf, 0).unwrap();
    assert!(buf == bytes[..4096]);
    assert_eq!(disk.size(), bytes.len() as u64 / 512 * 512);
}

#[test]
fn second_writer_is_refused() {
    let tmp = Tmp::new();
    let path = tmp.path("disk.raw");
    fs::write(&path, vec![0u8; 4096]).unwrap();

    let first = open(&path, Format::Raw, false).unwrap();
    for readonly in [false, true] {
        let err = open(&path, Format::Raw, readonly)
            .err()
            .expect("opened twice");
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
    }
    drop(first);
    let a = open(&path, Format::Raw, true).unwrap();
    let _b = open(&path, Format::Raw, true).unwrap();
    assert!(open(&path, Format::Raw, false).is_err());
    drop(a);
}

#[test]
fn qemu_and_we_exclude_each_other() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    image(&tmp, "disk", &[], "1M");
    let path = tmp.path("disk");
    let write = || {
        Command::new("qemu-io")
            .args(["-f", "qcow2", "-c", "write 0 512"])
            .arg(&path)
            .output()
            .unwrap()
    };
    let disk = open(&path, Format::Qcow2, false).unwrap();
    assert!(!write().status.success());
    drop(disk);
    assert!(write().status.success());

    let mut qemu = Command::new("qemu-io")
        .args(["-f", "qcow2"])
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Its answer means that the image is open
    qemu.stdin.as_mut().unwrap().write_all(b"length\n").unwrap();
    let mut answer = [0u8; 1];
    qemu.stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut answer)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let err = open(&path, Format::Qcow2, false)
        .err()
        .expect("opened under qemu");
    assert_eq!(err.kind(), ErrorKind::WouldBlock);
    drop(qemu.stdin.take());
    qemu.wait().unwrap();
    open(&path, Format::Qcow2, false).unwrap();
}

#[test]
fn readonly_never_writes() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    image(&tmp, "disk", &[], "1M");
    fs::write(tmp.path("disk.raw"), vec![1u8; 4096]).unwrap();
    for (name, format) in [("disk", Format::Qcow2), ("disk.raw", Format::Raw)] {
        let path = tmp.path(name);
        let before = fs::read(&path).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms).unwrap();
        let disk = open(&path, format, true).unwrap();
        let denied = |r: std::io::Result<()>| {
            assert_eq!(r.err().unwrap().kind(), ErrorKind::PermissionDenied)
        };
        denied(disk.write_at(&[2u8; 512], 0));
        denied(disk.write_zeroes(0, 512, true));
        denied(disk.discard(0, 512));
        disk.read_at(&mut [0u8; 512], 0).unwrap();
        disk.flush().unwrap();
        drop(disk);
        assert!(before == fs::read(&path).unwrap());
    }
}

#[test]
fn raw_discard_frees_space() {
    use std::os::unix::fs::MetadataExt;
    let tmp = Tmp::new();
    let path = tmp.path("disk.raw");
    fs::write(&path, vec![1u8; MIB as usize]).unwrap();
    let disk = open(&path, Format::Raw, false).unwrap();
    assert!(disk.can_discard());
    disk.flush().unwrap();
    let before = fs::metadata(&path).unwrap().blocks();
    disk.discard(0, MIB / 2).unwrap();
    assert!(fs::metadata(&path).unwrap().blocks() < before);
    assert_eq!(fs::metadata(&path).unwrap().len(), MIB);
}

#[test]
fn an_open_image_needs_the_right_mode() {
    let tmp = Tmp::new();
    let path = tmp.path("raw");
    std::fs::write(&path, [7; 512]).unwrap();
    let read = || std::fs::File::open(&path).unwrap();
    let write = || std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    assert!(blkd::disk::open_file(read(), Format::Raw, false).is_err());
    assert!(blkd::disk::open_file(write(), Format::Raw, true).is_err());
    let disk = blkd::disk::open_file(read(), Format::Raw, true).unwrap();
    let mut data = [0; 512];
    disk.read_at(&mut data, 0).unwrap();
    assert_eq!(data, [7; 512]);
}
