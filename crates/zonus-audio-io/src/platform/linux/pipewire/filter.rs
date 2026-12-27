//! A stream's node: a `pw_filter` with one DSP port per channel each way, and the real-time
//! `process` that runs the callback over this cycle's buffers. pipewire-rs 0.10 has no filter
//! wrapper, so this is the C API through `pipewire::sys`; nothing else here is unsafe.
//!
//! PipeWire runs `process` on its data thread (`PW_FILTER_FLAG_RT_PROCESS`) once per graph cycle,
//! with the cycle's quantum. The callback gets blocks of at most the size the stream was opened
//! with: a quantum larger than that (PipeWire forces 1024 on a Ubuntu Studio machine) is split
//! into several blocks of one cycle, smaller ones run as they come.

use std::ffi::{CString, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use pipewire::properties::properties;
use pipewire::spa::sys as spa_sys;
use pipewire::sys as pw_sys;
use zonus_io_api::{AudioCallback, IoError, IoResult, ProcessContext};

use super::super::clock::host_ns;

/// The most channels a side opens; the block's slice tables live on the stack (as ALSA's, JACK's).
pub(crate) const MAX_CHANNELS: usize = 256;
/// The largest quantum a cycle is run at; PipeWire's own ceiling. A longer cycle is silence.
pub(crate) const MAX_QUANTUM: usize = 8192;

/// What the control thread and `process` share. Atomics only.
#[derive(Default)]
pub(crate) struct RtShared {
    /// The callback runs; otherwise `process` writes silence.
    pub running: AtomicBool,
    /// The last cycle's quantum, in frames.
    pub quantum: AtomicU32,
    /// The graph's rate where it is not the stream's (0 while they agree): the callback is not run.
    pub wrong_rate: AtomicU32,
    /// Cycles the callback ran in.
    pub cycles: AtomicU64,
}

/// Everything `process` owns. Reached only from the data thread while the filter lives.
struct Rt {
    callback: Box<dyn AudioCallback>,
    inputs: Vec<*mut c_void>,
    outputs: Vec<*mut c_void>,
    /// Read in place of an input port with no buffer this cycle.
    zeros: Vec<f32>,
    /// Written in place of an output port with no buffer this cycle, one per port.
    trash: Vec<Vec<f32>>,
    block: usize,
    rate: u32,
    sample_time: u64,
    last_xrun: u64,
    shared: Arc<RtShared>,
}

/// A connected filter. Dropping it destroys the node; `process` never runs after that returns.
pub(crate) struct Filter {
    raw: *mut pw_sys::pw_filter,
    // Kept where PipeWire points until the filter is destroyed: the listener hook and its events,
    // and `process`'s state. Freed in Drop, after the destroy.
    hook: *mut spa_sys::spa_hook,
    events: Box<pw_sys::pw_filter_events>,
    rt: *mut Rt,
}

pub(crate) struct Spec<'a> {
    pub name: &'a str,
    pub rate: u32,
    pub block: u32,
    pub inputs: usize,
    pub outputs: usize,
}

/// Port names on the node: `input_1` …, `output_1` …
pub(crate) fn port_name(input: bool, i: usize) -> String {
    format!("{}_{}", if input { "input" } else { "output" }, i + 1)
}

