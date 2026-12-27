# mk-virtio

mk-virtio provides virtio devices to the spawn kernels of a multikernel host.
Each kind of device is served by its own userspace daemon, which reaches the
spawn kernel through VDUSE and `mk_vdpa`:

| Daemon    | Device                   | Backend                                              |
|-----------|--------------------------|------------------------------------------------------|
| `mk-blkd` | virtio-blk               | a raw or qcow2 disk image                            |
| `mk-fsd`  | virtio-fs                | a directory of the host                              |
| `mk-rngd` | virtio-rng               | the host's random number generator                   |
| `mk-sndd` | virtio-snd               | an audio player on the host, such as `pw-cat`        |
| `mk-gpud` | virtio-gpu, virtio-input | `mk-viewer` on the host's desktop, or the machine's screen |

The launcher, `mk-virtio`, creates the devices and starts the daemon. Only the
launcher needs root; the daemon can run as an ordinary user.

## Requirements

* A multikernel host kernel with `CONFIG_VDPA_USER` and `CONFIG_MK_VDPA`
* `kerf`, to create and start instances
* For `mk-fsd`: `CONFIG_VIRTIO_FS` in the kernel of the instance
* Rust 1.89 or later, to build
* For `mk-gpud`: virglrenderer and EGL. GBM and libdrm are needed only to use
  the machine's screen.
* For `mk-viewer`: EGL, and SDL 2.0.22 or later

These libraries are loaded at run time, so they are not needed to build.

## Build and install

```
make                # builds mk-virtio, the daemons and mk-viewer
sudo make install   # installs to /usr/local/bin, or use PREFIX=/usr
```

## Quick start

Run these commands as root. They boot an instance named `web` with a disk and a
random number generator:

```
kerf create web --cpus=4-7 --memory=2GB --virtio=blk,rng
kerf load web --kernel=vmlinuz --cmdline="root=/dev/vda1 rw"
mk-virtio run --background --instance web --devices blk@0 -- mk-blkd --format qcow2 disk.qcow2
mk-virtio run --background --instance web --devices rng -- mk-rngd
kerf start web
```

The order matters: the daemons must be running before the instance boots.

To shut down, halt the instance first, then stop its daemons with SIGTERM.
`mk-blkd` writes any remaining data to the image before it exits.

## Running daemons

```
mk-virtio run --instance NAME --devices NAME[,NAME]... [OPTION]... [--] DAEMON [ARGUMENT]...
```

| Option           | Effect                                                              |
|------------------|---------------------------------------------------------------------|
| `--instance`     | the instance to serve                                               |
| `--devices`      | the devices to serve; the daemon can create no others               |
| `--user UID:GID` | run the daemon as this user, which must not be root                 |
| `--background`   | return once the devices are being served, and print the daemon's PID |
| `--ready-fd N`   | write `ready` to descriptor N once the devices are being served     |
| `--screen CARD`  | let the daemon use the machine's screen, see [mk-gpud](#mk-gpud)    |

With `--background`, a daemon that fails to start makes the command fail with
the same exit code. The daemon keeps the stderr of the command, so redirect it
to a file if the daemon is to outlive the terminal.

Under a supervisor, leave out `--background`. `mk-virtio` then becomes the
daemon, keeping its PID, and can report readiness through `--ready-fd`.

### Exit codes

| Code | Meaning                                             |
|------|-----------------------------------------------------|
| 0    | stopped by SIGTERM or SIGINT                        |
| 1    | failure, reported on stderr                         |
| 2    | bad usage                                           |
| 3    | the instance uses the device through another backend |
| 4    | the driver has broken a queue                       |
| 5    | the kernel has taken the device away                |

## Daemons

### mk-blkd

```
mk-blkd --format raw|qcow2 [--readonly] FILE | --image-fd N
```

A disk is named by its position in the `--virtio` list of `kerf create`, as in
`blk@0`. Writes go directly to the image.

If the daemon's user may not open the image, open it in the shell and pass the
descriptor:

```
mk-virtio run --background --instance web --devices blk@0 --user 1000:1000 -- \
    mk-blkd --format qcow2 --image-fd 3 3<> disk.qcow2
```

`mk-blkd` refuses an image that QEMU or another `mk-blkd` has open, unless both
only read it. It also refuses qcow2 images that

* have a backing file or an external data file,
* use encryption, zstd compression or extended L2 entries,
* were not closed properly or are marked corrupt. Check these with
  `qemu-img check`.

### mk-fsd

