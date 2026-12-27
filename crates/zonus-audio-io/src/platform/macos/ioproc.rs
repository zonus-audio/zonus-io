//! The real-time path: one HAL IOProc per stream.
//!
//! Everything here runs on the device's IO thread and follows `zonus-io-api`'s real-time
//! contract: no allocation, no lock, no blocking, no logging. State the control side needs to see
//! goes through atomics in [`IoShared`]; everything else is owned by [`IoState`], which only the
//! IOProc touches while the device runs it. The control side changes it only while the IOProc is
//! stopped (`AudioDeviceStop` returns after the last call has finished).

use std::ffi::c_void;
use std::ptr::{NonNull, addr_of};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use objc2_core_audio::{AudioConvertHostTimeToNanos, AudioObjectID};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp, AudioTimeStampFlags};
use zonus_io_api::{ActiveConfig, AudioCallback, ProcessContext};

use super::workgroup::{JoinToken, Workgroup};
use crate::interleaved::ChannelMap;

/// The most channels a stream may open on one side. The IOProc builds its slice tables on the
/// stack, so the bound is fixed; 256 is eight 32-channel interfaces.
pub(crate) const MAX_CHANNELS: usize = 256;
/// The most device streams (interleaved buffers) one side of a device may have.
pub(crate) const MAX_BUFFERS: usize = 128;

/// `i32` sentinel: the IOProc has not tried to join the workgroup yet.
pub(crate) const NOT_TRIED: i32 = i32::MIN;
/// `i32` sentinel: the device has no workgroup.
pub(crate) const NO_WORKGROUP: i32 = i32::MIN + 1;

/// What the control side reads from, and signals to, the IOProc.
pub(crate) struct IoShared {
    /// Set by the overload listener; the next block reports an xrun.
    pub overload: AtomicBool,
    /// What `os_workgroup_join` returned on the IO thread, or a sentinel.
    pub join_status: AtomicI32,
    /// Blocks handed to the callback.
    pub blocks: AtomicU64,
}

impl IoShared {
    pub fn new() -> Self {
        Self {
            overload: AtomicBool::new(false),
            join_status: AtomicI32::new(NOT_TRIED),
            blocks: AtomicU64::new(0),
        }
    }
}

pub(crate) struct IoState {
    callback: Box<dyn AudioCallback>,
    inputs: ChannelMap,
    outputs: ChannelMap,
    in_scratch: Vec<Vec<f32>>,
    out_scratch: Vec<Vec<f32>>,
    max_frames: usize,
    rate: f64,
    sample_time: u64,
    /// The device sample time the next cycle should start at; a jump is an xrun.
    next_device_time: Option<f64>,
    workgroup: Workgroup,
    token: JoinToken,
    shared: Arc<IoShared>,
}

impl IoState {
    pub fn new(
        callback: Box<dyn AudioCallback>,
        inputs: ChannelMap,
        outputs: ChannelMap,
        workgroup: Workgroup,
        shared: Arc<IoShared>,
    ) -> Self {
        let in_scratch = vec![Vec::new(); inputs.slots().len()];
        let out_scratch = vec![Vec::new(); outputs.slots().len()];
        Self {
            callback,
            inputs,
            outputs,
            in_scratch,
            out_scratch,
            max_frames: 0,
            rate: 48_000.0,
            sample_time: 0,
            next_device_time: None,
            workgroup,
            token: JoinToken::new(),
            shared,
        }
    }

    /// Sizes the scratch buffers and prepares the callback. Only while the IOProc is stopped.
    pub fn prepare(&mut self, config: &ActiveConfig) {
        self.max_frames = config.max_frames as usize;
        self.rate = f64::from(config.sample_rate.max(1));
        for buf in self
            .in_scratch
            .iter_mut()
            .chain(self.out_scratch.iter_mut())
        {
            buf.clear();
            buf.resize(self.max_frames, 0.0);
        }
        // A restart is not a dropout: the device clock may have moved on while we were stopped.
        self.next_device_time = None;
        self.callback.prepare(config);
    }

    fn join_workgroup(&mut self) {
        if self.shared.join_status.load(Ordering::Relaxed) != NOT_TRIED {
            return;
        }
        let status = match self.workgroup.join(&mut self.token) {
            None => NO_WORKGROUP,
            Some(s) => s,
        };
        self.shared.join_status.store(status, Ordering::Relaxed);
    }

