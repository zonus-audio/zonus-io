//! The installed drivers (the registry's `HKLM\SOFTWARE\ASIO`), one driver instance and what it
//! says of itself, and the single-threaded apartment and window a driver is loaded with.
//!
//! An ASIO driver is an in-process COM object created with its CLSID as both class and interface
//! id, on a single-threaded apartment; it is called from that thread only. `init` takes a window
//! handle, to which some drivers post messages of their own, so the thread that loads one owns a
//! message-only window and pumps its messages.

use std::ffi::{c_char, c_void};

use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSIDFromString, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::{GUID, HRESULT, PCWSTR, PWSTR, w};
use zonus_io_api::{
    BackendKind, BufferSizes, ChannelInfo, DeviceId, DeviceInfo, IoError, IoResult,
};

use super::convert::Sample;
use super::sys::*;

#[link(name = "ole32")]
unsafe extern "system" {
    // Declared here rather than taken from `windows`, whose wrapper ties the interface id to a
    // Rust type: an ASIO driver is asked for its own CLSID as the interface.
    #[link_name = "CoCreateInstance"]
    fn co_create_instance(
        clsid: *const GUID,
        outer: *mut c_void,
        context: u32,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT;
}

/// The rates a device is asked about; the standard ones, as WASAPI's exclusive mode does.
pub(crate) const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

/// An installed driver, as the registry names it.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub name: String,
    pub clsid: String,
}

