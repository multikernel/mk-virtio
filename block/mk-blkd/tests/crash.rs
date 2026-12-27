// SPDX-License-Identifier: Apache-2.0
//! What an image is worth after the host lost its power, or the daemon its life

mod common;

use blkd::disk::{open, Disk, Format};
use blkd::qcow2::Qcow2Disk;
use common::{have_qemu, image, qemu_img, Rng, Tmp};
use imago::io_buffers::{IoVector, IoVectorMut};
use imago::storage::drivers::CommonStorageHelper;
use imago::storage::PreallocateMode;
use imago::Storage;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PAGE: usize = 4096;
const BLOCK: u64 = 512;

enum Entry {
    Write(usize, Vec<u8>),
    Sync,
}

#[derive(Default)]
struct Log {
    data: Mutex<Vec<u8>>,
    entries: Mutex<Vec<Entry>>,
}

/// A file in memory that remembers how it came about
struct LogStorage {
    log: Arc<Log>,
    helper: CommonStorageHelper,
}

impl fmt::Debug for LogStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "log")
    }
}

impl fmt::Display for LogStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "log")
    }
}

fn put(data: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if data.len() < at + bytes.len() {
        data.resize(at + bytes.len(), 0);
    }
    data[at..at + bytes.len()].copy_from_slice(bytes);
}

impl Storage for LogStorage {
    fn size(&self) -> io::Result<u64> {
        Ok(self.log.data.lock().unwrap().len() as u64)
    }

    unsafe fn pure_readv(&self, mut bufv: IoVectorMut<'_>, offset: u64) -> io::Result<()> {
        let data = self.log.data.lock().unwrap();
        let mut buf = vec![0; bufv.len() as usize];
        let from = (offset as usize).min(data.len());
        let n = buf.len().min(data.len() - from);
        buf[..n].copy_from_slice(&data[from..from + n]);
        bufv.copy_from_slice(&buf);
        Ok(())
    }

    unsafe fn pure_writev(&self, bufv: IoVector<'_>, offset: u64) -> io::Result<()> {
        let mut buf = vec![0; bufv.len() as usize];
        bufv.copy_into_slice(&mut buf);
        put(&mut self.log.data.lock().unwrap(), offset as usize, &buf);
        self.log
            .entries
            .lock()
            .unwrap()
            .push(Entry::Write(offset as usize, buf));
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        self.log.entries.lock().unwrap().push(Entry::Sync);
        Ok(())
    }

    unsafe fn invalidate_cache(&self) -> io::Result<()> {
        Ok(())
    }

    fn get_storage_helper(&self) -> &CommonStorageHelper {
        &self.helper
    }

    fn resize(&self, size: u64, _: PreallocateMode) -> io::Result<()> {
        self.log.data.lock().unwrap().resize(size as usize, 0);
        Ok(())
    }
}

/// Keeps the pages the file has, which is most of the time a crash takes
fn overwrite(path: &Path, data: &[u8]) {
    let file = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    file.write_all_at(data, 0).unwrap();
    file.set_len(data.len() as u64).unwrap();
}

/// What the guest did, by its place in the log
struct Op {
    start: usize,
    /// Of the disk, in blocks. None is a flush
    range: Option<(u64, u64)>,
    end: usize,
    fill: u8,
}

fn assert_consistent(path: &Path, what: &str) {
    let out = Command::new("qemu-img")
        .arg("check")
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    let text: Vec<_> = text.lines().take(4).collect();
    assert!(
        matches!(out.status.code(), Some(0 | 3)),
        "{what}: {}",
        text.join("\n")
    );
}

/// Every page written since the last sync may or may not have made it
fn after_power_loss(data: &mut Vec<u8>, first: &[u8], log: &[Entry], rng: &mut Rng) {
    let synced = log
        .iter()
        .rposition(|e| matches!(e, Entry::Sync))
        .unwrap_or(0);
    // Now and then all but a few, which finds more than a fair coin does
    let odds = [2, 2, 8, 30][rng.below(4) as usize];
    let lucky = rng.below(2) == 0;
    data.clear();
    data.extend_from_slice(first);
    for (i, entry) in log.iter().enumerate() {
        let Entry::Write(at, bytes) = entry else {
            continue;
        };
        if i < synced {
            put(data, *at, bytes);
            continue;
        }
        let mut from = 0;
        while from < bytes.len() {
            let n = (PAGE - (at + from) % PAGE).min(bytes.len() - from);
            if (rng.below(odds) == 0) != lucky {
                put(data, at + from, &bytes[from..from + n]);
            }
            from += n;
        }
    }
}

