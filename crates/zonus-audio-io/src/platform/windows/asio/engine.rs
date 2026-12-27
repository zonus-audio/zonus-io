//! An open stream's real-time state, and the slots that let several ASIO streams run at once.
//!
//! ASIO's callbacks carry no context pointer: a driver calls plain functions that do not say which
//! device they are for. So there are [`SLOTS`] copies of the callbacks, one for each stream that
//! can be open, and a driver is given the copy of its stream's slot ([`Slot::callbacks`]). A copy
//! finds its stream's [`Engine`] in the same slot of [`ACTIVE`], without a lock.
//!
//! A process loads one instance of a driver in practice, so a device is open once at a time.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use zonus_io_api::{AudioCallback, DeviceInfo, IoError, IoResult, ProcessContext};

use super::super::realtime::host_ns;
use super::super::stream::MAX_CHANNELS;
use super::convert::Sample;
use super::sys::*;

/// The most streams open at once.
pub(super) const SLOTS: usize = 8;

/// The device each slot's stream has open. Never locked in a callback.
static OPEN: Mutex<[Option<DeviceInfo>; SLOTS]> = Mutex::new([const { None }; SLOTS]);

/// Each open stream's real-time state, for the callbacks of its slot.
static ACTIVE: [AtomicPtr<Engine>; SLOTS] = [const { AtomicPtr::new(std::ptr::null_mut()) }; SLOTS];

/// The callbacks of each slot.
static CALLBACKS: [fn() -> ASIOCallbacks; SLOTS] = [
    callbacks::<0>,
    callbacks::<1>,
    callbacks::<2>,
    callbacks::<3>,
    callbacks::<4>,
    callbacks::<5>,
    callbacks::<6>,
    callbacks::<7>,
];

pub(super) const RESET: u32 = 1;
pub(super) const LATENCY: u32 = 2;
pub(super) const RATE: u32 = 4;

/// The devices that are open, as they were opened. `devices()` reports them from here rather than
/// load their drivers a second time.
pub(super) fn open_devices() -> Vec<DeviceInfo> {
    let open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
    open.iter().flatten().cloned().collect()
}

/// A stream's claim on its slot and its device, released when the stream's thread ends.
#[derive(Debug)]
pub(super) struct Slot(usize);

impl Slot {
    /// The first free slot, for `info`. `Busy` where the device is open already or no slot is
    /// free.
    pub(super) fn claim(info: &DeviceInfo) -> IoResult<Slot> {
        let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
        if open.iter().flatten().any(|o| o.id == info.id) {
            return Err(IoError::Busy(format!("{} is already open", info.name)));
        }
        let free = open.iter().position(Option::is_none).ok_or_else(|| {
            IoError::Busy(format!(
                "{}: {SLOTS} ASIO devices are open, the most at once",
                info.name
            ))
        })?;
        open[free] = Some(info.clone());
        Ok(Slot(free))
    }

    /// The callbacks a driver calls for this slot's stream.
    pub(super) fn callbacks(&self) -> ASIOCallbacks {
        CALLBACKS[self.0]()
    }

    /// Points the slot's callbacks at `engine`, which must stay in place until [`Self::clear`].
    pub(super) fn set(&self, engine: &Engine) {
        ACTIVE[self.0].store(std::ptr::from_ref(engine).cast_mut(), Ordering::Release);
    }

    /// The slot's callbacks do nothing from here on.
    pub(super) fn clear(&self) {
        ACTIVE[self.0].store(std::ptr::null_mut(), Ordering::Release);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.clear();
        OPEN.lock().unwrap_or_else(|p| p.into_inner())[self.0] = None;
    }
}

fn callbacks<const N: usize>() -> ASIOCallbacks {
    ASIOCallbacks {
        bufferSwitch: Some(buffer_switch::<N>),
        sampleRateDidChange: Some(sample_rate_did_change::<N>),
        asioMessage: Some(asio_message::<N>),
        bufferSwitchTimeInfo: Some(buffer_switch_time_info::<N>),
    }
}

/// One stream channel's half-buffers, as the driver gave them.
pub(super) struct Port {
    pub(super) sample: Sample,
    pub(super) buffers: [*mut c_void; 2],
}

/// What the callback works with.
pub(super) struct Rt {
    pub(super) callback: Box<dyn AudioCallback>,
    pub(super) ins: Vec<Port>,
    pub(super) outs: Vec<Port>,
    pub(super) in_bufs: Vec<Vec<f32>>,
    pub(super) out_bufs: Vec<Vec<f32>>,
    pub(super) frames: usize,
    pub(super) sample_time: u64,
    pub(super) driver: *mut Iasio,
    pub(super) output_ready: bool,
}

