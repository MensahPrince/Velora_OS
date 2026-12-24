// ============================================================
// net/pch.rs
// What the Ethernet port built into Intel's PC chipsets (the I219, on a
// "PCH") needs besides what net/e1000.rs does for all of Intel's cards.
//
// Its two halves are in different places: the MAC, in the chipset, which
// has the registers and rings, and the PHY, a chip of its own that drives
// the cable. The MAC is much like the older cards. The PHY has to be woken,
// as firmware and other systems leave it in a deep sleep ("ULP") when no
// cable is in; it's shared with the chipset's Management Engine, so there's
// a flag to take before touching it; and some of its settings depend on the
// speed of the link, so they're made each time that changes.
//
// Which registers and values, and the errata, are from Intel's datasheet
// and from reading Linux's driver (e1000e), as reference only.
//
// Not done: the settings for the PHY that a PC's maker can put in the
// flash. `Pch::start` says if there are any.
// ============================================================

use super::e1000::{pause, pause_micros, Registers};

const CTRL: u64 = 0x0000;
const STATUS: u64 = 0x0008;
const CTRL_EXT: u64 = 0x0018;
const MDIC: u64 = 0x0020;
const FEXTNVM4: u64 = 0x0024;
const FEXTNVM: u64 = 0x0028;
const FEXTNVM3: u64 = 0x003C;
const FEXTNVM7: u64 = 0x00E4;
const EXTCNF_CTRL: u64 = 0x0F00;
const EXTCNF_SIZE: u64 = 0x0F08;
const IOSFPC: u64 = 0x0F28;
const PBA: u64 = 0x1000;
const PBECCSTS: u64 = 0x100C;
const TIPG: u64 = 0x0410;
const KABGTXD: u64 = 0x3004;
const TXDCTL: [u64; 2] = [0x3828, 0x3928];
const TARC: [u64; 2] = [0x3840, 0x3940];
const RFCTL: u64 = 0x5008;
const WUC: u64 = 0x5800;
const H2ME: u64 = 0x5B50;
const FWSM: u64 = 0x5B54;

const CTRL_LANPHYPC_OVERRIDE: u32 = 1 << 16;
const CTRL_LANPHYPC_VALUE: u32 = 1 << 17;
const CTRL_MEHE: u32 = 1 << 19;
const CTRL_EXT_LPCD: u32 = 1 << 2;
const CTRL_EXT_FORCE_SMBUS: u32 = 1 << 11;
const CTRL_EXT_RO_DIS: u32 = 1 << 17;
const CTRL_EXT_PHYPDEN: u32 = 1 << 20;
const CTRL_EXT_DRV_LOAD: u32 = 1 << 28;
const STATUS_LAN_INIT_DONE: u32 = 1 << 9;
const STATUS_PHYRA: u32 = 1 << 10;
const FWSM_MAY_RESET_PHY: u32 = 1 << 6;
const FWSM_ULP_CFG_DONE: u32 = 1 << 10;
const FWSM_VALID: u32 = 1 << 15;
const H2ME_ULP: u32 = 1 << 11;
const H2ME_ENFORCE: u32 = 1 << 12;
const EXTCNF_SWFLAG: u32 = 1 << 5;
const EXTCNF_GATE_PHY_CFG: u32 = 1 << 7;
const MDIC_WRITE: u32 = 1 << 26;
const MDIC_READ: u32 = 1 << 27;
const MDIC_READY: u32 = 1 << 28;
const MDIC_ERROR: u32 = 1 << 30;

/// A register of the PHY's: its page and its number.
type PhyRegister = (u16, u16);
const MII_CONTROL: PhyRegister = (0, 0);
const MII_ID1: PhyRegister = (0, 2);
const MII_ID2: PhyRegister = (0, 3);
const MII_ADVERTISE: PhyRegister = (0, 4);
const MII_ADVERTISE_GIGABIT: PhyRegister = (0, 9);
const EMI_ADDRESS: PhyRegister = (0, 16);
const EMI_DATA: PhyRegister = (0, 17);
const PHY_CONFIG: PhyRegister = (0, 22);
const OEM_BITS: PhyRegister = (768, 25);
const PORT_GEN_CONFIG: PhyRegister = (769, 17);
const SMB_CTRL: PhyRegister = (769, 23);
const PM_CTRL: PhyRegister = (770, 17);
const LPI_CTRL: PhyRegister = (772, 20);
const PLL_CLOCK_GATE: PhyRegister = (772, 28);
const FIFO_GAP: PhyRegister = (776, 20);
const ULP_CONFIG1: PhyRegister = (779, 16);
/// Registers reached through `EMI_ADDRESS`.
const EMI_RX_CONFIG: u16 = 0xB20C;
const EMI_EEE_ADVERTISE: u16 = 0x8001;