/// All is there up to a sync, but for each header that was not synced yet. The
/// tables it leads away from must still be what they were
fn lost_headers(first: &[u8], log: &[Entry]) -> Vec<(usize, Vec<u8>)> {
    let mut lost = Vec::new();
    for (i, entry) in log.iter().enumerate() {
        if !matches!(entry, Entry::Write(0, _)) {
            continue;
        }
        let rest = log[i..].iter().position(|e| matches!(e, Entry::Sync));
        let crash = rest.map_or(log.len(), |n| i + n);
        let mut data = first.to_vec();
        for (j, entry) in log[..crash].iter().enumerate() {
            match entry {
                Entry::Write(0, _) if j >= i => {}
                Entry::Write(at, bytes) => put(&mut data, *at, bytes),
                Entry::Sync => {}
            }
        }
        lost.push((crash, data));
    }
    lost
}

/// Writes in pieces of blocks, so that clusters are shared with old data
/// in the blocks from @base on
fn run_ops(disk: &dyn Disk, log: &Log, count: u64, base: u64, blocks: u64) -> Vec<Op> {
    let mut rng = Rng::new(base + 11);
    let now = || log.entries.lock().unwrap().len();
    let mut ops = Vec::new();
    for i in 0..count {
        let start = now();
        if i % 20 == 19 {
            disk.flush().unwrap();
            ops.push(Op {
                start,
                range: None,
                end: now(),
                fill: 0,
            });
            continue;
        }
        let most = if rng.below(4) == 0 { 300 } else { 16 };
        let n = 1 + rng.below(most);
        let at = base + rng.below(blocks - n);
        let fill = if rng.below(10) == 0 {
            0
        } else {
            1 + rng.below(255) as u8
        };
        if fill == 0 {
            disk.write_zeroes(at * BLOCK, n * BLOCK, true).unwrap();
        } else {
            disk.write_at(&vec![fill; (n * BLOCK) as usize], at * BLOCK)
                .unwrap();
        }
        ops.push(Op {
            start,
            range: Some((at, n)),
            end: now(),
            fill,
        });
    }
    ops
}

fn assert_flushed_data(
    got: &[u8],
    before: &[u8],
    ops: &[Op],
    crash: usize,
    blocks: std::ops::Range<usize>,
    what: &str,
) {
    let flushed = ops
        .iter()
        .rposition(|op| op.range.is_none() && op.end <= crash);
    let mut want: Vec<Option<u8>> = vec![None; before.len() / BLOCK as usize];
    let mut unsure = vec![false; want.len()];
    for (i, op) in ops
        .iter()
        .enumerate()
        .take_while(|(_, op)| op.start <= crash)
    {
        let Some((at, n)) = op.range else { continue };
        for b in at as usize..(at + n) as usize {
            if flushed.is_some_and(|f| i < f) {
                want[b] = Some(op.fill);
            } else {
                unsure[b] = true;
            }
        }
    }
    for b in blocks.filter(|b| !unsure[*b]) {
        let range = b * BLOCK as usize..(b + 1) * BLOCK as usize;
        let right = match want[b] {
            Some(fill) => got[range].iter().all(|x| *x == fill),
            None => got[range.clone()] == before[range],
        };
        assert!(right, "{what}: block {b} lost what was flushed");
    }
}

