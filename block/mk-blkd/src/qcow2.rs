// SPDX-License-Identifier: Apache-2.0
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::RwLock;

use imago::format::access::Mapping;
use imago::qcow2::Qcow2;
use imago::{DenyImplicitOpenGate, FormatAccess, FormatDriverBuilder, Storage, StorageOpenOptions};

use crate::disk::{read_only, write_zero_data, Disk};

pub struct Qcow2Disk<S: Storage + 'static = imago::file::File> {
    image: FormatAccess<S>,
    readonly: bool,
    /// Held for writing by whoever changes metadata. imago orders its writes for
    /// one request at a time: with two, a flush or a full cache writes out the
    /// mapping of a cluster whose data and refcount are still on their way.
    metadata: RwLock<()>,
}

/// Turn away what imago cannot serve. It does not notice encryption at all,
/// and its words for the rest are about feature bits.
fn check_header(file: &File) -> io::Result<()> {
    let mut h = [0u8; 80];
    let unsupported = |what: &str| Err(io::Error::new(io::ErrorKind::Unsupported, what));
    let u32_at = |h: &[u8], at: usize| u32::from_be_bytes(h[at..at + 4].try_into().unwrap());
    let u64_at = |h: &[u8], at: usize| u64::from_be_bytes(h[at..at + 8].try_into().unwrap());

    if file.read_exact_at(&mut h, 0).is_err() || h[..4] != *b"QFI\xfb" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a qcow2 image",
        ));
    }
    if u64_at(&h, 8) != 0 {
        return unsupported("images with a backing file are not supported");
    }
    if u32_at(&h, 32) != 0 {
        return unsupported("encrypted images are not supported");
    }
    let incompatible = if u32_at(&h, 4) >= 3 {
        u64_at(&h, 72)
    } else {
        0
    };
    if incompatible & 1 << 0 != 0 {
        return unsupported("the image was not closed properly, run 'qemu-img check -r all' on it");
    }
    if incompatible & 1 << 1 != 0 {
        return unsupported("the image is marked corrupt, see 'qemu-img check'");
    }
    if incompatible & 1 << 2 != 0 {
        return unsupported("images with an external data file are not supported");
    }
    if incompatible & 1 << 3 != 0 {
        return unsupported("images compressed with zstd are not supported");
    }
    if incompatible & 1 << 4 != 0 {
        return unsupported("images with extended L2 entries are not supported");
    }
    Ok(())
}

impl Qcow2Disk {
    pub fn new(file: File, readonly: bool) -> io::Result<Qcow2Disk> {
        check_header(&file)?;
        let options = StorageOpenOptions::new().write(!readonly);
        Qcow2Disk::from_storage(imago::file::File::from_open_file(file, options)?, readonly)
    }
}

impl<S: Storage + 'static> Qcow2Disk<S> {
    pub fn from_storage(storage: S, readonly: bool) -> io::Result<Qcow2Disk<S>> {
        let image = Qcow2::<S>::builder(storage)
            .backing(None)
            .write(!readonly)
            .open(DenyImplicitOpenGate::default())?;
        Ok(Qcow2Disk {
            image: FormatAccess::new(image),
            readonly,
            metadata: RwLock::new(()),
        })
    }

    /// Whether a write changes nothing but data
    fn in_place(&self, mut offset: u64, mut len: u64) -> io::Result<bool> {
        while len > 0 {
            let (mapping, n) = self.image.get_mapping(offset, len)?;
            if n == 0 || !matches!(mapping, Mapping::Raw { writable: true, .. }) {
                return Ok(false);
            }
            offset += n;
            len -= n;
        }
        Ok(true)
    }

    fn check_write(&self) -> io::Result<()> {
        if self.readonly {
            return Err(read_only());
        }
        Ok(())
    }
}

impl<S: Storage + 'static> Disk for Qcow2Disk<S> {
    fn size(&self) -> u64 {
        self.image.size() / 512 * 512
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let _guard = self.metadata.read().unwrap();
        self.image.read(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.check_write()?;
        {
            let _guard = self.metadata.read().unwrap();
            if self.in_place(offset, buf.len() as u64)? {
                return self.image.write(buf, offset);
            }
        }
        let _guard = self.metadata.write().unwrap();
        self.image.write(buf, offset)
    }

    fn write_zeroes(&self, offset: u64, len: u64, _may_unmap: bool) -> io::Result<()> {
        self.check_write()?;
        let result = {
            let _guard = self.metadata.write().unwrap();
            self.image.write_zeroes(offset, len)
        };
        match result {
            // Version 2 of the format has no zero clusters
            Err(e) if e.kind() == io::ErrorKind::Unsupported => write_zero_data(self, offset, len),
            done => done,
        }
    }

    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        self.check_write()
    }

    /// imago wants no other request running meanwhile
    fn can_discard(&self) -> bool {
        false
    }

    fn flush(&self) -> io::Result<()> {
        if self.readonly {
            return Ok(());
        }
        // This writes the cached metadata to the file, no more
        {
            let _guard = self.metadata.write().unwrap();
            self.image.flush()?;
        }
        self.image.sync()
    }
}
