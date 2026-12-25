//! What was copied last, for programs to paste: Wayland's `wl_data_device`.
//!
//! A program that copies something says only of which kinds it can give it,
//! and is asked for it when somebody pastes. The desktop asks for the text at
//! once and keeps it, so that it's still there when the program has ended.
//!
//! Pulling things from one window to another isn't there yet.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use super::requests::{Client, Fault, Object, fault};
use super::{ClientId, Desktop};
use crate::protocol::*;
use crate::sys;
use crate::wire::{Arguments, Reader};

/// The longest text that's kept.
const MOST: usize = 16 << 20;
/// The most kinds that a program may name.
const MOST_KINDS: usize = 64;
/// What password managers put with a password: it isn't to be kept.
const SECRET: &str = "x-kde-passwordManagerHint";

pub(super) struct Copied {
    /// Who has it: a program, and its number for it. None once that's gone,
    /// or if it was copied on the desktop itself.
    source: Cell<Option<(ClientId, u32)>>,
    kinds: Vec<String>,
    /// The text, which may still be on its way, if it's kept.
    text: Option<Arc<OnceLock<Vec<u8>>>>,
}

impl Copied {
    fn kinds(&self) -> Vec<&str> {
        match self.source.get() {
            Some(_) => self.kinds.iter().map(String::as_str).collect(),
            None if self.text.is_some() => data_offer::TEXTS.to_vec(),
            None => Vec::new(),
        }
    }
}

/// Do something that may have to wait for a program, beside everything else.
/// False if too much of that is going on.
fn aside(what: impl FnOnce() + Send + 'static) -> bool {
    static RUNNING: AtomicUsize = AtomicUsize::new(0);
    const MOST: usize = 16;
    let enough = RUNNING.fetch_add(1, Ordering::Relaxed) >= MOST;
    let done = || {
        RUNNING.fetch_sub(1, Ordering::Relaxed);
    };
    let started = !enough && std::thread::Builder::new().spawn(move || {
        what();
        done();
    }).is_ok();
    if !started {
        done();
    }
    started
}

impl Desktop {
    /// Something else is there to be pasted.
    fn set_copied(&mut self, copied: Option<Copied>) {
        let source = copied.as_ref().and_then(|copied| copied.source.get());
        let before = std::mem::replace(&mut self.copied, copied.map(Rc::new));
        if let Some((who, id)) = before.and_then(|before| before.source.take())
            && source != Some((who, id))
        {
            self.say(who, id, data_source::CANCELLED, Arguments::new());
        }
        if let Some((who, _)) = self.focus {
            self.offer(who);
        }
    }

    /// Copy `text`, which is on the desktop itself.
    pub(super) fn copy_text(&mut self, text: String) {
        let text = Some(Arc::new(OnceLock::from(text.into_bytes())));
        self.set_copied(Some(Copied { source: Cell::new(None), kinds: Vec::new(), text }));
    }

    /// The text that was copied last, if it's here.
    pub(super) fn copied_text(&self) -> Option<String> {
        let text = self.copied.as_ref()?.text.as_ref()?.get()?;
        Some(String::from_utf8_lossy(text).into_owned())
    }

    /// Tell a program, which has the keys, what there is to paste.
    pub(super) fn offer(&mut self, who: ClientId) {
        let Some(client) = self.clients.get_mut(&who) else { return };
        for device in client.data_devices() {
            let Some(copied) = self.copied.as_ref().filter(|copied| !copied.kinds().is_empty()) else {
                client.wire.say(device, data_device::SELECTION, Arguments::new().number(0));
                continue;
            };
            let Some(offer) = client.add_own(Object::DataOffer(copied.clone()), device) else { return };
            client.wire.say(device, data_device::DATA_OFFER, Arguments::new().number(offer));
            for kind in copied.kinds() {
                client.wire.say(offer, data_offer::OFFER, Arguments::new().text(kind));
            }
            client.wire.say(device, data_device::SELECTION, Arguments::new().number(offer));
        }
    }

    /// The program that has what was copied can't give it any more.
    pub(super) fn source_gone(&mut self, who: ClientId, id: Option<u32>) {
        let Some(copied) = &self.copied else { return };
        if copied.source.get().is_none_or(|(of, source)| of != who || id.is_some_and(|id| id != source)) {
            return;
        }
        copied.source.set(None);
        if let Some((front, _)) = self.focus {
            self.offer(front);
        }
    }

