//! Windows: Winsock, for the portable poller; the sockets are made by `std`.

pub type SOCKET = usize;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WSAPOLLFD {
    pub fd: SOCKET,
    pub events: i16,
    pub revents: i16,
}

pub const POLLIN: i16 = 0x300;
pub const POLLOUT: i16 = 0x10;
pub const POLLERR: i16 = 0x1;
pub const POLLHUP: i16 = 0x2;
pub const POLLNVAL: i16 = 0x4;

pub const IPPROTO_IP: i32 = 0;
pub const SOL_SOCKET: i32 = 0xffff;
pub const SO_SNDBUF: i32 = 0x1001;
pub const SO_RCVBUF: i32 = 0x1002;
pub const IP_TOS: i32 = 3;

#[link(name = "ws2_32")]
extern "system" {
    pub fn WSAPoll(fds: *mut WSAPOLLFD, count: u32, timeout_ms: i32) -> i32;
    pub fn setsockopt(socket: SOCKET, level: i32, name: i32, value: *const u8, len: i32) -> i32;
    pub fn getsockopt(socket: SOCKET, level: i32, name: i32, value: *mut u8, len: *mut i32) -> i32;
}