impl Rt {
    /// One buffer switch: half `half` of every input to f32, the callback, the outputs back.
    fn cycle(&mut self, half: usize, xrun: bool) {
        let host = host_ns();
        let Rt {
            callback,
            ins,
            outs,
            in_bufs,
            out_bufs,
            frames,
            sample_time,
            ..
        } = self;
        let frames = *frames;
        for (p, b) in ins.iter().zip(in_bufs.iter_mut()) {
            // SAFETY: the driver's half-buffer holds `frames` samples of the channel's type.
            let bytes = unsafe {
                std::slice::from_raw_parts(p.buffers[half] as *const u8, frames * p.sample.bytes())
            };
            p.sample.read(bytes, &mut b[..frames]);
        }
        {
            let in_slices: [&[f32]; MAX_CHANNELS] =
                std::array::from_fn(|i| in_bufs.get(i).map_or(&[][..], |b| &b[..frames]));
            let mut out_slices: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| &mut [][..]);
            for (slot, b) in out_slices.iter_mut().zip(out_bufs.iter_mut()) {
                *slot = &mut b[..frames];
            }
            let mut ctx = ProcessContext::new(
                &in_slices[..ins.len()],
                &mut out_slices[..outs.len()],
                frames,
                *sample_time,
                host,
                xrun,
            );
            callback.process(&mut ctx);
        }
        for (p, b) in outs.iter().zip(out_bufs.iter()) {
            // SAFETY: as above, for the half the driver plays next.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    p.buffers[half] as *mut u8,
                    frames * p.sample.bytes(),
                )
            };
            p.sample.write(&b[..frames], bytes);
        }
        if self.output_ready {
            // SAFETY: the loaded driver, which takes outputReady from its callback.
            unsafe { ((*(*self.driver).vtbl).output_ready)(self.driver) };
        }
        self.sample_time += frames as u64;
    }
}

pub(super) struct Engine {
    /// Handed to the driver; at this address until the buffers are disposed.
    pub(super) callbacks: UnsafeCell<ASIOCallbacks>,
    pub(super) rt: UnsafeCell<Rt>,
    pub(super) running: AtomicBool,
    /// A callback is inside `rt`.
    pub(super) busy: AtomicBool,
    pub(super) xrun: AtomicBool,
    pub(super) flags: AtomicU32,
    /// The rate `sampleRateDidChange` gave, as f64 bits.
    pub(super) rate: AtomicU64,
}

// SAFETY: `rt` is used by one thread at a time, as the module says; the rest is atomic, and
// `callbacks` is only read.
unsafe impl Sync for Engine {}

/// The engine of the stream in slot `N`.
fn engine<const N: usize>() -> Option<&'static Engine> {
    let e = ACTIVE[N].load(Ordering::Acquire);
    // SAFETY: a slot points at its open stream's engine, which is cleared before it is freed.
    (!e.is_null()).then(|| unsafe { &*e })
}

unsafe extern "C" fn buffer_switch<const N: usize>(index: ASIOInt32, _direct: ASIOBool) {
    let Some(e) = engine::<N>() else { return };
    e.busy.store(true, Ordering::SeqCst);
    if e.running.load(Ordering::SeqCst) {
        let xrun = e.xrun.swap(false, Ordering::Relaxed);
        // SAFETY: running, so the stream's thread keeps off `rt` until `busy` is false.
        unsafe { (*e.rt.get()).cycle((index & 1) as usize, xrun) };
    }
    e.busy.store(false, Ordering::SeqCst);
}

unsafe extern "C" fn buffer_switch_time_info<const N: usize>(
    params: *mut ASIOTime,
    index: ASIOInt32,
    direct: ASIOBool,
) -> *mut ASIOTime {
    // SAFETY: the same call without the time information, which the host does not ask for.
    unsafe { buffer_switch::<N>(index, direct) };
    params
}

unsafe extern "C" fn sample_rate_did_change<const N: usize>(rate: ASIOSampleRate) {
    if let Some(e) = engine::<N>() {
        e.rate.store(rate.to_bits(), Ordering::Relaxed);
        e.flags.fetch_or(RATE, Ordering::AcqRel);
    }
}

