//! Minimal Linux socket / ioctl / AF_PACKET helpers for Sony ILCE-7C (Linux 3.0.27).

use std::{
    ffi::CStr,
    io,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

pub fn check(result: i64) -> io::Result<usize> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

pub fn socket(family: i32, kind: i32, protocol: i32) -> io::Result<OwnedFd> {
    let kind = kind | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: creates a new socket fd owned exclusively by OwnedFd.
    unsafe {
        let fd = check(libc::socket(family, kind, protocol).into())?;
        Ok(OwnedFd::from_raw_fd(fd as i32))
    }
}

pub fn packets(kind: i32, protocol: i32, index: u32) -> io::Result<OwnedFd> {
    let protocol = (protocol as u16).to_be();
    let sock = socket(libc::AF_PACKET, kind, protocol.into())?;
    // SAFETY: sockaddr_ll is POD and zero-initialized.
    let mut address: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
    address.sll_family = libc::AF_PACKET as u16;
    address.sll_protocol = protocol;
    address.sll_ifindex = index as i32;
    let size = size_of::<libc::sockaddr_ll>() as u32;
    // SAFETY: address has `size` bytes.
    check(unsafe { libc::bind(sock.as_raw_fd(), (&raw const address).cast(), size) }.into())?;
    Ok(sock)
}

pub fn index(interface: &CStr) -> io::Result<u32> {
    // SAFETY: interface is NUL-terminated.
    match unsafe { libc::if_nametoindex(interface.as_ptr()) } {
        0 => Err(io::Error::last_os_error()),
        idx => Ok(idx),
    }
}

pub fn receive<'a>(sock: &OwnedFd, block: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    let to = block.as_mut_ptr().cast();
    for _ in 0..4 {
        // SAFETY: block has valid writable buffer of `block.len()` bytes.
        match check(unsafe { libc::recv(sock.as_raw_fd(), to, block.len(), 0) } as i64) {
            Ok(count) => return Ok(Some(&block[..count])),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(err)
                if err.kind() == io::ErrorKind::Interrupted
                    || err.raw_os_error() == Some(libc::ENOBUFS) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

pub fn send(sock: &OwnedFd, bytes: &[u8]) -> io::Result<()> {
    loop {
        // SAFETY: bytes is valid readable memory for `bytes.len()`.
        let sent = unsafe { libc::send(sock.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), 0) };
        match check(sent as i64) {
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

pub fn set_send_buffer(fd: RawFd, size: libc::c_int) {
    for opt in [libc::SO_SNDBUFFORCE, libc::SO_SNDBUF] {
        // SAFETY: size is a valid c_int.
        let res = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&raw const size).cast(),
                size_of::<libc::c_int>() as u32,
            )
        };
        if res == 0 {
            return;
        }
    }
}

pub fn set_recv_buffer(fd: RawFd, size: libc::c_int) {
    for opt in [libc::SO_RCVBUFFORCE, libc::SO_RCVBUF] {
        // SAFETY: size is a valid c_int.
        let res = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&raw const size).cast(),
                size_of::<libc::c_int>() as u32,
            )
        };
        if res == 0 {
            return;
        }
    }
}

/// `struct ifreq` wrapper with custom payload.
#[repr(C)]
pub struct Request<T> {
    name: [u8; 16],
    pub data: T,
    rest: [u8; 24],
}

impl<T> Request<T> {
    pub fn new(interface: &CStr, data: T) -> Self {
        let mut req = std::mem::MaybeUninit::<Self>::zeroed();
        let ptr = req.as_mut_ptr();
        let bytes = interface.to_bytes();
        let len = bytes.len().min(15);
        // SAFETY: all bytes are zero-initialized before writing `name` and `data`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), (*ptr).name.as_mut_ptr(), len);
            std::ptr::write(&raw mut (*ptr).data, data);
            req.assume_init()
        }
    }
}

/// # Safety
/// Caller must ensure `data` matches kernel layout for `request`.
pub unsafe fn ioctl<T>(fd: &OwnedFd, request: u32, data: &mut T) -> io::Result<()> {
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, data as *mut T) };
    check(result.into()).map(drop)
}
