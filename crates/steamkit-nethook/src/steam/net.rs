//! Steam network types.

use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
};

/// A handle to a Steam network connection.
pub type HCONNECTION = u32;

/// The opcode of a WebSocket frame.
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum EWebSocketOpCode {
    /// A continuation frame.
    k_eWebSocketOpCode_Continuation = 0x00,
    /// A text frame.
    k_eWebSocketOpCode_Text = 0x01,
    /// A binary frame. The only opcode NetHook2 records.
    k_eWebSocketOpCode_Binary = 0x02,
    /// A close frame.
    k_eWebSocketOpCode_Close = 0x08,
    /// A ping frame.
    k_eWebSocketOpCode_Ping = 0x09,
    /// A pong frame.
    k_eWebSocketOpCode_Pong = 0x0A,
}

const WEBSOCKET_OPCODE_NAMES: [&str; 16] = [
    "Continuation",
    "Text",
    "Binary",
    "<Reserved>", // 0x03
    "<Reserved>", // 0x04
    "<Reserved>", // 0x05
    "<Reserved>", // 0x06
    "<Reserved>", // 0x07
    "Close",
    "Ping",
    "Pong",
    "<Reserved>", // 0x0B
    "<Reserved>", // 0x0C
    "<Reserved>", // 0x0D
    "<Reserved>", // 0x0E
    "<Reserved>", // 0x0F
];

/// Returns the human readable name of a WebSocket opcode.
pub fn e_web_socket_op_code_to_name(op_code: EWebSocketOpCode) -> &'static str {
    let value = op_code as i32;

    if value < 0 || value as usize >= WEBSOCKET_OPCODE_NAMES.len() {
        return "<Invalid>";
    }

    WEBSOCKET_OPCODE_NAMES[value as usize]
}

/// The largest payload NetHook2 will copy out of the host (the WebSocket CM
/// message limit).
pub(crate) const MAX_HOST_PACKET_LEN: u32 = 64 * 1024 * 1024;

/// Returns the number of bytes at `data` that are readable, capped at `len`.
///
/// # Safety
///
/// `data` must be non-null.
pub(crate) unsafe fn readable_len(data: *const u8, len: usize) -> usize {
    if data.is_null() || len == 0 || len > MAX_HOST_PACKET_LEN as usize {
        return 0;
    }

    let start = data as usize;
    let end = match start.checked_add(len) {
        Some(end) => end,
        None => return 0,
    };

    let mut cursor = start;
    while cursor < end {
        let mut info = std::mem::MaybeUninit::<MEMORY_BASIC_INFORMATION>::uninit();

        // SAFETY: `info` points at a buffer of exactly the size the API expects.
        let written = VirtualQuery(
            Some(cursor as *const c_void),
            info.as_mut_ptr(),
            size_of::<MEMORY_BASIC_INFORMATION>(),
        );
        if written == 0 {
            break;
        }

        // SAFETY: the query succeeded, so the buffer was filled in.
        let info = info.assume_init();
        if info.State != MEM_COMMIT || (info.Protect & (PAGE_NOACCESS | PAGE_GUARD)).0 != 0 {
            break;
        }

        let region_start = info.BaseAddress as usize;
        let region_end = match region_start.checked_add(info.RegionSize) {
            Some(end) => end,
            None => break,
        };
        if cursor < region_start || cursor >= region_end {
            break;
        }

        let step = (end - cursor).min(region_end - cursor);
        if step == 0 {
            break;
        }
        cursor += step;
    }

    cursor - start
}

/// A network packet handed to `CCMInterface::RecvPkt`.
///
/// The layout is load bearing: NetHook2 reads `m_pubData` and `m_cubData` straight
/// out of the object the Steam client passes to the hooked function.
#[derive(Clone, Copy, Debug)]
#[allow(non_snake_case)]
#[repr(C)]
pub struct CNetPacket {
    /// The connection the packet belongs to.
    pub m_hConnection: HCONNECTION,
    /// Unknown.
    pub m_unUnk1: u32,
    /// Unknown.
    pub m_unUnk2: u32,
    /// The packet payload.
    pub m_pubData: *mut u8,
    /// The length of the packet payload.
    pub m_cubData: u32,
    /// The reference count.
    pub m_cRef: i32,
    /// The network buffer the packet was read from.
    pub m_pubNetworkBuffer: *mut u8,
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Memory::{
        VirtualAlloc, VirtualFree, VirtualProtect, MEM_RELEASE, MEM_RESERVE, PAGE_PROTECTION_FLAGS,
        PAGE_READWRITE,
    };

    #[test]
    fn readable_len_rejects_null_zero_oversized_and_overflowing_ranges() {
        let data = [1u8, 2, 3, 4];

        // SAFETY: the probe either does not dereference or uses the four byte array.
        unsafe {
            assert_eq!(0, readable_len(std::ptr::null(), 4));
            assert_eq!(0, readable_len(data.as_ptr(), 0));
            assert_eq!(
                0,
                readable_len(data.as_ptr(), MAX_HOST_PACKET_LEN as usize + 1)
            );
            assert_eq!(0, readable_len(usize::MAX as *const u8, 1));
            assert_eq!(4, readable_len(data.as_ptr(), 4));
        }
    }

    #[test]
    fn readable_len_stops_at_unreadable_memory() {
        let page = 4096usize;

        // SAFETY: both pages are allocated and freed in this test, and the second
        // page is only queried, never read.
        unsafe {
            let base = VirtualAlloc(None, page * 2, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            assert!(!base.is_null());

            let mut old_protect = PAGE_PROTECTION_FLAGS(0);
            assert!(VirtualProtect(base.add(page), page, PAGE_NOACCESS, &mut old_protect).is_ok());

            assert_eq!(page, readable_len(base as *const u8, page * 2));
            assert_eq!(0, readable_len(base.add(page) as *const u8, 1));

            assert!(VirtualFree(base, 0, MEM_RELEASE).is_ok());
        }
    }
}