/// The installed drivers, in the registry's order. Empty where ASIO was never installed.
pub(crate) fn installed() -> Vec<Entry> {
    let mut list = Vec::new();
    let mut key = HKEY::default();
    // SAFETY: valid key names and out pointer; the key is closed below.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\ASIO"),
            None,
            KEY_READ,
            &mut key,
        )
    };
    if opened != ERROR_SUCCESS {
        return list;
    }
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        // SAFETY: the buffer and its length in characters.
        let r = unsafe {
            RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if r != ERROR_SUCCESS {
            break;
        }
        let mut clsid = [0u16; 64];
        let mut size = (clsid.len() * 2) as u32;
        // SAFETY: the subkey's name as enumerated (zero-terminated), the buffer and its size in
        // bytes.
        let r = unsafe {
            RegGetValueW(
                key,
                PCWSTR(name.as_ptr()),
                w!("CLSID"),
                RRF_RT_REG_SZ,
                None,
                Some(clsid.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if r == ERROR_SUCCESS {
            list.push(Entry {
                name: String::from_utf16_lossy(&name[..len as usize]),
                clsid: wide_str(&clsid).to_ascii_uppercase(),
            });
        }
    }
    // SAFETY: the key opened above.
    let _ = unsafe { RegCloseKey(key) };
    list
}

fn wide_str(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

fn c_str(c: &[c_char]) -> String {
    let bytes: Vec<u8> = c
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

pub(crate) fn parse_clsid(clsid: &str) -> IoResult<GUID> {
    let wide: Vec<u16> = clsid.encode_utf16().chain(Some(0)).collect();
    // SAFETY: a zero-terminated string.
    unsafe { CLSIDFromString(PCWSTR(wide.as_ptr())) }
        .map_err(|e| IoError::NotFound(format!("ASIO driver {clsid}: {e}")))
}

/// The calling thread in a single-threaded apartment until dropped, on the same thread.
pub(crate) struct Apartment(bool);

impl Apartment {
    pub(crate) fn enter() -> Self {
        // SAFETY: paired with CoUninitialize on drop when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Apartment(hr.is_ok())
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: this thread's successful CoInitializeEx.
            unsafe { CoUninitialize() };
        }
    }
}

/// A message-only window for `init`, destroyed on drop (on the thread that made it).
pub(crate) struct Window(HWND);

impl Window {
    pub(crate) fn new() -> Self {
        // SAFETY: a system class and a message-only parent; a failure leaves a null handle, which
        // drivers accept too.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("zonus-asio"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap_or_default();
        Window(hwnd)
    }

    pub(crate) fn handle(&self) -> *mut c_void {
        self.0.0
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: the window this thread made.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

/// Dispatches the messages waiting for this thread's windows.
pub(crate) fn pump() {
    let mut msg = MSG::default();
    // SAFETY: a valid MSG; the messages are this thread's.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// An ASIO call's result.
fn check(what: &str, e: ASIOError) -> IoResult<()> {
    match e {
        ASE_OK | ASE_SUCCESS => Ok(()),
        ASE_NotPresent => Err(IoError::NotFound(format!("ASIO {what}: not present"))),
        ASE_InvalidParameter => Err(IoError::Unsupported(format!(
            "ASIO {what}: invalid parameter"
        ))),
        ASE_InvalidMode => Err(IoError::Busy(format!("ASIO {what}: invalid mode"))),
        ASE_HWMalfunction => Err(IoError::Backend(format!(
            "ASIO {what}: hardware malfunction"
        ))),
        ASE_NoClock => Err(IoError::Backend(format!("ASIO {what}: no clock"))),
        ASE_NoMemory => Err(IoError::Backend(format!("ASIO {what}: no memory"))),
        e => Err(IoError::Backend(format!("ASIO {what}: error {e}"))),
    }
}

/// One loaded driver. Not `Send`: it stays on the apartment's thread that loaded it.
pub(crate) struct Driver {
    ptr: *mut Iasio,
}

impl Driver {
    /// Creates and initialises the driver. `Busy` when `init` refuses (another program has the
    /// device, or it is unplugged), with the driver's own message.
    pub(crate) fn load(clsid: &GUID, window: &Window) -> IoResult<Driver> {
        let mut out = std::ptr::null_mut();
        // SAFETY: valid GUIDs and out pointer.
        let hr = unsafe {
            co_create_instance(
                clsid,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER.0,
                clsid,
                &mut out,
            )
        };
        if hr.is_err() || out.is_null() {
            return Err(IoError::NotFound(format!(
                "ASIO driver {clsid:?}: {}",
                windows::core::Error::from(hr)
            )));
        }
        let driver = Driver { ptr: out.cast() };
        // SAFETY: the object just created; `init` before any other call, as the SDK requires.
        if unsafe { (driver.vt().init)(driver.ptr, window.handle()) } == 0 {
            return Err(IoError::Busy(format!(
                "ASIO driver refused to start: {}",
                driver.error_message()
            )));
        }
        Ok(driver)
    }

    fn vt(&self) -> &IasioVtbl {
        // SAFETY: a live COM object's table.
        unsafe { &*(*self.ptr).vtbl }
    }

    pub(crate) fn raw(&self) -> *mut Iasio {
        self.ptr
    }

    pub(crate) fn error_message(&self) -> String {
        let mut b = [0 as c_char; 256];
        // SAFETY: at most 124 bytes are written.
        unsafe { (self.vt().get_error_message)(self.ptr, b.as_mut_ptr()) };
        c_str(&b)
    }

    pub(crate) fn channels(&self) -> IoResult<(usize, usize)> {
        let (mut i, mut o) = (0, 0);
        // SAFETY: valid out pointers.
        check("getChannels", unsafe {
            (self.vt().get_channels)(self.ptr, &mut i, &mut o)
        })?;
        Ok((i.max(0) as usize, o.max(0) as usize))
    }

    /// (min, max, preferred, granularity).
    pub(crate) fn buffer_size(&self) -> IoResult<(i32, i32, i32, i32)> {
        let (mut a, mut b, mut c, mut d) = (0, 0, 0, 0);
        // SAFETY: valid out pointers.
        check("getBufferSize", unsafe {
            (self.vt().get_buffer_size)(self.ptr, &mut a, &mut b, &mut c, &mut d)
        })?;
        Ok((a, b, c, d))
    }

    pub(crate) fn can_rate(&self, rate: u32) -> bool {
        // SAFETY: a plain call.
        unsafe { (self.vt().can_sample_rate)(self.ptr, f64::from(rate)) == ASE_OK }
    }

    pub(crate) fn rate(&self) -> IoResult<f64> {
        let mut r = 0.0;
        // SAFETY: a valid out pointer.
        check("getSampleRate", unsafe {
            (self.vt().get_sample_rate)(self.ptr, &mut r)
        })?;
        Ok(r)
    }

    pub(crate) fn set_rate(&self, rate: u32) -> IoResult<()> {
        // SAFETY: a plain call.
        check("setSampleRate", unsafe {
            (self.vt().set_sample_rate)(self.ptr, f64::from(rate))
        })
    }

    pub(crate) fn channel_info(&self, channel: usize, input: bool) -> IoResult<ASIOChannelInfo> {
        let mut info = ASIOChannelInfo {
            channel: channel as i32,
            isInput: input as i32,
            ..Default::default()
        };
        // SAFETY: a valid in/out structure.
        check("getChannelInfo", unsafe {
            (self.vt().get_channel_info)(self.ptr, &mut info)
        })?;
        Ok(info)
    }

    pub(crate) fn latencies(&self) -> IoResult<(u32, u32)> {
        let (mut i, mut o) = (0, 0);
        // SAFETY: valid out pointers.
        check("getLatencies", unsafe {
            (self.vt().get_latencies)(self.ptr, &mut i, &mut o)
        })?;
        Ok((i.max(0) as u32, o.max(0) as u32))
    }

    /// # Safety
    /// `callbacks` must stay valid, at the same address, until [`Self::dispose_buffers`].
    pub(crate) unsafe fn create_buffers(
        &self,
        infos: &mut [ASIOBufferInfo],
        frames: u32,
        callbacks: *mut ASIOCallbacks,
    ) -> IoResult<()> {
        // SAFETY: the slice and its length; the caller keeps `callbacks` alive.
        check("createBuffers", unsafe {
            (self.vt().create_buffers)(
                self.ptr,
                infos.as_mut_ptr(),
                infos.len() as i32,
                frames as i32,
                callbacks,
            )
        })
    }

    pub(crate) fn dispose_buffers(&self) {
        // SAFETY: a plain call; harmless without buffers.
        let _ = unsafe { (self.vt().dispose_buffers)(self.ptr) };
    }

    pub(crate) fn start(&self) -> IoResult<()> {
        // SAFETY: a plain call.
        check("start", unsafe { (self.vt().start)(self.ptr) })
    }

    pub(crate) fn stop(&self) {
        // SAFETY: a plain call.
        let _ = unsafe { (self.vt().stop)(self.ptr) };
    }

    /// Whether the driver takes `outputReady` (it then plays a buffer as soon as it is told).
    pub(crate) fn output_ready(&self) -> bool {
        // SAFETY: a plain call.
        unsafe { (self.vt().output_ready)(self.ptr) == ASE_OK }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // SAFETY: the reference CoCreateInstance gave.
        unsafe { (self.vt().release)(self.ptr) };
    }
}

/// The sizes `getBufferSize` allows: a granularity of -1 means powers of two, 0 the preferred size
/// only, a positive one steps from the minimum.
pub(crate) fn buffer_sizes(min: i32, max: i32, preferred: i32, granularity: i32) -> BufferSizes {
    let preferred = preferred.max(1) as u32;
    if min <= 0 || max < min {
        return BufferSizes::List(vec![preferred]);
    }
    let (min, max) = (min as u32, max as u32);
    let mut list: Vec<u32> = match granularity {
        -1 => (0..31)
            .map(|s| 1u32 << s)
            .filter(|p| (min..=max).contains(p))
            .collect(),
        1 => return BufferSizes::Range { min, max },
        g if g > 1 => (min..=max).step_by(g as usize).collect(),
        _ => vec![min, max],
    };
    list.push(preferred);
    list.sort_unstable();
    list.dedup();
    BufferSizes::List(list)
}

/// A loaded driver as a device.
pub(crate) fn describe(entry: &Entry, driver: &Driver) -> IoResult<DeviceInfo> {
    let (n_in, n_out) = driver.channels()?;
    let names = |n: usize, input: bool| -> Vec<ChannelInfo> {
        (0..n)
            .map(|c| ChannelInfo {
                name: driver.channel_info(c, input).ok().map(|i| c_str(&i.name)),
            })
            .collect()
    };
    let (min, max, preferred, granularity) = driver.buffer_size()?;
    let current = driver.rate().map(|r| r.round() as u32).unwrap_or(0);
    let mut rates: Vec<u32> = RATES
        .iter()
        .copied()
        .filter(|&r| driver.can_rate(r))
        .collect();
    if current > 0 && !rates.contains(&current) {
        rates.push(current);
        rates.sort_unstable();
    }
    Ok(DeviceInfo {
        id: DeviceId(entry.clsid.clone()),
        // The registry's name: the driver's own is cut at 31 bytes and often generic.
        name: entry.name.clone(),
        backend: BackendKind::Asio,
        inputs: names(n_in, true),
        outputs: names(n_out, false),
        default_sample_rate: if current > 0 {
            current
        } else {
            rates.first().copied().unwrap_or(48_000)
        },
        sample_rates: rates,
        buffer_sizes: buffer_sizes(min, max, preferred, granularity),
        default_buffer_frames: preferred.max(1) as u32,
        is_default_input: false,
        is_default_output: false,
        supports_duplex: true,
    })
}

/// Whether every channel the stream asks for has a type this host converts; the offending one as
/// an error otherwise.
pub(crate) fn sample_of(driver: &Driver, channel: u32, input: bool) -> IoResult<Sample> {
    let info = driver.channel_info(channel as usize, input)?;
    Sample::of(info.type_).ok_or_else(|| {
        IoError::Unsupported(format!(
            "ASIO {} channel {channel}: sample type {}",
            if input { "input" } else { "output" },
            info.type_
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_sizes_follow_the_granularity() {
        assert_eq!(
            buffer_sizes(64, 1024, 256, -1),
            BufferSizes::List(vec![64, 128, 256, 512, 1024])
        );
        assert_eq!(buffer_sizes(48, 48, 48, 0), BufferSizes::List(vec![48]));
        assert_eq!(
            buffer_sizes(32, 2048, 512, 1),
            BufferSizes::Range { min: 32, max: 2048 }
        );
        assert_eq!(
            buffer_sizes(64, 256, 192, 64),
            BufferSizes::List(vec![64, 128, 192, 256])
        );
        // A preferred size off the steps is still offered; nonsense falls back to it.
        assert_eq!(
            buffer_sizes(64, 256, 100, 64),
            BufferSizes::List(vec![64, 100, 128, 192, 256])
        );
        assert_eq!(buffer_sizes(0, 0, 512, 0), BufferSizes::List(vec![512]));
    }

    #[test]
    fn the_registry_lists_without_failing() {
        // The machine may have no driver; the list is then empty, never an error.
        for e in installed() {
            assert!(e.clsid.starts_with('{'), "{e:?}");
            assert!(parse_clsid(&e.clsid).is_ok(), "{e:?}");
        }
    }
}
