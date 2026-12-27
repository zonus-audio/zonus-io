//! The fake MIDI backend: injected input, recorded output, hot-plug, a settable clock.

use std::sync::{Arc, Mutex};

use crate::midi::*;
use crate::{IoError, IoResult};

type SharedInputHandler = Arc<Mutex<Box<dyn MidiInputHandler>>>;

#[derive(Default)]
struct MidiInner {
    ports: Vec<(MidiPortInfo, bool)>,
    inputs: Vec<(MidiPortId, SharedInputHandler)>,
    sent: Vec<(MidiPortId, u64, Vec<u8>)>,
    now_ns: u64,
    handler: Option<Arc<MidiEventHandler>>,
}

/// A MIDI backend driven by hand: [`inject`](Self::inject) input, read [`sent`](Self::sent) output,
/// [`plug`](Self::plug)/[`unplug`](Self::unplug) ports, and set the clock.
#[derive(Clone, Default)]
pub struct FakeMidiBackend {
    inner: Arc<Mutex<MidiInner>>,
}

impl FakeMidiBackend {
    pub fn new(ports: Vec<MidiPortInfo>) -> Self {
        let inner = MidiInner {
            ports: ports.into_iter().map(|p| (p, true)).collect(),
            ..Default::default()
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    pub fn port(id: &str, direction: MidiDirection) -> MidiPortInfo {
        MidiPortInfo {
            id: MidiPortId(id.into()),
            name: id.into(),
            direction,
            is_virtual: false,
        }
    }

    pub fn set_now(&self, ns: u64) {
        self.inner.lock().unwrap().now_ns = ns;
    }

    /// Delivers `bytes` to every open input on `port`, stamped `host_time_ns`.
    pub fn inject(&self, port: &MidiPortId, host_time_ns: u64, bytes: &[u8]) {
        let targets: Vec<_> = self
            .inner
            .lock()
            .unwrap()
            .inputs
            .iter()
            .filter(|(p, _)| p == port)
            .map(|(_, h)| h.clone())
            .collect();
        for h in targets {
            h.lock().unwrap().receive(MidiEvent {
                host_time_ns,
                bytes,
            });
        }
    }

    /// Everything sent so far, in order: (port, time, bytes).
    pub fn sent(&self) -> Vec<(MidiPortId, u64, Vec<u8>)> {
        self.inner.lock().unwrap().sent.clone()
    }

    pub fn unplug(&self, port: &MidiPortId) {
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            inner
                .ports
                .iter_mut()
                .filter(|(p, _)| &p.id == port)
                .for_each(|(_, present)| *present = false);
            inner.inputs.retain(|(p, _)| p != port);
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(MidiDeviceEvent::Removed(port.clone()));
            h(MidiDeviceEvent::ListChanged);
        }
    }

    pub fn plug(&self, info: MidiPortInfo) {
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            match inner.ports.iter_mut().find(|(p, _)| p.id == info.id) {
                Some(slot) => *slot = (info, true),
                None => inner.ports.push((info, true)),
            }
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(MidiDeviceEvent::ListChanged);
        }
    }

    fn present(&self, port: &MidiPortId, direction: MidiDirection) -> IoResult<MidiPortInfo> {
        self.inner
            .lock()
            .unwrap()
            .ports
            .iter()
            .find(|(p, present)| &p.id == port && *present && p.direction == direction)
            .map(|(p, _)| p.clone())
            .ok_or_else(|| IoError::NotFound(port.0.clone()))
    }
}

struct FakeMidiInput {
    info: MidiPortInfo,
}

impl MidiInput for FakeMidiInput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }
}

struct FakeMidiOutput {
    info: MidiPortInfo,
    backend: FakeMidiBackend,
}

impl Drop for FakeMidiOutput {
    /// A virtual port exists only while it is open.
    fn drop(&mut self) {
        if !self.info.is_virtual {
            return;
        }
        let handler = {
            let mut inner = self.backend.inner.lock().unwrap();
            inner.ports.retain(|(p, _)| p.id != self.info.id);
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(MidiDeviceEvent::ListChanged);
        }
    }
}

impl MidiOutput for FakeMidiOutput {
    fn port(&self) -> &MidiPortInfo {
        &self.info
    }

    fn send_at(&mut self, host_time_ns: u64, bytes: &[u8]) -> IoResult<()> {
        let mut inner = self.backend.inner.lock().unwrap();
        if !inner
            .ports
            .iter()
            .any(|(p, present)| p.id == self.info.id && *present)
        {
            return Err(IoError::NotFound(self.info.id.0.clone()));
        }
        inner
            .sent
            .push((self.info.id.clone(), host_time_ns, bytes.to_vec()));
        Ok(())
    }
}

impl MidiBackend for FakeMidiBackend {
    fn ports(&self) -> IoResult<Vec<MidiPortInfo>> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .ports
            .iter()
            .filter(|(_, present)| *present)
            .map(|(p, _)| p.clone())
            .collect())
    }

    fn open_input(
        &self,
        port: &MidiPortId,
        handler: Box<dyn MidiInputHandler>,
    ) -> IoResult<Box<dyn MidiInput>> {
        let info = self.present(port, MidiDirection::Input)?;
        self.inner
            .lock()
            .unwrap()
            .inputs
            .push((port.clone(), Arc::new(Mutex::new(handler))));
        Ok(Box::new(FakeMidiInput { info }))
    }

    fn open_output(&self, port: &MidiPortId) -> IoResult<Box<dyn MidiOutput>> {
        let info = self.present(port, MidiDirection::Output)?;
        Ok(Box::new(FakeMidiOutput {
            info,
            backend: self.clone(),
        }))
    }

    fn create_virtual_output(&self, name: &str) -> IoResult<Box<dyn MidiOutput>> {
        let info = MidiPortInfo {
            id: MidiPortId(format!("virtual:{name}")),
            name: name.into(),
            direction: MidiDirection::Output,
            is_virtual: true,
        };
        let handler = {
            let mut inner = self.inner.lock().unwrap();
            if inner.ports.iter().any(|(p, _)| p.id == info.id) {
                return Err(IoError::Busy(format!(
                    "virtual MIDI output {name:?} exists"
                )));
            }
            inner.ports.push((info.clone(), true));
            inner.handler.clone()
        };
        if let Some(h) = handler {
            h(MidiDeviceEvent::ListChanged);
        }
        Ok(Box::new(FakeMidiOutput {
            info,
            backend: self.clone(),
        }))
    }

    fn set_event_handler(&self, handler: MidiEventHandler) {
        self.inner.lock().unwrap().handler = Some(Arc::new(handler));
    }

    fn host_time_ns(&self) -> u64 {
        self.inner.lock().unwrap().now_ns
    }
}
