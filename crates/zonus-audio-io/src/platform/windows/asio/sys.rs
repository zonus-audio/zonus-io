//! ASIO's C types (`bindings.rs`, generated from `third_party/asio/asio.h`), and the driver
//! interface `IASIO` (`third_party/asio/iasiodrv.h`), whose virtual methods bindgen cannot make: a COM-style
//! object whose first field is its table of methods, in the header's order after IUnknown's three.
//! On x86-64 Windows a C++ virtual method takes `this` first in the one calling convention there
//! is, which is what `extern "system"` names.
#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::all
)]

use std::ffi::{c_char, c_void};

include!("bindings.rs");

#[repr(C)]
pub struct Iasio {
    pub vtbl: *const IasioVtbl,
}

type This = *mut Iasio;

#[repr(C)]
pub struct IasioVtbl {
    pub query_interface:
        unsafe extern "system" fn(This, *const windows::core::GUID, *mut *mut c_void) -> i32,
    pub add_ref: unsafe extern "system" fn(This) -> u32,
    pub release: unsafe extern "system" fn(This) -> u32,
    pub init: unsafe extern "system" fn(This, *mut c_void) -> ASIOBool,
    pub get_driver_name: unsafe extern "system" fn(This, *mut c_char),
    pub get_driver_version: unsafe extern "system" fn(This) -> ASIOInt32,
    pub get_error_message: unsafe extern "system" fn(This, *mut c_char),
    pub start: unsafe extern "system" fn(This) -> ASIOError,
    pub stop: unsafe extern "system" fn(This) -> ASIOError,
    pub get_channels: unsafe extern "system" fn(This, *mut ASIOInt32, *mut ASIOInt32) -> ASIOError,
    pub get_latencies: unsafe extern "system" fn(This, *mut ASIOInt32, *mut ASIOInt32) -> ASIOError,
    pub get_buffer_size: unsafe extern "system" fn(
        This,
        *mut ASIOInt32,
        *mut ASIOInt32,
        *mut ASIOInt32,
        *mut ASIOInt32,
    ) -> ASIOError,
    pub can_sample_rate: unsafe extern "system" fn(This, ASIOSampleRate) -> ASIOError,
    pub get_sample_rate: unsafe extern "system" fn(This, *mut ASIOSampleRate) -> ASIOError,
    pub set_sample_rate: unsafe extern "system" fn(This, ASIOSampleRate) -> ASIOError,
    pub get_clock_sources:
        unsafe extern "system" fn(This, *mut ASIOClockSource, *mut ASIOInt32) -> ASIOError,
    pub set_clock_source: unsafe extern "system" fn(This, ASIOInt32) -> ASIOError,
    pub get_sample_position:
        unsafe extern "system" fn(This, *mut ASIOSamples, *mut ASIOTimeStamp) -> ASIOError,
    pub get_channel_info: unsafe extern "system" fn(This, *mut ASIOChannelInfo) -> ASIOError,
    pub create_buffers: unsafe extern "system" fn(
        This,
        *mut ASIOBufferInfo,
        ASIOInt32,
        ASIOInt32,
        *mut ASIOCallbacks,
    ) -> ASIOError,
    pub dispose_buffers: unsafe extern "system" fn(This) -> ASIOError,
    pub control_panel: unsafe extern "system" fn(This) -> ASIOError,
    pub future: unsafe extern "system" fn(This, ASIOInt32, *mut c_void) -> ASIOError,
    pub output_ready: unsafe extern "system" fn(This) -> ASIOError,
}