impl Filter {
    /// The node, connected inactive: its ports appear in the registry, `process` writes silence
    /// until it is made [active](Filter::set_active) and [`RtShared::running`] is set.
    pub fn new(
        core: &pipewire::core::Core,
        spec: &Spec<'_>,
        callback: Box<dyn AudioCallback>,
        shared: Arc<RtShared>,
    ) -> IoResult<Self> {
        let props = properties! {
            "media.type" => "Audio",
            "media.category" => "Duplex",
            "media.role" => "DSP",
            "node.name" => spec.name,
            "node.description" => spec.name,
            "node.latency" => format!("{}/{}", spec.block, spec.rate),
            "node.rate" => format!("1/{}", spec.rate),
            "node.always-process" => "true",
        };
        let name = CString::new(spec.name).unwrap();
        // SAFETY: a live core; the properties are handed over (pw_filter_new takes them).
        let raw =
            unsafe { pw_sys::pw_filter_new(core.as_raw_ptr(), name.as_ptr(), props.into_raw()) };
        if raw.is_null() {
            return Err(IoError::Backend(
                "PipeWire: the filter could not be made".into(),
            ));
        }
        let add = |input: bool, i: usize| {
            let props = properties! {
                "format.dsp" => "32 bit float mono audio",
                "port.name" => port_name(input, i),
            };
            let dir = if input {
                spa_sys::SPA_DIRECTION_INPUT
            } else {
                spa_sys::SPA_DIRECTION_OUTPUT
            };
            // SAFETY: the live filter; the properties are handed over; no extra port data.
            unsafe {
                pw_sys::pw_filter_add_port(
                    raw,
                    dir,
                    pw_sys::pw_filter_port_flags_PW_FILTER_PORT_FLAG_MAP_BUFFERS,
                    0,
                    props.into_raw(),
                    ptr::null_mut(),
                    0,
                )
            }
        };
        let inputs: Vec<*mut c_void> = (0..spec.inputs).map(|i| add(true, i)).collect();
        let outputs: Vec<*mut c_void> = (0..spec.outputs).map(|i| add(false, i)).collect();
        if inputs.iter().chain(&outputs).any(|p| p.is_null()) {
            // SAFETY: made above, not connected, nothing listens.
            unsafe { pw_sys::pw_filter_destroy(raw) };
            return Err(IoError::Backend(
                "PipeWire: a port could not be added".into(),
            ));
        }
        let rt = Box::into_raw(Box::new(Rt {
            callback,
            zeros: vec![0.0; MAX_QUANTUM],
            trash: vec![vec![0.0; MAX_QUANTUM]; outputs.len()],
            inputs,
            outputs,
            block: spec.block as usize,
            rate: spec.rate,
            sample_time: 0,
            last_xrun: 0,
            shared,
        }));
        // SAFETY: all-None callbacks are a valid events table; the two set are below.
        let mut events: Box<pw_sys::pw_filter_events> = Box::new(unsafe { std::mem::zeroed() });
        events.version = pw_sys::PW_VERSION_FILTER_EVENTS;
        events.process = Some(on_process);
        // SAFETY: a zeroed hook is what spa_hook_list_append expects.
        let hook = Box::into_raw(Box::new(unsafe { std::mem::zeroed::<spa_sys::spa_hook>() }));
        let filter = Filter {
            raw,
            hook,
            events,
            rt,
        };
        // SAFETY: the hook, the events and `rt` stay where they are until the filter is destroyed
        // (Drop), which happens before they are freed.
        let res = unsafe {
            pw_sys::pw_filter_add_listener(raw, hook, &*filter.events, rt.cast());
            pw_sys::pw_filter_connect(
                raw,
                pw_sys::pw_filter_flags_PW_FILTER_FLAG_RT_PROCESS
                    | pw_sys::pw_filter_flags_PW_FILTER_FLAG_INACTIVE,
                ptr::null_mut(),
                0,
            )
        };
        if res < 0 {
            return Err(IoError::Backend(format!(
                "PipeWire: the filter did not connect ({})",
                std::io::Error::from_raw_os_error(-res)
            )));
        }
        Ok(filter)
    }

    /// Its node's id once the server has made it, [`None`] before.
    pub fn node_id(&self) -> Option<u32> {
        // SAFETY: the live filter.
        let id = unsafe { pw_sys::pw_filter_get_node_id(self.raw) };
        (id != spa_sys::SPA_ID_INVALID).then_some(id)
    }