fn power_loss_never_corrupts(create: &[&str], snapshot: bool, mib: usize, writers: u64) {
    const CRASHES: u64 = 200;
    const THREADS: u64 = 4;
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new_fast();
    let (raw, path) = (tmp.path("raw"), tmp.path("image"));
    let mut rng = Rng::new(3);
    let mut before = vec![0u8; mib << 20];
    before
        .chunks_mut(50_000)
        .for_each(|c| c.fill(rng.below(4) as u8));
    fs::write(&raw, &before).unwrap();
    let mut args = vec!["convert", "-f", "raw", "-O", "qcow2"];
    args.extend_from_slice(create);
    args.extend_from_slice(&[raw.to_str().unwrap(), path.to_str().unwrap()]);
    qemu_img(&args);
    if snapshot {
        qemu_img(&["snapshot", "-c", "s1", path.to_str().unwrap()]);
    }
    let first = fs::read(&path).unwrap();

    let log = Arc::new(Log::default());
    *log.data.lock().unwrap() = first.clone();
    let storage = LogStorage {
        log: log.clone(),
        helper: Default::default(),
    };
    let disk = Qcow2Disk::from_storage(storage, false).unwrap();
    let blocks = disk.size() / BLOCK / writers;
    let ops: Vec<Vec<Op>> = std::thread::scope(|s| {
        let (disk, log) = (&disk, &log);
        let writer = |w| s.spawn(move || run_ops(disk, log, 500, w * blocks, blocks));
        let running: Vec<_> = (0..writers).map(writer).collect();
        running.into_iter().map(|w| w.join().unwrap()).collect()
    });
    drop(disk);
    let entries = log.entries.lock().unwrap();

    let path = tmp.path("header");
    for (crash, data) in lost_headers(&first, &entries) {
        fs::write(&path, data).unwrap();
        assert_consistent(&path, &format!("header lost, crash at {crash}"));
    }

    std::thread::scope(|s| {
        for t in 0..THREADS {
            let (tmp, first, before, ops, entries) = (&tmp, &first, &before, &ops, &*entries);
            s.spawn(move || {
                let mut rng = Rng::new(100 + t);
                let (mut data, mut got) = (Vec::new(), vec![0; before.len()]);
                let path = tmp.path(&format!("crash{t}"));
                for i in 0..CRASHES / THREADS {
                    let crash = rng.below(entries.len() as u64 + 1) as usize;
                    let what = format!("thread {t}, crash {i} at {crash}");
                    after_power_loss(&mut data, first, &entries[..crash], &mut rng);
                    overwrite(&path, &data);
                    assert_consistent(&path, &what);
                    let disk = open(&path, Format::Qcow2, true).unwrap();
                    disk.read_at(&mut got, 0).unwrap();
                    // A writer knows nothing of the flushes of the others
                    for (w, ops) in ops.iter().enumerate() {
                        let blocks = blocks as usize;
                        assert_flushed_data(
                            &got,
                            before,
                            ops,
                            crash,
                            w * blocks..(w + 1) * blocks,
                            &what,
                        );
                    }
                }
            });
        }
    });
}

#[test]
fn power_loss_never_corrupts_plain() {
    power_loss_never_corrupts(&[], false, 32, 1);
}

#[test]
fn power_loss_never_corrupts_compressed() {
    power_loss_never_corrupts(&["-c"], false, 32, 1);
}

#[test]
fn power_loss_never_corrupts_snapshot() {
    power_loss_never_corrupts(&[], true, 32, 1);
}

/// Tables fill up and leave the caches all the time
#[test]
fn power_loss_never_corrupts_small_clusters() {
    power_loss_never_corrupts(&["-o", "cluster_size=512"], false, 8, 1);
}

#[test]
fn power_loss_never_corrupts_with_threads() {
    power_loss_never_corrupts(&["-c"], false, 32, 4);
}

#[test]
fn power_loss_never_corrupts_small_clusters_with_threads() {
    power_loss_never_corrupts(&["-o", "cluster_size=512"], false, 8, 4);
}

