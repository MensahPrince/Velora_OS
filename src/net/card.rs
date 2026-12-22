// The network card, whichever kind the machine has: a virtual machine's
// virtio-net, or one of Intel's (which virtual machines imitate too). The
// rest of the network code only sees this.

use super::e1000::{self, E1000};
use super::virtio_net::{self, VirtioNet};
use crate::pci;
use alloc::vec::Vec;

pub enum Card {
    Virtio(VirtioNet),
    Intel(E1000),
}

/// `$body` with `$card` as whichever it is.
macro_rules! either {
    ($self:expr, $card:ident => $body:expr) => {
        match $self {
            Card::Virtio($card) => $body,
            Card::Intel($card) => $body,
        }
    };
}

impl Card {
    /// The first card there's a driver for, started.
    pub fn probe(devices: &[pci::Device]) -> Option<Card> {
        VirtioNet::probe(devices).map(Card::Virtio).or_else(|| E1000::probe(devices).map(Card::Intel))
    }

    pub fn name(&self) -> &'static str {
        match self {
            Card::Virtio(_) => "virtio-net",
            Card::Intel(card) => card.model,
        }
    }

    pub fn mac(&self) -> [u8; 6] {
        either!(self, card => card.mac)
    }
    pub fn irq_line(&self) -> u8 {
        either!(self, card => card.irq_line())
    }
    pub fn link_up(&self) -> bool {
        either!(self, card => card.link_up())
    }
    pub fn send(&mut self, frame: &[u8]) -> bool {
        either!(self, card => card.send(frame))
    }
    pub fn receive(&mut self) -> Vec<Vec<u8>> {
        either!(self, card => card.receive())
    }
}

/// From the interrupt handler for line `irq`: whether it was the card's.
pub fn interrupt(irq: u8) -> bool {
    virtio_net::interrupt(irq) || e1000::interrupt(irq)
}