    /// Paused or streaming (ready), connecting (not yet), or the server's error.
    pub fn state(&self) -> Result<bool, String> {
        let mut err: *const std::os::raw::c_char = ptr::null();
        // SAFETY: the live filter and a valid out pointer.
        let state = unsafe { pw_sys::pw_filter_get_state(self.raw, &mut err) };
        if state == pw_sys::pw_filter_state_PW_FILTER_STATE_ERROR {
            let msg = if err.is_null() {
                "error".to_string()
            } else {
                // SAFETY: PipeWire's NUL-terminated message, valid until the next state change.
                unsafe { std::ffi::CStr::from_ptr(err) }
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(msg);
        }
        Ok(state >= pw_sys::pw_filter_state_PW_FILTER_STATE_PAUSED)
    }

    pub fn set_active(&self, active: bool) {
        // SAFETY: the live filter.
        unsafe { pw_sys::pw_filter_set_active(self.raw, active) };
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        // SAFETY: destroying disconnects the node and takes it off the data loop (blocking), so
        // `process` is not running and will not run; `rt` is then ours alone.
        unsafe {
            pw_sys::pw_filter_destroy(self.raw);
            drop(Box::from_raw(self.rt));
            drop(Box::from_raw(self.hook));
        }
    }
}

/// One graph cycle. Real-time: no allocation, lock or blocking call.
unsafe extern "C" fn on_process(data: *mut c_void, position: *mut spa_sys::spa_io_position) {
    // SAFETY: `data` is the filter's `Rt`, reached only here while the filter lives; `position` is
    // PipeWire's for this cycle.
    let (rt, clock) = unsafe {
        let Some(pos) = position.as_ref() else {
            return;
        };
        (&mut *(data as *mut Rt), &pos.clock)
    };
    let frames = (clock.duration as usize).min(MAX_QUANTUM);
    let mut outs_raw: [*mut f32; MAX_CHANNELS] = [ptr::null_mut(); MAX_CHANNELS];
    for (i, port) in rt.outputs.iter().enumerate() {
        // SAFETY: our port, this cycle's buffer of `frames` samples or none.
        let p = unsafe { pw_sys::pw_filter_get_dsp_buffer(*port, frames as u32) } as *mut f32;
        outs_raw[i] = if p.is_null() {
            rt.trash[i].as_mut_ptr()
        } else {
            p
        };
    }
    let silence = |outs: &[*mut f32]| {
        for p in outs {
            // SAFETY: each a distinct buffer of at least `frames` samples.
            unsafe { std::slice::from_raw_parts_mut(*p, frames) }.fill(0.0);
        }
    };
    let n_out = rt.outputs.len();
    if !rt.shared.running.load(Ordering::Acquire) {
        silence(&outs_raw[..n_out]);
        return;
    }
    if clock.rate.denom != rt.rate {
        rt.shared
            .wrong_rate
            .store(clock.rate.denom, Ordering::Release);
        silence(&outs_raw[..n_out]);
        return;
    }
    rt.shared.wrong_rate.store(0, Ordering::Relaxed);
    rt.shared.quantum.store(frames as u32, Ordering::Relaxed);
    let mut ins_raw: [*const f32; MAX_CHANNELS] = [ptr::null(); MAX_CHANNELS];
    for (i, port) in rt.inputs.iter().enumerate() {
        // SAFETY: our port, this cycle's buffer or none.
        let p = unsafe { pw_sys::pw_filter_get_dsp_buffer(*port, frames as u32) } as *const f32;
        ins_raw[i] = if p.is_null() { rt.zeros.as_ptr() } else { p };
    }
    let mut xrun = clock.xrun != rt.last_xrun && rt.last_xrun != 0;
    rt.last_xrun = clock.xrun;
    let start_ns = host_ns();
    let n_in = rt.inputs.len();
    #[cfg(feature = "rtsan")]
    rtsan_standalone::realtime_enter();
    let mut done = 0;
    while done < frames {
        let len = (frames - done).min(rt.block);
        // SAFETY: every pointer is a buffer of at least `frames` samples, the outputs distinct.
        let ins: [&[f32]; MAX_CHANNELS] = std::array::from_fn(|i| {
            if i < n_in {
                unsafe { std::slice::from_raw_parts(ins_raw[i].add(done), len) }
            } else {
                &[][..]
            }
        });
        let mut outs: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|i| {
            if i < n_out {
                unsafe { std::slice::from_raw_parts_mut(outs_raw[i].add(done), len) }
            } else {
                &mut [][..]
            }
        });
        let offset_ns = done as u64 * 1_000_000_000 / u64::from(rt.rate);
        let mut ctx = ProcessContext::new(
            &ins[..n_in],
            &mut outs[..n_out],
            len,
            rt.sample_time,
            start_ns + offset_ns,
            std::mem::take(&mut xrun),
        );
        rt.callback.process(&mut ctx);
        rt.sample_time += len as u64;
        done += len;
    }
    #[cfg(feature = "rtsan")]
    rtsan_standalone::realtime_exit();
    rt.shared.cycles.fetch_add(1, Ordering::Relaxed);
}
