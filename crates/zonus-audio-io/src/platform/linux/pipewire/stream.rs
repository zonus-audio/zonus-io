//! A PipeWire stream's handle: what the app holds. The filter itself lives on the control thread;
//! the handle asks it to start, stop and close, and waits for the answer.

use std::sync::{Arc, Mutex};

use zonus_io_api::{ActiveConfig, AudioStream, IoError, IoResult};

use super::thread::{Cmd, Opened};
use super::{Mailbox, ask};

/// An open PipeWire stream. Dropping it closes it: the node goes, and the callback with it.
pub struct PipeWireStream {
    key: u64,
    config: Arc<Mutex<ActiveConfig>>,
    mailbox: Mailbox,
}

impl PipeWireStream {
    pub(crate) fn new(opened: Opened, mailbox: Mailbox) -> Self {
        Self {
            key: opened.key,
            config: opened.config,
            mailbox,
        }
    }
}

impl AudioStream for PipeWireStream {
    fn config(&self) -> ActiveConfig {
        self.config.lock().unwrap().clone()
    }

    fn start(&mut self) -> IoResult<()> {
        let key = self.key;
        ask(&self.mailbox, |reply| Cmd::Start { key, reply })
            .ok_or_else(|| IoError::Backend("PipeWire: no answer from the control thread".into()))?
    }

    fn stop(&mut self) {
        let key = self.key;
        ask(&self.mailbox, |reply| Cmd::Stop { key, reply });
    }
}

impl Drop for PipeWireStream {
    fn drop(&mut self) {
        let key = self.key;
        ask(&self.mailbox, |reply| Cmd::Close { key, reply });
    }
}
