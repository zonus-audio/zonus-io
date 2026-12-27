//! What the other modules share of the Windows calls: owned handles, events, SysEx buffers and
//! error codes.

use std::ffi::c_void;
use std::ptr::{addr_of, addr_of_mut};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{MHDR_DONE, MIDIERR_NODEVICE, MIDIHDR};
use windows::Win32::Media::{
    MMSYSERR_ALLOCATED, MMSYSERR_BADDEVICEID, MMSYSERR_INVALHANDLE, MMSYSERR_NODRIVER,
    MMSYSERR_NOERROR,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::PCWSTR;
use zonus_io_api::{IoError, IoResult};

/// The size every call wants along with a header.
pub(crate) const HEADER_SIZE: u32 = size_of::<MIDIHDR>() as u32;

/// A WinMM result, `what` being the call and the port it was for.
pub(crate) fn check(code: u32, what: &str) -> IoResult<()> {
    match code {
        MMSYSERR_NOERROR => Ok(()),
        MMSYSERR_ALLOCATED => Err(IoError::Busy(format!("{what}: another program has it"))),
        MMSYSERR_BADDEVICEID | MMSYSERR_NODRIVER | MMSYSERR_INVALHANDLE | MIDIERR_NODEVICE => {
            Err(IoError::NotFound(format!("{what}: MMSYSERR {code}")))
        }
        _ => Err(IoError::Backend(format!("{what}: MMSYSERR {code}"))),
    }
}

pub(crate) fn win32<T>(result: windows::core::Result<T>, what: &str) -> IoResult<T> {
    result.map_err(|e| IoError::Backend(format!("{what}: {e}")))
}

/// A kernel handle, closed when dropped.
pub(crate) struct Owned(HANDLE);

// SAFETY: a kernel handle belongs to the process, not to a thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Owned {
    pub fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: ours, and nobody waits on it any more.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// An event that wakes one waiter and resets itself.
pub(crate) struct Event(Owned);

impl Event {
    pub fn new() -> IoResult<Self> {
        // SAFETY: no name and no attributes; the handle is owned by the result.
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) };
        Ok(Self(Owned::new(win32(event, "an event")?)))
    }

    pub fn handle(&self) -> HANDLE {
        self.0.handle()
    }

    /// Real-time safe, and one of the few calls allowed in a WinMM callback.
    pub fn set(&self) {
        // SAFETY: our own event.
        let _ = unsafe { SetEvent(self.handle()) };
    }

    /// Whether it was set within `ms`.
    pub fn wait(&self, ms: u32) -> bool {
        // SAFETY: our own event.
        unsafe { WaitForSingleObject(self.handle(), ms) == WAIT_OBJECT_0 }
    }

    /// Until this or `other` is signalled.
    pub fn wait_or(&self, other: HANDLE) {
        // SAFETY: two handles the caller keeps alive.
        unsafe { WaitForMultipleObjects(&[self.handle(), other], false, u32::MAX) };
    }
}

/// A SysEx buffer and the header the driver knows it by. The driver writes to both, so they stay
/// where they are and are only reached through pointers.
pub(crate) struct Buffer {
    header: *mut MIDIHDR,
    data: *mut [u8],
}

// SAFETY: plain memory; who touches it when is the driver's protocol (`MHDR_DONE`, the callbacks).
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

impl Buffer {
    /// `user` comes back in the header (`dwUser`).
    pub fn new(bytes: Vec<u8>, user: usize) -> Self {
        let data = Box::into_raw(bytes.into_boxed_slice());
        let mut header = MIDIHDR::default();
        header.lpData.0 = data.cast::<u8>();
        header.dwBufferLength = data.len() as u32;
        header.dwBytesRecorded = data.len() as u32;
        header.dwUser = user;
        Self {
            header: Box::into_raw(Box::new(header)),
            data,
        }
    }

    pub fn header(&self) -> *mut MIDIHDR {
        self.header
    }

    /// The driver has finished with it.
    pub fn is_done(&self) -> bool {
        // SAFETY: valid for as long as `self`; volatile because the driver writes it.
        let flags = unsafe { addr_of!((*self.header).dwFlags).read_unaligned() };
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        flags & MHDR_DONE != 0
    }

    /// Ready to be filled again.
    ///
    /// # Safety
    /// The driver must have given it back.
    pub unsafe fn empty(&self) {
        // SAFETY: valid for as long as `self`, and ours by the caller's promise.
        unsafe { addr_of_mut!((*self.header).dwBytesRecorded).write_unaligned(0) };
    }

    /// Leaves the memory to a driver that did not give it back.
    pub fn leak(self) {
        std::mem::forget(self);
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: both came from `Box::into_raw` in `new`, and the driver has given them back
        // (otherwise the owner leaks them).
        unsafe {
            drop(Box::from_raw(self.header));
            drop(Box::from_raw(self.data));
        }
    }
}

/// The bytes a header holds.
///
/// # Safety
/// `header` must be valid with its data, and not be written to while the slice lives.
pub(crate) unsafe fn recorded<'a>(header: *const MIDIHDR) -> &'a [u8] {
    // SAFETY: by the caller's promise; the count is held to the buffer's size.
    unsafe {
        let data = addr_of!((*header).lpData).read_unaligned().0;
        let count = addr_of!((*header).dwBytesRecorded).read_unaligned();
        let size = addr_of!((*header).dwBufferLength).read_unaligned();
        if data.is_null() {
            return &[];
        }
        std::slice::from_raw_parts(data, count.min(size) as usize)
    }
}

/// A WinMM port handle: any thread may use one.
#[derive(Clone, Copy)]
pub(crate) struct Port<T>(T);

// SAFETY: WinMM's handles belong to the process; its calls are made from any thread.
unsafe impl<T> Send for Port<T> {}
unsafe impl<T> Sync for Port<T> {}

impl<T: Copy> Port<T> {
    pub fn new(handle: T) -> Self {
        Self(handle)
    }

    pub fn get(&self) -> T {
        self.0
    }
}

/// A port's place in WinMM's list, where a call wants a handle.
pub(crate) fn index_as_handle(index: u32) -> *mut c_void {
    index as usize as *mut c_void
}
