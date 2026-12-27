# Third party code

`imago/` is the [imago](https://crates.io/crates/imago) crate, version 0.2.6,
with `imago-sync.patch` applied. Its license is MIT, see `imago/LICENSE`.

The patch syncs the file between qcow2 metadata writes that depend on each
other. Without it a power loss can corrupt an image, which
`block/mk-blkd/tests/crash.rs` shows. It can go once a release of imago has the fix.