    /// One HAL cycle. `frames` is what the device delivered; a cycle longer than the prepared
    /// size (a device that changed its buffer size before we heard of it) runs as several blocks.
    fn run(
        &mut self,
        now: &AudioTimeStamp,
        device_time: &AudioTimeStamp,
        input: &[&[f32]],
        output: &mut [&mut [f32]],
        frames: usize,
    ) {
        self.join_workgroup();
        let mut xrun = self.shared.overload.swap(false, Ordering::Relaxed);
        if device_time
            .mFlags
            .contains(AudioTimeStampFlags::SampleTimeValid)
        {
            if let Some(expected) = self.next_device_time {
                xrun |= (device_time.mSampleTime - expected).abs() >= 1.0;
            }
            self.next_device_time = Some(device_time.mSampleTime + frames as f64);
        }
        let host_ns = if now.mFlags.contains(AudioTimeStampFlags::HostTimeValid) {
            unsafe { AudioConvertHostTimeToNanos(now.mHostTime) }
        } else {
            0
        };
        let ns_per_frame = 1.0e9 / self.rate;
        for buf in output.iter_mut() {
            buf.fill(0.0);
        }
        let step = self.max_frames.max(1);
        let mut done = 0;
        let (n_in, n_out) = (self.in_scratch.len(), self.out_scratch.len());
        while done < frames {
            let n = (frames - done).min(step);
            let mut ins: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (slot, buf) in ins.iter_mut().zip(self.in_scratch.iter_mut()) {
                *slot = &mut buf[..n];
            }
            self.inputs.gather(input, done, &mut ins[..n_in]);
            let ins: [&[f32]; MAX_CHANNELS] = ins.map(|s| -> &[f32] { s });
            let mut outs: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (slot, buf) in outs.iter_mut().zip(self.out_scratch.iter_mut()) {
                *slot = &mut buf[..n];
            }
            let host = host_ns + (done as f64 * ns_per_frame) as u64;
            let mut ctx = ProcessContext::new(
                &ins[..n_in],
                &mut outs[..n_out],
                n,
                self.sample_time,
                host,
                xrun,
            );
            self.callback.process(&mut ctx);
            let outs: [&[f32]; MAX_CHANNELS] =
                std::array::from_fn(|i| self.out_scratch.get(i).map_or(&[][..], |b| &b[..n]));
            self.outputs.scatter(&outs[..n_out], output, done);
            self.sample_time += n as u64;
            self.shared.blocks.fetch_add(1, Ordering::Relaxed);
            xrun = false;
            done += n;
        }
    }
}

/// The buffers of one side of a HAL cycle, as plain slices, on the stack.
///
/// # Safety
/// `list` must be the `AudioBufferList` the HAL passed to this IOProc call.
unsafe fn buffers(list: NonNull<AudioBufferList>, out: &mut [&mut [f32]; MAX_BUFFERS]) -> usize {
    let list = list.as_ptr();
    let count = unsafe { (*list).mNumberBuffers } as usize;
    let first = unsafe { addr_of!((*list).mBuffers) }.cast::<AudioBuffer>();
    let count = count.min(MAX_BUFFERS);
    for (i, slot) in out.iter_mut().enumerate().take(count) {
        let buffer = unsafe { &*first.add(i) };
        let samples = buffer.mDataByteSize as usize / std::mem::size_of::<f32>();
        *slot = match NonNull::new(buffer.mData.cast::<f32>()) {
            // SAFETY: the HAL's buffer holds mDataByteSize bytes of Float32 (checked at open).
            Some(data) => unsafe { std::slice::from_raw_parts_mut(data.as_ptr(), samples) },
            None => &mut [][..],
        };
    }
    count
}

/// Frames in a cycle, from the first buffer that carries any channel.
unsafe fn frames_of(list: NonNull<AudioBufferList>) -> Option<usize> {
    let list = list.as_ptr();
    let count = unsafe { (*list).mNumberBuffers } as usize;
    let first = unsafe { addr_of!((*list).mBuffers) }.cast::<AudioBuffer>();
    (0..count.min(MAX_BUFFERS)).find_map(|i| {
        let b = unsafe { &*first.add(i) };
        (b.mNumberChannels > 0 && !b.mData.is_null()).then(|| {
            b.mDataByteSize as usize / (b.mNumberChannels as usize * std::mem::size_of::<f32>())
        })
    })
}

/// The `AudioDeviceIOProc` every Zonus stream registers; `client` is its `IoState`.
pub(crate) unsafe extern "C-unwind" fn io_proc(
    _device: AudioObjectID,
    now: NonNull<AudioTimeStamp>,
    input_data: NonNull<AudioBufferList>,
    input_time: NonNull<AudioTimeStamp>,
    output_data: NonNull<AudioBufferList>,
    output_time: NonNull<AudioTimeStamp>,
    client: *mut c_void,
) -> i32 {
    #[cfg(feature = "rtsan")]
    rtsan_standalone::realtime_enter();
    // SAFETY: `client` is the stream's boxed IoState, which outlives the IOProc and is touched by
    // nobody else while the IOProc runs.
    let state = unsafe { &mut *client.cast::<IoState>() };
    let mut ins: [&mut [f32]; MAX_BUFFERS] = std::array::from_fn(|_| &mut [][..]);
    let mut outs: [&mut [f32]; MAX_BUFFERS] = std::array::from_fn(|_| &mut [][..]);
    let (n_in, n_out, frames) = unsafe {
        let n_in = buffers(input_data, &mut ins);
        let n_out = buffers(output_data, &mut outs);
        let frames = frames_of(output_data).or_else(|| frames_of(input_data));
        (n_in, n_out, frames)
    };
    if let Some(frames) = frames {
        // The output side's timestamp is the stream's clock when there is one.
        let device_time = unsafe {
            if n_out > 0 {
                output_time.as_ref()
            } else {
                input_time.as_ref()
            }
        };
        let ins: [&[f32]; MAX_BUFFERS] = ins.map(|s| -> &[f32] { s });
        state.run(
            unsafe { now.as_ref() },
            device_time,
            &ins[..n_in],
            &mut outs[..n_out],
            frames,
        );
    }
    #[cfg(feature = "rtsan")]
    rtsan_standalone::realtime_exit();
    0
}