/// A zeroed cluster keeps its place in the file, and what was there before
#[test]
fn power_loss_never_brings_back_zeroed_data() {
    if !have_qemu() {
        return;
    }
    const CLUSTER: u64 = 64 << 10;
    let tmp = Tmp::new_fast();
    image(&tmp, "image", &[], "1M");
    let path = tmp.path("image");
    let disk = open(&path, Format::Qcow2, false).unwrap();
    disk.write_at(&[1; CLUSTER as usize], 0).unwrap();
    disk.write_zeroes(0, CLUSTER, true).unwrap();
    disk.flush().unwrap();
    drop(disk);
    let first = fs::read(&path).unwrap();

    let log = Arc::new(Log::default());
    *log.data.lock().unwrap() = first.clone();
    let storage = LogStorage {
        log: log.clone(),
        helper: Default::default(),
    };
    let disk = Qcow2Disk::from_storage(storage, false).unwrap();
    disk.write_at(&[2; BLOCK as usize], 0).unwrap();
    disk.flush().unwrap();
    drop(disk);

    let mut synced = first.clone();
    let mut pending = Vec::new();
    for entry in log.entries.lock().unwrap().iter() {
        let Entry::Write(at, bytes) = entry else {
            for (at, bytes) in pending.drain(..) {
                put(&mut synced, at, bytes);
            }
            continue;
        };
        pending.push((*at, bytes));
        let mut data = synced.clone();
        put(&mut data, *at, bytes);
        overwrite(&path, &data);
        let disk = open(&path, Format::Qcow2, true).unwrap();
        let mut got = [0; (CLUSTER - BLOCK) as usize];
        disk.read_at(&mut got, BLOCK).unwrap();
        assert!(got.iter().all(|x| *x == 0), "write at {at:#x} came first");
    }
}

const LANES: u64 = 4;
const LANE: u64 = 16 << 20;
const CHILD: &str = "MK_BLKD_TEST_IMAGE";

/// The process that is killed: writes in lanes and reports what is flushed
#[test]
fn child() {
    let Ok(path) = std::env::var(CHILD) else {
        return;
    };
    let disk = open(Path::new(&path), Format::Qcow2, false).unwrap();
    std::thread::scope(|s| {
        for lane in 0..LANES {
            let disk = &*disk;
            s.spawn(move || {
                let mut rng = Rng::new(lane + std::process::id() as u64);
                // Block 0 of a lane counts, the others hold the count of their write
                for round in 1u32.. {
                    for _ in 0..8 {
                        let n = 1 + rng.below(100);
                        let at = 1 + rng.below(LANE / BLOCK - n - 1);
                        let data = round.to_le_bytes().repeat((n * BLOCK / 4) as usize);
                        disk.write_at(&data, lane * LANE + at * BLOCK).unwrap();
                    }
                    let head = round.to_le_bytes().repeat(BLOCK as usize / 4);
                    disk.write_at(&head, lane * LANE).unwrap();
                    disk.flush().unwrap();
                    let mut line = [0u8; 8];
                    line[..4].copy_from_slice(&(lane as u32).to_le_bytes());
                    line[4..].copy_from_slice(&round.to_le_bytes());
                    io::stderr().write_all(&line).unwrap();
                }
            });
        }
    });
}

#[test]
fn kill_never_corrupts() {
    if !have_qemu() {
        return;
    }
    let tmp = Tmp::new();
    let mut rng = Rng::new(5);
    std::thread::scope(|s| {
        for job in 0..4 {
            let (tmp, wait) = (
                &tmp,
                (0..10).map(|_| 50 + rng.below(450)).collect::<Vec<_>>(),
            );
            s.spawn(move || {
                for (i, ms) in wait.into_iter().enumerate() {
                    let name = format!("kill{job}-{i}");
                    image(tmp, &name, &[], "64M");
                    let path = tmp.path(&name);
                    let mut child = Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", "child", "--nocapture"])
                        .env(CHILD, &path)
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                    let mut pipe = child.stderr.take().unwrap();
                    let reader = s.spawn(move || {
                        let mut all = Vec::new();
                        pipe.read_to_end(&mut all).unwrap();
                        all
                    });
                    std::thread::sleep(Duration::from_millis(ms));
                    child.kill().unwrap();
                    child.wait().unwrap();
                    let mut flushed = [0u32; LANES as usize];
                    for line in reader.join().unwrap().chunks_exact(8) {
                        let lane = u32::from_le_bytes(line[..4].try_into().unwrap());
                        flushed[lane as usize] = u32::from_le_bytes(line[4..].try_into().unwrap());
                    }
                    assert_consistent(&path, &name);
                    let disk = open(&path, Format::Qcow2, true).unwrap();
                    for (lane, flushed) in flushed.iter().enumerate() {
                        let mut head = [0u8; 4];
                        disk.read_at(&mut head, lane as u64 * LANE).unwrap();
                        let head = u32::from_le_bytes(head);
                        assert!(
                            head >= *flushed,
                            "{name}: lane {lane} is at {head} of {flushed}"
                        );
                    }
                    fs::remove_file(path).unwrap();
                }
            });
        }
    });
}