    pub(super) fn on_data_manager(&mut self, who: ClientId, version: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let new = arguments.number()?;
        let client = self.clients.get_mut(&who)?;
        Some(match code {
            data_device_manager::CREATE_DATA_SOURCE => client.add(new, Object::DataSource(Rc::default()), version),
            data_device_manager::GET_DATA_DEVICE => client.add(new, Object::DataDevice, version).map(|()| {
                if self.focus.is_some_and(|(front, _)| front == who) {
                    self.offer(who);
                }
            }),
            _ => return None,
        })
    }

    pub(super) fn on_data_source(&mut self, who: ClientId, id: u32, kinds: &RefCell<Vec<String>>, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        match code {
            data_source::OFFER => {
                let (kind, mut kinds) = (arguments.text()?, kinds.borrow_mut());
                if kinds.len() < MOST_KINDS && kind.len() < 256 {
                    kinds.push(kind);
                }
            }
            data_source::DESTROY => {
                self.clients.get_mut(&who)?.remove(id);
                self.source_gone(who, Some(id));
            }
            data_source::SET_ACTIONS => {}
            _ => return None,
        }
        Some(Ok(()))
    }

    pub(super) fn on_data_device(&mut self, who: ClientId, id: u32, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        if code == data_device::RELEASE {
            client.remove(id);
            return Some(Ok(()));
        }
        if code != data_device::START_DRAG && code != data_device::SET_SELECTION {
            return None;
        }
        let source = arguments.number()?;
        let kinds = match client.object(source) {
            Some(Object::DataSource(kinds)) => Some(kinds.borrow().clone()),
            _ if source == 0 => None,
            _ => return Some(fault(DISPLAY, display::INVALID_OBJECT, "that's nothing to paste from")),
        };
        // Only who has the keys can have been told to copy.
        let in_front = self.focus.is_some_and(|(front, _)| front == who);
        match kinds {
            Some(kinds) if code == data_device::SET_SELECTION && in_front => {
                let text = self.ask_for_text(who, source, &kinds);
                self.set_copied(Some(Copied { source: Cell::new(Some((who, source))), kinds, text }));
            }
            Some(_) => self.say(who, source, data_source::CANCELLED, Arguments::new()),
            None if code == data_device::SET_SELECTION && in_front => self.set_copied(None),
            None => {}
        }
        Some(Ok(()))
    }

    /// Get the text of what was just copied, if it's text.
    fn ask_for_text(&mut self, who: ClientId, source: u32, kinds: &[String]) -> Option<Arc<OnceLock<Vec<u8>>>> {
        if kinds.iter().any(|kind| kind == SECRET) {
            return None;
        }
        let kind = data_offer::TEXTS.into_iter().find(|text| kinds.iter().any(|kind| kind == text))?;
        let (from, to) = io::pipe().ok()?;
        let text = Arc::new(OnceLock::new());
        let place = text.clone();
        let started = aside(move || {
            let bytes = sys::take(&mut File::from(OwnedFd::from(from)), MOST).unwrap_or_default();
            let _ = place.set(bytes);
        });
        if !started {
            return None;
        }
        self.say(who, source, data_source::SEND, Arguments::new().text(kind).file(to.into()));
        Some(text)
    }

    pub(super) fn on_data_offer(&mut self, who: ClientId, id: u32, copied: &Copied, code: u16, arguments: &mut Reader) -> Option<Result<(), Fault>> {
        let client = self.clients.get_mut(&who)?;
        match code {
            data_offer::ACCEPT | data_offer::FINISH | data_offer::SET_ACTIONS => {}
            data_offer::RECEIVE => {
                let kind = arguments.text()?;
                let Some(to) = client.wire.file() else {
                    return Some(fault(DISPLAY, display::INVALID_METHOD, "no file came with it"));
                };
                match (copied.source.get(), &copied.text) {
                    (Some((source, id)), _) => self.say(source, id, data_source::SEND, Arguments::new().text(&kind).file(to)),
                    (None, Some(text)) if data_offer::TEXTS.contains(&kind.as_str()) => {
                        let text = text.clone();
                        aside(move || drop(sys::give(&mut File::from(to), text.wait())));
                    }
                    // (Closed, it's nothing.)
                    _ => {}
                }
            }
            data_offer::DESTROY => client.remove(id),
            _ => return None,
        }
        Some(Ok(()))
    }
}

impl Client {
    fn data_devices(&self) -> Vec<u32> {
        self.all(|object| matches!(object, Object::DataDevice))
    }
}