unsafe extern "C" fn asio_message<const N: usize>(
    selector: ASIOInt32,
    value: ASIOInt32,
    _message: *mut c_void,
    _opt: *mut f64,
) -> ASIOInt32 {
    let flag = |f: u32| {
        if let Some(e) = engine::<N>() {
            e.flags.fetch_or(f, Ordering::AcqRel);
        }
        1
    };
    match selector {
        kAsioSelectorSupported => matches!(
            value,
            kAsioEngineVersion
                | kAsioResetRequest
                | kAsioResyncRequest
                | kAsioLatenciesChanged
                | kAsioOverload
        ) as ASIOInt32,
        kAsioEngineVersion => 2,
        kAsioResetRequest => flag(RESET),
        kAsioLatenciesChanged => flag(LATENCY),
        kAsioResyncRequest | kAsioOverload => {
            if let Some(e) = engine::<N>() {
                e.xrun.store(true, Ordering::Relaxed);
            }
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use zonus_io_api::{ActiveConfig, BackendKind, BufferSizes, DeviceId};

    use super::*;

    fn device(n: usize) -> DeviceInfo {
        DeviceInfo {
            id: DeviceId(format!("{{{n}}}")),
            name: format!("Device {n}"),
            backend: BackendKind::Asio,
            inputs: Vec::new(),
            outputs: Vec::new(),
            sample_rates: vec![48_000],
            default_sample_rate: 48_000,
            buffer_sizes: BufferSizes::List(vec![4]),
            default_buffer_frames: 4,
            is_default_input: false,
            is_default_output: false,
            supports_duplex: true,
        }
    }

    /// Plays its own value and counts its blocks.
    struct Plays(f32, Arc<AtomicU32>);

    impl AudioCallback for Plays {
        fn prepare(&mut self, _: &ActiveConfig) {}

        fn process(&mut self, ctx: &mut ProcessContext<'_>) {
            ctx.output(0).fill(self.0);
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// An engine with one float output of four frames, on `halves`.
    fn plays(value: f32, blocks: &Arc<AtomicU32>, halves: &mut [[f32; 4]; 2]) -> Box<Engine> {
        let [a, b] = halves;
        Box::new(Engine {
            callbacks: UnsafeCell::new(callbacks::<0>()),
            rt: UnsafeCell::new(Rt {
                callback: Box::new(Plays(value, blocks.clone())),
                ins: Vec::new(),
                outs: vec![Port {
                    sample: Sample::of(ASIOSTFloat32LSB).expect("a float sample"),
                    buffers: [a.as_mut_ptr().cast(), b.as_mut_ptr().cast()],
                }],
                in_bufs: Vec::new(),
                out_bufs: vec![vec![0.0; 4]],
                frames: 4,
                sample_time: 0,
                driver: std::ptr::null_mut(),
                output_ready: false,
            }),
            running: AtomicBool::new(true),
            busy: AtomicBool::new(false),
            xrun: AtomicBool::new(false),
            flags: AtomicU32::new(0),
            rate: AtomicU64::new(0),
        })
    }

    // One test, as the slots are the process's.
    #[test]
    fn each_open_device_has_callbacks_of_its_own() {
        let slots: Vec<Slot> = (0..SLOTS)
            .map(|n| Slot::claim(&device(n)).expect("a free slot"))
            .collect();
        assert_eq!(open_devices().len(), SLOTS);
        // A device opens once, and there is no slot past the last.
        for n in [1, SLOTS] {
            let r = Slot::claim(&device(n));
            assert!(matches!(r, Err(IoError::Busy(_))), "{n}: {r:?}");
        }

        let blocks: Vec<Arc<AtomicU32>> = (0..SLOTS).map(|_| Arc::default()).collect();
        let mut played = [[[0.0f32; 4]; 2]; SLOTS];
        let engines: Vec<Box<Engine>> = played
            .iter_mut()
            .enumerate()
            .map(|(n, halves)| plays(n as f32 + 1.0, &blocks[n], halves))
            .collect();
        for (slot, engine) in slots.iter().zip(&engines) {
            slot.set(engine);
        }

        // Each driver calls the functions it was given: slot `n` as many times as `n`, on half 1.
        for (n, slot) in slots.iter().enumerate() {
            let c = slot.callbacks();
            let (switch, message, rate) = (c.bufferSwitch, c.asioMessage, c.sampleRateDidChange);
            let null = std::ptr::null_mut();
            // SAFETY: the slot's engine is set, and its buffers are `played`.
            unsafe {
                for _ in 0..n {
                    switch.unwrap()(1, 0);
                }
                if n == 2 {
                    message.unwrap()(kAsioResetRequest, 0, null, std::ptr::null_mut());
                }
                if n == 3 {
                    rate.unwrap()(44_100.0);
                }
            }
        }
        for (n, engine) in engines.iter().enumerate() {
            assert_eq!(blocks[n].load(Ordering::Relaxed), n as u32, "slot {n}");
            let flags = match n {
                2 => RESET,
                3 => RATE,
                _ => 0,
            };
            assert_eq!(engine.flags.load(Ordering::Relaxed), flags, "slot {n}");
        }

        // A cleared slot's callbacks do nothing; the others go on.
        slots[1].clear();
        for slot in &slots[1..3] {
            let switch = slot.callbacks().bufferSwitch;
            // SAFETY: as above, or no engine at all.
            unsafe { switch.unwrap()(1, 0) };
        }
        assert_eq!(blocks[1].load(Ordering::Relaxed), 1);
        assert_eq!(blocks[2].load(Ordering::Relaxed), 3);

        // A closed device frees its slot for another, and can be opened again.
        let mut slots = slots;
        drop(slots.remove(4));
        let again = Slot::claim(&device(4)).expect("the freed slot");
        assert_eq!(again.0, 4);
        drop(again);
        drop(slots);
        assert!(open_devices().is_empty());
        drop(engines);
        for (n, [first, second]) in played.iter().enumerate() {
            assert_eq!(first, &[0.0; 4], "slot {n}");
            let expected = if n == 0 { 0.0 } else { n as f32 + 1.0 };
            assert_eq!(second, &[expected; 4], "slot {n}");
        }
    }
}