/// The link, as STATUS has it: up, the speed in Mb/s, full duplex.
#[derive(Clone, Copy, PartialEq)]
pub struct Link {
    pub up: bool,
    pub speed: u32,
    pub full: bool,
}

impl Link {
    pub fn read(registers: Registers) -> Link {
        let status = registers.read(STATUS);
        let speed = [10, 100, 1000, 1000][(status >> 6 & 3) as usize];
        Link { up: status & 1 << 1 != 0, speed, full: status & 1 != 0 }
    }
}

#[derive(Clone, Copy)]
pub struct Pch(Registers);

impl Pch {
    pub fn new(registers: Registers) -> Pch {
        Pch(registers)
    }

    fn change(self, register: u64, clear: u32, set: u32) {
        self.0.write(register, self.0.read(register) & !clear | set);
    }

    /// Wait until `done`, at most `milliseconds`: whether it was.
    fn wait(self, milliseconds: u64, done: impl Fn(Registers) -> bool) -> bool {
        for _ in 0..milliseconds * 10 {
            if done(self.0) {
                return true;
            }
            pause_micros(100);
        }
        done(self.0)
    }

    // --------------------------------------------------------------
    // The PHY's registers.
    // --------------------------------------------------------------

    /// Take the flag the PHY is shared with, for `work`. `None` if the
    /// firmware won't let go of it, or if `work` gives that.
    fn with_phy<T>(self, work: impl FnOnce(Pch) -> Option<T>) -> Option<T> {
        self.wait(100, |r| r.read(EXTCNF_CTRL) & EXTCNF_SWFLAG == 0);
        self.change(EXTCNF_CTRL, 0, EXTCNF_SWFLAG);
        // It only sticks when nobody else has it.
        let taken = self.wait(1000, |r| r.read(EXTCNF_CTRL) & EXTCNF_SWFLAG != 0);
        let result = if taken { work(self) } else { None };
        self.change(EXTCNF_CTRL, EXTCNF_SWFLAG, 0);
        result
    }

    /// One turn on the wires to the PHY.
    fn mdio(self, command: u32, address: u32, number: u16) -> Option<u16> {
        self.0.write(MDIC, command | (number as u32) << 16 | address << 21);
        self.wait(100, |r| r.read(MDIC) & MDIC_READY != 0);
        let answer = self.0.read(MDIC);
        let right = answer & MDIC_READY != 0 && answer & MDIC_ERROR == 0 && answer >> 16 & 0x1F == number as u32;
        right.then_some(answer as u16)
    }

    /// Where a register answers, with its page chosen: pages from 768 on at
    /// address 1, and the others at 2. Below number 16 pages don't count.
    fn select(self, (page, number): PhyRegister) -> Option<u32> {
        if number > 15 {
            let page = if page == 768 { 0 } else { page };
            self.mdio(MDIC_WRITE | (page as u32) << 5, 1, 31)?;
        }
        Some(if page >= 768 { 1 } else { 2 })
    }

    fn phy_read(self, register: PhyRegister) -> Option<u16> {
        let address = self.select(register)?;
        self.mdio(MDIC_READ, address, register.1)
    }

    fn phy_write(self, register: PhyRegister, value: u16) -> Option<()> {
        let address = self.select(register)?;
        self.mdio(MDIC_WRITE | value as u32, address, register.1).map(|_| ())
    }

    fn phy_change(self, register: PhyRegister, clear: u16, set: u16) -> Option<()> {
        let value = self.phy_read(register)?;
        self.phy_write(register, value & !clear | set)
    }

    fn emi_write(self, address: u16, value: u16) -> Option<()> {
        self.phy_write(EMI_ADDRESS, address)?;
        self.phy_write(EMI_DATA, value)
    }

    /// Which PHY answers, if one does.
    fn phy_id(self) -> Option<u32> {
        let high = self.phy_read(MII_ID1).filter(|half| *half != 0xFFFF && *half != 0)?;
        let low = self.phy_read(MII_ID2).filter(|half| *half != 0xFFFF)?;
        Some((high as u32) << 16 | low as u32)
    }

    // --------------------------------------------------------------
    // Waking up.
    // --------------------------------------------------------------

