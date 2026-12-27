//! Typed reads and writes of HAL object properties.
//!
//! Every CoreAudio question is "property P of object O in scope S, element E". These helpers turn
//! the untyped `AudioObjectGetPropertyData` into typed calls and an `OSStatus` into an
//! [`IoError`]. None of them may run on the IOProc thread.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, AudioObjectPropertyElement, AudioObjectPropertyScope,
    AudioObjectPropertySelector, AudioObjectSetPropertyData, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal,
};
use objc2_core_foundation::{CFRetained, CFString};
use zonus_io_api::{IoError, IoResult};

/// Plain C data a property can hold: any bit pattern, including all zeros, is a valid value.
///
/// # Safety
/// Only for `#[repr(C)]` types without pointers that need to be valid, references or niches.
pub(crate) unsafe trait Pod: Copy {}

unsafe impl Pod for u32 {}
unsafe impl Pod for f64 {}
unsafe impl Pod for usize {}
unsafe impl Pod for objc2_core_audio_types::AudioValueRange {}
unsafe impl Pod for objc2_core_audio_types::AudioStreamBasicDescription {}

fn zeroed<T: Pod>() -> T {
    // SAFETY: Pod says all zeros is a valid T.
    unsafe { std::mem::zeroed() }
}

pub(crate) fn address(
    selector: AudioObjectPropertySelector,
    scope: AudioObjectPropertyScope,
    element: AudioObjectPropertyElement,
) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: element,
    }
}

pub(crate) fn global(selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
    address(
        selector,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain,
    )
}

/// A four-character code, printable, for error messages.
pub(crate) fn fourcc(code: u32) -> String {
    let bytes = code.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        format!("'{}'", String::from_utf8_lossy(&bytes))
    } else {
        format!("{code:#x}")
    }
}

pub(crate) fn check(status: i32, what: &str, addr: &AudioObjectPropertyAddress) -> IoResult<()> {
    if status == 0 {
        return Ok(());
    }
    let message = format!(
        "{what} {} (scope {}, element {}): OSStatus {} ({})",
        fourcc(addr.mSelector),
        fourcc(addr.mScope),
        addr.mElement,
        status,
        fourcc(status as u32)
    );
    // kAudioHardwareBadObjectError and kAudioHardwareBadDeviceError: the object is gone.
    if status == 0x216f626a || status == 0x21646576 {
        Err(IoError::NotFound(message))
    } else {
        Err(IoError::Backend(message))
    }
}

/// Size in bytes of a property's value.
pub(crate) fn size_of(object: AudioObjectID, addr: AudioObjectPropertyAddress) -> IoResult<u32> {
    let mut size = 0u32;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    check(status, "size of", &addr)?;
    Ok(size)
}

/// A fixed-size plain value (`u32`, `f64`, a C struct).
pub(crate) fn get<T: Pod>(object: AudioObjectID, addr: AudioObjectPropertyAddress) -> IoResult<T> {
    let mut value: T = zeroed();
    let mut size = size_of_val_u32(&value);
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast::<c_void>(),
        )
    };
    check(status, "get", &addr)?;
    Ok(value)
}

/// A variable-length array of plain values.
pub(crate) fn get_array<T: Pod>(
    object: AudioObjectID,
    addr: AudioObjectPropertyAddress,
) -> IoResult<Vec<T>> {
    let bytes = size_of(object, addr)?;
    let mut items = vec![zeroed::<T>(); bytes as usize / std::mem::size_of::<T>()];
    if items.is_empty() {
        return Ok(items);
    }
    let mut size = (items.len() * std::mem::size_of::<T>()) as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(items.as_mut_ptr()).cast::<c_void>(),
        )
    };
    check(status, "get", &addr)?;
    items.truncate(size as usize / std::mem::size_of::<T>());
    Ok(items)
}

/// A variable-size value read as raw bytes, aligned for any HAL struct (an `AudioBufferList`).
pub(crate) fn get_bytes(
    object: AudioObjectID,
    addr: AudioObjectPropertyAddress,
) -> IoResult<Vec<u64>> {
    let bytes = size_of(object, addr)?;
    let mut words = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    let mut size = bytes;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(words.as_mut_ptr()).cast::<c_void>(),
        )
    };
    check(status, "get", &addr)?;
    Ok(words)
}

/// A `CFStringRef` property (names, UIDs). The HAL hands over a retained reference.
pub(crate) fn get_string(
    object: AudioObjectID,
    addr: AudioObjectPropertyAddress,
) -> IoResult<String> {
    let mut raw: *const CFString = std::ptr::null();
    let mut size = std::mem::size_of::<*const CFString>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut raw).cast::<c_void>(),
        )
    };
    check(status, "get", &addr)?;
    let Some(ptr) = NonNull::new(raw as *mut CFString) else {
        return Ok(String::new());
    };
    // SAFETY: the HAL returns a +1 reference for CFString properties; we own it from here on.
    let string = unsafe { CFRetained::from_raw(ptr) };
    Ok(string.to_string())
}

pub(crate) fn set<T: Pod>(
    object: AudioObjectID,
    addr: AudioObjectPropertyAddress,
    value: T,
) -> IoResult<()> {
    let status = unsafe {
        AudioObjectSetPropertyData(
            object,
            NonNull::from(&addr),
            0,
            std::ptr::null(),
            size_of_val_u32(&value),
            NonNull::from(&value).cast::<c_void>(),
        )
    };
    check(status, "set", &addr)
}

fn size_of_val_u32<T>(value: &T) -> u32 {
    std::mem::size_of_val(value) as u32
}
