# Control protocol of mk-gpud, version 2

`mk-gpud --control PATH` listens on a socket through which programs on the
host, its clients, see what the instance shows, control its monitors and send
input to it. `mk-viewer` is such a client: it shows an output in a window.

`mk-gpud` has no windows and makes no decisions of its own. It connects and
disconnects only what a client asks for.

## Concepts

`mk-gpud` has outputs numbered from 0 to the highest number among its pointer
devices, at most 15. The device `pointer` belongs to output 0, `pointer1` to
output 1, and so on. Two things share each number `i`:

* **Output i** is a monitor of the instance. It is connected, with a size, or
  disconnected. Output 0 is always connected.
* **Surface i** is a picture that software in the instance provides without
  using a monitor, see [Surfaces](#surfaces).

A client can become the **viewer** of output `i`. It then gets the frames of
output `i` while that is connected, and those of surface `i` otherwise. Each
output has one viewer at most.

### Lifetime

A client is a viewer until its connection ends. The instance does not notice,
and another viewer can take over at any time.

Outputs belong to the instance, and stay connected when a client leaves. Both
viewers and outputs survive a restart of the instance.

## Transport

* The socket is an `AF_UNIX` socket of type `SOCK_SEQPACKET`, with mode 0600.
* Each packet is one message: a JSON object of at most 65536 bytes.
* At most 16 clients can be connected. Further connections are closed at once,
  without a `hello`.
* All clients have equal rights, and each receives all events except
  `output.frame`, which goes to the viewer only.
* Clients must keep reading. `mk-gpud` disconnects a client whose socket is
  full, so a client that is still connected has not missed anything.
* When the connection ends, `mk-gpud` has either ended or disconnected the
  client.

### Messages

Messages follow [JSON-RPC 2.0](https://www.jsonrpc.org/specification), with
these restrictions:

* There are no batches.
* `params` is an object. It can be left out if there are no parameters.
* `id` is a string or a number, not `null`.

The requests of a client are executed and answered in the order in which it
sent them. Events can arrive between a request and its response.

A request without an `id` is executed but not answered, even if it fails. This
is meant for input. Only a message that is not a valid request at all (errors
-32700 and -32600) is always answered, with the `id` `null` if it has no usable
one.

### Versions

The first message on a connection is the event `hello`, which carries the
version of the protocol. The version changes only when existing clients would
stop working. New methods, optional parameters, events, and members of results
or events do not change it. Therefore:

* A client must ignore events and members that it does not know.
* `mk-gpud` refuses methods and parameters that it does not know. A client can
  tell from this that `mk-gpud` is older than what it was written for.

## Methods

Parameters in brackets are optional. Unless described otherwise, the result is
`{}`.

| Method              | Parameters                                              |
|---------------------|---------------------------------------------------------|
| `status`            |                                                         |
| `output.connect`    | `output`, `width`, `height`                             |
| `output.disconnect` | `output`                                                |
| `output.capture`    | `output`                                                |
| `output.watch`      | `output`                                                |
| `output.unwatch`    | `output`                                                |
| `output.release`    | `output`, `buffer`                                      |
| `screen.take`       |                                                         |
| `screen.release`    |                                                         |
| `input.key`         | `code`, `pressed`                                       |
| `input.move`        | `output`, `x`, `y`                                      |
| `input.button`      | `output`, `code`, `pressed`                             |
| `input.leave`       | `output`                                                |
| `input.scroll`      | `output`, [`vertical`], [`horizontal`], [`fine`]        |

### Status

`status` returns:

| Member    | Meaning                                                          |
|-----------|------------------------------------------------------------------|
| `running` | whether a driver in the instance is using the device             |
| `screen`  | whether output 0 is on the machine's screen                      |
| `frames`  | the number of frames shown since `mk-gpud` started               |
| `outputs` | all outputs, each with `output`, `watched` (whether it has a viewer), `connected` and, if connected, `width` and `height` |

### Outputs

`output.connect` accepts sizes from 320x240 to 3840x2160.

A connected output cannot be resized. Disconnect it, and connect it again with
the new size. Give the instance time to notice in between, or it takes the new
monitor for the old one.

`output.disconnect` refuses output 0.

`output.capture` takes a picture of what the instance shows on the output or,
if that is disconnected, of the surface. It returns:

| Member            | Meaning                                                 |
|-------------------|---------------------------------------------------------|
| `width`, `height` | the size in pixels                                      |
| `stride`          | the number of bytes from one row to the next            |
| `format`          | `RGBX8888`: one byte each of red, green, blue, and padding |

The pixels, from the top row to the bottom row, are in a sealed memfd that is
attached to the response as `SCM_RIGHTS`.

### Viewers

`output.watch` makes the client the viewer of an output. It first gets the
picture that is there now, and then each new frame, as an event `output.frame`:

| Parameter         | Meaning                                                 |
|-------------------|---------------------------------------------------------|
| `output`          | the output                                              |
| `buffer`          | the number of the buffer with the frame                 |
| `width`, `height` | the size of the frame in pixels                         |
| `new`             | what the buffer is like, the first time it is used      |

If only `output` is there, the output shows nothing, and the viewer should show
black.

A buffer is a dma-buf, whose first row is the bottom one. `new` has its `fourcc`
and `planes`, a list of `[offset, stride]`, and its `modifier`, as a string
because JSON numbers may be too small for it. These descriptors come with the
event as `SCM_RIGHTS`:

1. a fence in the form of a sync file. The frame is complete once the GPU has
   reached it.
2. if there is `new`, a dma-buf for each plane. The viewer keeps them for the
   next frames in this buffer.

`output.release` returns a buffer. The viewer calls it when its GPU has finished
reading, and usually keeps the last frame until there is another, in case the
window must be redrawn. There are three buffers. While the viewer has all of
them, frames are skipped, and the newest one follows after the next release.
The instance never waits for a viewer.

When the size of the output changes, there are new buffers with new numbers, and
the ones before are not used again.

`output.unwatch` ends this, no matter which client is the viewer.

### The machine's screen

`screen.take` shows output 0 on the machine's screen, and hands the devices
given by `--host-keyboard` and `--host-input` to the instance. Viewers get no
frames until the screen is released. `screen.release` gives everything back.

While a desktop is using the screen, `screen.take` fails with error 1. Make the
desktop let go first, by switching to another virtual terminal, and try again.

### Input

The `input` methods act as if the user had used the keyboard or the pointer:

* `code` is a Linux code from `linux/input-event-codes.h`. The keyboard has the
  keys 1 to 248 and ignores others. The pointer has `BTN_LEFT`, `BTN_RIGHT` and
  `BTN_MIDDLE`.
* `pressed` is `true` or `false`. Each press needs a release.
* `x` and `y` range from 0 to 32767 across the output, whatever its size.
* `vertical` and `horizontal` count clicks of a wheel. Positive values scroll
  up and to the right, negative ones down and to the left. With `fine` set to
  `true` they count 120ths of a click, as for a touchpad.
* `input.leave` tells that the pointer is no longer over the output.

## Events

Events are requests from `mk-gpud` without an `id`. They report what the user or
the instance has done, never what a client has asked for.

| Event                    | Parameters                  | Meaning                                |
|--------------------------|-----------------------------|----------------------------------------|
| `hello`                  | `protocol`, `server`        | first message: the protocol version, and the name and version of the program |
| `instance.started`       |                             | a driver has started to use the device |
| `instance.stopped`       |                             | the driver no longer uses it           |
| `output.frame`           | see [Viewers](#viewers)     | the instance has shown a new frame     |
| `screen.requested`       |                             | the user has pressed the screen keys to ask for the screen |
| `screen.released`        |                             | the user has pressed them again, and the screen is already released |

The screen keys are those given by `--screen-keys`. After `screen.requested`, it
is up to a client to call `screen.take`.

## Errors

| Code   | Meaning                                                                  |
|--------|--------------------------------------------------------------------------|
| -32700 | the message is not JSON                                                  |
| -32600 | the message is not a valid request, or is too long                       |
| -32601 | there is no such method                                                  |
| -32602 | the parameters are wrong, or there is no such output                     |
| 1      | already done, or in use by somebody else                                 |
| 2      | not there at the moment: the output is disconnected, shows nothing, or is not watched by this client |
| 3      | not possible with this `mk-gpud`: it has no `--screen`, or no such input device |
| 4      | the host has failed to do it, `message` says why                         |

`message` is meant for people, and its wording may change. Programs should rely
on `code` only.

## Example

This client connects a second monitor, and prints all messages it receives:

```python
import json, socket

s = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
s.connect("/run/user/1000/web.sock")
print(json.loads(s.recv(65536)))   # hello
output = {"output": 1, "width": 1280, "height": 720}
s.send(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "output.connect",
                   "params": output}).encode())
while message := s.recv(65536):
    print(json.loads(message))
```

## Surfaces

This part of the protocol is between `mk-gpud` and software in the instance. It
uses the virtio-gpu device, not the socket.

The device offers capability set 30, version 1, whose data is 4 zero bytes. A
context created for this set executes no GL commands. Instead, each submission
to it is a list of pairs of little endian 32 bit numbers:

1. the number of a surface,
2. the virtio-gpu resource that it shows from now on, or 0 for none.

On Linux, create the context with `DRM_IOCTL_VIRTGPU_CONTEXT_INIT` and submit
the pairs with `DRM_IOCTL_VIRTGPU_EXECBUFFER`. There can be four such contexts
at a time.

A pair is ignored if the output with this number has no viewer or is connected. This is
not an error, as the instance may not know about the change yet.