```
mk-fsd --tag TAG [--readonly] DIRECTORY
```

Shares a directory of the host. The instance mounts it by its tag, and both
sides see and change the same files:

```
kerf create web --cpus=4-7 --memory=2GB --virtio=fs
mk-virtio run --background --instance web --devices fs@0 --user 1000:1000 -- \
    mk-fsd --tag home /home/me
```

Then, in the instance:

```
mount -t virtiofs home /home/me
```

Like a disk, the device is named by its position in the `--virtio` list. For
more directories, add more `fs` devices, each with a daemon of its own.

* **Users.** `mk-fsd` does not run as root. It opens files as its own user, who
  also owns what the instance creates, even as root. The instance's user should
  therefore have the same UID and GID. Changing the owner of a file fails.
* **Changes on the host** show in the instance after a second at most. A file
  that is open there already may show old data for longer if it is mapped.
* **Locks** work within the instance, but not between it and the host. Do not
  use a database, or a browser profile, on both sides at once.
* **Extended attributes** are shared if their names start with `user.`.
* **Symbolic links** are followed by the instance, so those that lead out of the
  directory lead to its own files.
* **Open files.** `mk-fsd` keeps a descriptor for each file that the instance
  remembers, up to the hard limit of `ulimit -n`.

### mk-rngd

`mk-rngd` takes no arguments. See the [quick start](#quick-start).

### mk-sndd

```
mk-sndd [PLAYER [ARGUMENT]...]
```

A sound card with one playback stream: 16 bit little endian, 48 kHz, stereo.
`mk-sndd` starts the player for each stream, as its own user, and writes the
samples to the player's standard input. Without a player, the sound is
discarded.

```
kerf create web --cpus=4-7 --memory=2GB --virtio=snd
mk-virtio run --background --instance web --devices snd --user 1000:1000 -- \
    env XDG_RUNTIME_DIR=/run/user/1000 mk-sndd \
    pw-cat --playback --raw --format s16 --rate 48000 --channels 2 --latency 40ms -
```

### mk-gpud

A graphics card with OpenGL acceleration through virglrenderer, together with a
keyboard and a pointer. `mk-gpud` itself needs no desktop. What the instance
shows is seen through `mk-viewer`, which connects to its control socket:

```
kerf create web --cpus=4-7 --memory=2GB --virtio=gpu,input:keyboard,input:pointer
mk-virtio run --background --instance web --devices gpu,keyboard,pointer --user 1000:1000 -- \
    mk-gpud --size 1280x720 --control /run/user/1000/web.sock
```

Then, as the user of the desktop:

```
mk-viewer --title web /run/user/1000/web.sock
```

| Option                      | Effect                                                    |
|-----------------------------|-----------------------------------------------------------|
| `--size WxH`                | size of the first monitor, 1920x1080 by default           |
| `--control SOCKET`          | where clients such as `mk-viewer` connect, required       |
| `--host-keyboard DEVICE`    | a keyboard to use along with the machine's screen         |
| `--host-input NAME=DEVICE`  | another input device to use along with it, as device NAME |
| `--screen-keys CODE[+CODE]...` | keys that give the screen back, or ask for it, as Linux input codes |

**Device names.** `mk-gpud` recognizes its devices by name, so they must be
called `gpu`, `keyboard` and `pointer`, apart from those named by
`--host-input`. For more monitors, add `pointer1` to `pointer15`, one for each.
A control client connects them.

**Control socket.** Through it, a program can get the frames, connect
monitors, take pictures and send input. See [PROTOCOL.md](gpu/mk-gpud/PROTOCOL.md).

**The machine's screen.** With `mk-virtio run --screen /dev/dri/card0`, the
instance can take over the machine's own screen while no desktop is using it.
The host input devices given above belong to the instance during that time.

### mk-viewer

```
mk-viewer [--output N] [--size WxH] [--title TITLE] [--app-id ID] SOCKET
```

Shows an output of `mk-gpud` in a window. It is not a daemon: it can be closed
and started again while the instance runs, and closing it stops nothing else.

In the window, Ctrl+Alt+G gives all keys to the instance, and gives them back
when pressed again. Otherwise F11 toggles full screen.

## Testing

```
make test   # needs no multikernel host
make fuzz   # feeds hostile virtqueues to the device code for some minutes
```

The qcow2 tests need `qemu-img` and `qemu-io`, and are skipped without them.
The `mk-gpud` tests that draw are skipped if its libraries are missing.

## License

Apache-2.0. The bundled [imago](third_party/README.md) crate is MIT.