    /// Turn the PHY's power off and on.
    fn power_cycle_phy(self) {
        self.change(FEXTNVM3, 3 << 26, 2 << 26); // 50 ms to configure itself
        self.change(CTRL, CTRL_LANPHYPC_VALUE, CTRL_LANPHYPC_OVERRIDE);
        self.0.read(STATUS); // (makes the write arrive)
        pause_micros(20);
        self.change(CTRL, CTRL_LANPHYPC_OVERRIDE, 0);
        self.wait(120, |r| r.read(CTRL_EXT) & CTRL_EXT_LPCD != 0);
        pause(30);
    }

    /// Get the PHY out of its deep sleep, and talking to the MAC over the
    /// fast wires rather than the slow ones (SMBus) it sleeps with. Before
    /// the reset. Which PHY it is, if it answers.
    pub fn wake(self) -> Option<u32> {
        let firmware = self.0.read(FWSM) & FWSM_VALID != 0;
        self.change(EXTCNF_CTRL, 0, EXTCNF_GATE_PHY_CFG);
        if firmware {
            // The Management Engine looks after that sleep: ask it.
            self.change(H2ME, H2ME_ULP, H2ME_ENFORCE);
            if !self.wait(2500, |r| r.read(FWSM) & FWSM_ULP_CFG_DONE == 0) {
                crate::serial_println!("[net]   the firmware doesn't say that the PHY is awake");
            }
            self.change(H2ME, H2ME_ENFORCE, 0);
        } else {
            self.with_phy(|pch| {
                pch.power_cycle_phy();
                if pch.phy_read(SMB_CTRL).is_none() {
                    pch.change(CTRL_EXT, 0, CTRL_EXT_FORCE_SMBUS);
                    pause(50);
                }
                let awake = pch.leave_smbus();
                pch.phy_change(PM_CTRL, 0, 1 << 14)?;
                // Every reason to go back to sleep, and then "do it".
                pch.phy_change(ULP_CONFIG1, 0x1D74, 0)?;
                pch.phy_change(ULP_CONFIG1, 0, 1)?;
                pch.change(FEXTNVM7, 1 << 5, 0);
                awake
            });
            pause(50);
        }
        self.with_phy(|pch| {
            if let Some(id) = pch.phy_id() {
                return Some(id);
            }
            // Over the slow wires, then.
            pch.change(CTRL_EXT, 0, CTRL_EXT_FORCE_SMBUS);
            pause(50);
            if pch.phy_id().is_none() && pch.may_reset_phy() {
                pch.power_cycle_phy();
            }
            if pch.phy_id().is_some() && !firmware {
                pch.leave_smbus();
            }
            pch.change(CTRL_EXT, CTRL_EXT_FORCE_SMBUS, 0);
            pch.phy_id()
        })
    }

    /// Both ends back to the fast wires: the PHY first, over the slow ones.
    fn leave_smbus(self) -> Option<()> {
        // (Its answer to this can be lost, as it changes over.)
        let asked = self.phy_read(SMB_CTRL).map(|value| self.phy_write(SMB_CTRL, value & !1));
        self.change(CTRL_EXT, CTRL_EXT_FORCE_SMBUS, 0);
        asked.map(|_| ())
    }

    /// Whether the Management Engine lets the PHY be reset.
    pub fn may_reset_phy(self) -> bool {
        self.wait(300, |r| r.read(FWSM) & FWSM_MAY_RESET_PHY != 0)
    }

    /// Reset the MAC, and the PHY with it if that's allowed.
    pub fn reset(self, mac: u32, phy: u32) {
        let both = self.may_reset_phy();
        // With the flag, which the reset gives back.
        self.wait(100, |r| r.read(EXTCNF_CTRL) & EXTCNF_SWFLAG == 0);
        self.change(EXTCNF_CTRL, 0, EXTCNF_SWFLAG);
        self.wait(1000, |r| r.read(EXTCNF_CTRL) & EXTCNF_SWFLAG != 0);
        self.change(CTRL, 0, if both { mac | phy } else { mac });
        // No register may be read for a moment: that would hang it.
        pause(20);
        self.change(EXTCNF_CTRL, EXTCNF_SWFLAG, 0);
        if both {
            pause(10);
            self.wait(300, |r| r.read(STATUS) & STATUS_LAN_INIT_DONE != 0);
            self.change(STATUS, STATUS_LAN_INIT_DONE | STATUS_PHYRA, 0);
            pause(10);
        }
    }

    // --------------------------------------------------------------
    // Settings.
    // --------------------------------------------------------------

