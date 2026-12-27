// SPDX-License-Identifier: Apache-2.0
//! The program with daemons that are shell scripts, or this test itself
//!
//! No multikernel host is needed: no device is ever created.

use mkvirtio::{DeviceDesc, Instance};
use std::io::{pipe, PipeReader, PipeWriter, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const ACT: &str = "MK_VIRTIO_TEST";

fn launcher(options: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mk-virtio"));
    c.args(["run", "--instance", "spawn", "--devices", "rng,rng2"]);
    c.args(options).stdin(Stdio::null());
    c
}

/// Above the numbers that the broker uses itself, and with one digit for sh
const FD: i32 = 9;

/// Start the launcher with the end of a pipe as descriptor FD
fn spawn_with(mut c: Command, writer: PipeWriter) -> Child {
    // SAFETY: dup2() is all that happens after the fork
    unsafe {
        c.pre_exec(move || match libc::dup2(writer.as_raw_fd(), FD) {
            FD => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    // The command holds the writer, and ends here
    c.spawn().unwrap()
}

/// This test as the daemon
fn acting(name: &str, options: &[&str]) -> Command {
    let mut c = launcher(options);
    c.arg(std::env::current_exe().unwrap()).env(ACT, name);
    c
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn read_all(mut reader: PipeReader) -> String {
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    text
}

fn it_becomes_the_program() {
    let mut c = launcher(&["sh", "-c", "echo $$ $MK_VIRTIO_DEVICES; exit 7"]);
    let child = c.stdout(Stdio::piped()).spawn().unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout, format!("{pid} rng,rng2\n").as_bytes());
}

fn the_program_gets_a_clean_start() {
    let script = "[ ! -e /proc/$$/fd/9 ] && grep SigIgn /proc/$$/status";
    let (reader, writer) = pipe().unwrap();
    let mut c = launcher(&["--ready-fd", "9", "sh", "-c", script]);
    c.stdout(Stdio::piped());
    let out = spawn_with(c, writer).wait_with_output().unwrap();
    assert!(out.status.success(), "it has --ready-fd");
    let ignored = String::from_utf8(out.stdout).unwrap();
    let ignored = ignored.split_whitespace().last().unwrap();
    let ignored = u64::from_str_radix(ignored, 16).unwrap();
    assert_eq!(ignored & 1 << (libc::SIGPIPE - 1), 0);
    assert_eq!(read_all(reader), "");
}

fn a_missing_program_is_reported() {
    let out = launcher(&["/nonexistent"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("/nonexistent"), "{}", text(&out));
    let out = launcher(&["--what"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// The one who started it waits for the end of this pipe
fn the_broker_keeps_no_file() {
    let (reader, writer) = pipe().unwrap();
    let c = launcher(&["sh", "-c", "exec 9>&-; sleep 5"]);
    let start = Instant::now();
    let mut child = spawn_with(c, writer);
    assert_eq!(read_all(reader), "");
    assert!(start.elapsed() < Duration::from_secs(4));
    child.kill().unwrap();
    child.wait().unwrap();
}

fn ready_is_passed_on() {
    let (reader, writer) = pipe().unwrap();
    let mut child = spawn_with(acting("ready", &["--ready-fd", "9"]), writer);
    assert_eq!(read_all(reader), "ready\n");
    assert!(child.wait().unwrap().success());
}

/// However the daemon ends, and the broker ends with it
fn no_ready_means_the_end_of_the_pipe() {
    for script in ["exit 3", "kill -KILL $$"] {
        let (reader, writer) = pipe().unwrap();
        let mut child = spawn_with(launcher(&["--ready-fd", "9", "sh", "-c", script]), writer);
        assert_eq!(read_all(reader), "");
        child.wait().unwrap();
    }
}

fn a_daemon_gets_no_other_device() {
    let out = acting("greedy", &[]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("spawn.blk@0: not one of --devices"));
}

/// Only root has a real one, and a file that is none shows the way there
fn the_screen_is_for_those_who_have_it() {
    let out = acting("no_screen", &[]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let mut c = acting("screen", &["--screen", "/dev/null"]);
    let out = c.output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
}

fn signals_end_it() {
    let mut child = launcher(&["sleep", "10"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // SAFETY: a child that was not waited for
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
}

fn the_background_daemon_is_left_running() {
    let mut c = acting("stay", &["--background"]);
    // The daemon keeps stderr, and output() would wait for it
    let out = c.stderr(Stdio::null()).output().unwrap();
    assert!(out.status.success());
    let pid = String::from_utf8(out.stdout).unwrap();
    let pid: i32 = pid.trim().parse().unwrap();
    // SAFETY: no memory is involved
    unsafe {
        assert_eq!(libc::getsid(pid), pid);
        assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
    }
}

fn a_background_daemon_that_fails_is_reported() {
    for (script, code) in [("exit 3", 3), ("exit 0", 1), ("kill -KILL $$", 1)] {
        let out = launcher(&["--background", "sh", "-c", script])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{script}");
        assert!(out.stdout.is_empty());
    }
}

fn act(name: &str) {
    let instance = Instance::connect().unwrap();
    assert_eq!(instance.devices(), ["rng", "rng2"]);
    match name {
        "ready" => {
            instance.ready().unwrap();
            // Only the first counts
            instance.ready().unwrap();
        }
        "stay" => {
            instance.ready().unwrap();
            std::thread::sleep(Duration::from_secs(10));
        }
        "greedy" => {
            let desc = DeviceDesc {
                name: "blk@0",
                device_id: 2,
                num_queues: 1,
                queue_size: 256,
                ..Default::default()
            };
            let error = instance.create(desc).err().unwrap();
            assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        }
        "no_screen" => assert!(instance.screen().unwrap().is_none()),
        "screen" => {
            let screen = instance.screen().unwrap().unwrap();
            let error = screen.take().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ENOTTY));
        }
        _ => unreachable!(),
    }
}

fn main() {
    if let Ok(name) = std::env::var(ACT) {
        return act(&name);
    }
    let tests: [(&str, fn()); 11] = [
        ("a_clean_start", the_program_gets_a_clean_start),
        ("it_becomes_the_program", it_becomes_the_program),
        (
            "a_missing_program_is_reported",
            a_missing_program_is_reported,
        ),
        ("the_broker_keeps_no_file", the_broker_keeps_no_file),
        ("ready_is_passed_on", ready_is_passed_on),
        ("no_ready_means_the_end", no_ready_means_the_end_of_the_pipe),
        ("no_other_device", a_daemon_gets_no_other_device),
        ("the_screen", the_screen_is_for_those_who_have_it),
        ("signals_end_it", signals_end_it),
        ("background", the_background_daemon_is_left_running),
        (
            "background_failure",
            a_background_daemon_that_fails_is_reported,
        ),
    ];
    for (name, test) in tests {
        test();
        println!("test {name} ... ok");
    }
}
