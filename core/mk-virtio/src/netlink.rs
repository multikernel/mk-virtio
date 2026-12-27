// SPDX-License-Identifier: Apache-2.0
//! Generic netlink, just enough of it for the vdpa family

use nix::sys::socket::{
    recv, send, socket, AddressFamily, MsgFlags, SockFlag, SockProtocol, SockType,
};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

const HEADER: usize = 16;
const GENL_HEADER: usize = 4;
const NLMSG_ERROR: u16 = 2;
const REQUEST_AND_ACK: u16 = 1 | 4;

const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

const VDPA_CMD_DEV_NEW: u8 = 3;
const VDPA_CMD_DEV_DEL: u8 = 4;
const VDPA_ATTR_MGMTDEV_DEV_NAME: u16 = 2;
const VDPA_ATTR_DEV_NAME: u16 = 4;

fn message(family: u16, command: u8, strings: &[(u16, &str)]) -> Vec<u8> {
    let mut m = vec![0; HEADER];
    m.extend([command, 1, 0, 0]);
    for (kind, text) in strings {
        let len = 4 + text.len() + 1;
        m.extend((len as u16).to_ne_bytes());
        m.extend(kind.to_ne_bytes());
        m.extend(text.as_bytes());
        m.resize(m.len() - text.len() - 4 + len.next_multiple_of(4), 0);
    }
    let len = m.len() as u32;
    m[..4].copy_from_slice(&len.to_ne_bytes());
    m[4..6].copy_from_slice(&family.to_ne_bytes());
    m[6..8].copy_from_slice(&REQUEST_AND_ACK.to_ne_bytes());
    m
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn attribute(mut attrs: &[u8], wanted: u16) -> Option<&[u8]> {
    loop {
        let len = usize::from(u16_at(attrs, 0)?);
        let value = attrs.get(4..len)?;
        if u16_at(attrs, 2)? == wanted {
            return Some(value);
        }
        attrs = attrs.get(len.next_multiple_of(4)..)?;
    }
}

/// The attributes of the reply, if there is one before the kernel's verdict
fn call(sock: &OwnedFd, request: &[u8]) -> io::Result<Vec<u8>> {
    let malformed = || io::Error::from(io::ErrorKind::InvalidData);
    let mut buf = [0; 8192];
    let mut reply = Vec::new();

    send(sock.as_raw_fd(), request, MsgFlags::empty())?;
    loop {
        let n = match recv(sock.as_raw_fd(), &mut buf, MsgFlags::empty()) {
            Err(nix::errno::Errno::EINTR) => continue,
            n => n?,
        };
        let mut rest = &buf[..n];
        while !rest.is_empty() {
            let len = u32_at(rest, 0).ok_or_else(malformed)? as usize;
            let body = rest.get(HEADER..len).ok_or_else(malformed)?;
            if u16_at(rest, 4) == Some(NLMSG_ERROR) {
                return match u32_at(body, 0).ok_or_else(malformed)? as i32 {
                    0 => Ok(reply),
                    e => Err(io::Error::from_raw_os_error(-e)),
                };
            }
            reply = body.get(GENL_HEADER..).ok_or_else(malformed)?.to_vec();
            rest = rest.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        }
    }
}

fn open() -> io::Result<OwnedFd> {
    let (family, protocol) = (AddressFamily::Netlink, SockProtocol::NetlinkGeneric);
    Ok(socket(
        family,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC,
        protocol,
    )?)
}

fn family_id(sock: &OwnedFd, name: &str) -> io::Result<u16> {
    let request = message(
        GENL_ID_CTRL,
        CTRL_CMD_GETFAMILY,
        &[(CTRL_ATTR_FAMILY_NAME, name)],
    );
    let reply = call(sock, &request)?;
    let id = attribute(&reply, CTRL_ATTR_FAMILY_ID).and_then(|v| u16_at(v, 0));
    id.ok_or(io::ErrorKind::NotFound.into())
}

fn vdpa(command: u8, attrs: &[(u16, &str)]) -> io::Result<()> {
    let sock = open()?;
    let family = family_id(&sock, "vdpa")?;
    call(&sock, &message(family, command, attrs)).map(drop)
}

/// Put a VDUSE device on the vDPA bus
pub(crate) fn vdpa_add(name: &str) -> io::Result<()> {
    let attrs = [
        (VDPA_ATTR_DEV_NAME, name),
        (VDPA_ATTR_MGMTDEV_DEV_NAME, "vduse"),
    ];
    vdpa(VDPA_CMD_DEV_NEW, &attrs)
}

pub(crate) fn vdpa_remove(name: &str) -> io::Result<()> {
    vdpa(VDPA_CMD_DEV_DEL, &[(VDPA_ATTR_DEV_NAME, name)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_terminated_and_padded() {
        let m = message(0x22, 3, &[(4, "abcd"), (2, "xyz")]);
        assert_eq!(m.len(), 16 + 4 + 12 + 8);
        assert_eq!(u32_at(&m, 0), Some(m.len() as u32));
        assert_eq!(u16_at(&m, 20), Some(9));
        assert_eq!(attribute(&m[20..], 4), Some(&b"abcd\0"[..]));
        assert_eq!(attribute(&m[20..], 2), Some(&b"xyz\0"[..]));
        assert_eq!(attribute(&m[20..], 7), None);
    }

    #[test]
    fn malformed_attributes_end_the_search() {
        for bad in [
            &[][..],
            &[0, 0, 0, 0],
            &[3, 0, 1, 0],
            &[200, 0, 1, 0, 1],
            &[8, 0],
        ] {
            assert_eq!(attribute(bad, 1), None);
        }
    }

    /// Any kernel has this family, and any user may ask
    #[test]
    fn the_kernel_understands_us() {
        let sock = open().unwrap();
        assert_eq!(family_id(&sock, "nlctrl").unwrap(), GENL_ID_CTRL);
        assert_eq!(
            family_id(&sock, "no-such").unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
    }
}