    /// After the reset, before the rings are turned on.
    pub fn start(self) {
        self.change(KABGTXD, 0, 0x0005_0000);
        self.0.write(WUC, 0);
        // How much of its memory is for receiving, in KB.
        self.0.write(PBA, 26);
        self.change(CTRL_EXT, 0, 1 << 22 | CTRL_EXT_PHYPDEN | CTRL_EXT_RO_DIS | CTRL_EXT_DRV_LOAD);
        for register in TXDCTL {
            // Count by descriptor; fetch when under 31, write back each one.
            self.change(register, 0x003F_003F, 0x0141_001F);
        }
        // Two reads under way at most, not three, and bit 16 of IOSFPC:
        // errata of this chipset, for hangs and damaged data in sending.
        self.change(TARC[0], 3 << 28, 2 << 28 | 1 << 27 | 1 << 26 | 1 << 24 | 1 << 23);
        self.change(TARC[1], 0, 1 << 30 | 1 << 28 | 1 << 26 | 1 << 24);
        self.change(IOSFPC, 0, 1 << 16);
        // The old descriptors (not "extended"), and no filter for NFS.
        self.change(RFCTL, 1 << 15, 1 << 6 | 1 << 7);
        // Correct errors in its memory.
        self.change(PBECCSTS, 0, 1 << 16);
        self.change(CTRL, 0, CTRL_MEHE);

        let done = self.with_phy(|pch| {
            pch.phy_change(PORT_GEN_CONFIG, 1 << 4, 0)?;
            // Carrier sense while sending, and a slower speed if the
            // cable won't do the fastest.
            pch.phy_change(PHY_CONFIG, 0, 1 << 15 | 3 << 10)?;
            // No Energy-Efficient Ethernet: it naps between packets.
            pch.emi_write(EMI_EEE_ADVERTISE, 0)?;
            pch.phy_change(LPI_CTRL, 3 << 13, 0)?;
            // Offer every speed but gigabit half duplex, and no pausing.
            pch.phy_write(MII_ADVERTISE, 0x01E1)?;
            pch.phy_change(MII_ADVERTISE_GIGABIT, 1 << 8, 1 << 9)?;
            // Not held to a low speed, as on battery.
            pch.phy_change(OEM_BITS, 1 << 6 | 1 << 2, 0)?;
            // Awake, and agree on a speed with the other end from the start.
            pch.phy_write(MII_CONTROL, 1 << 12 | 1 << 9)
        });
        if done.is_none() {
            crate::serial_println!("[net]   the PHY couldn't be set up");
        }
        let r = self.0;
        crate::serial_println!(
            "[net]   I219: CTRL {:x} STATUS {:x} EXT {:x} FWSM {:x} EXTCNF {:x}{}",
            r.read(CTRL), r.read(STATUS), r.read(CTRL_EXT), r.read(FWSM), r.read(EXTCNF_CTRL),
            if r.read(FEXTNVM) & 1 << 27 != 0 && r.read(EXTCNF_SIZE) >> 16 & 0xFF != 0 { ", has settings in flash" } else { "" }
        );
    }

    /// What depends on the speed, for a link that has just come up.
    pub fn link_changed(self, link: Link) {
        let gigabit = link.speed == 1000;
        // The gap between frames, and how eagerly the PHY receives.
        let (gap, eager) = match (link.speed, link.full) {
            (10, false) => (0xFF, 0),
            (10 | 100, true) => (0x0C, 1),
            _ => (0x08, 1),
        };
        self.change(TIPG, 0x3FF, gap);
        let done = self.with_phy(|pch| {
            pch.emi_write(EMI_RX_CONFIG, eager)?;
            pch.phy_change(PLL_CLOCK_GATE, 0x7FF, if gigabit { 0xFA } else { 0x3E8 })?;
            if gigabit {
                pch.phy_change(PM_CTRL, 0, 1 << 9)?;
                // At least 0x18 between its FIFO's two ends.
                let value = pch.phy_read(FIFO_GAP)?;
                if value >> 2 & 0x3FF < 0x18 {
                    pch.phy_write(FIFO_GAP, value & !(0x3FF << 2) | 0x18 << 2)?;
                }
            } else {
                pch.phy_write(FIFO_GAP, 0xC023)?;
            }
            Some(())
        });
        self.change(FEXTNVM4, 7, 7); // beacons of 8 microseconds
        if done.is_none() {
            crate::serial_println!("[net]   the PHY couldn't be set for this speed");
        }
    }
}
