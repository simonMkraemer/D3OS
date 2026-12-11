// GICv3 interrupt controller
//   shared       register rows and MMIO access used by distributor and redistributor
//   distributor  one per system, SPIs (INTID 32 and up)
//   (follow)     redistributor per core (SGIs/PPIs), CPU interface via ICC_* system registers
//
// Addresses come from the MADT (acpi_tables.rs), on QEMU virt GICD 0x0800_0000, GICR 0x080A_0000
// They lie in the device block L1[0] of mmu.rs, so nothing has to be mapped here
// Order follows Linux drivers/irqchip/irq-gic-v3.c (gic_dist_init)

use core::ptr::{read_volatile, write_volatile};

// ============================================================================================
// Shared: register rows and MMIO access
// ============================================================================================

// Every register in the rows is 32 bit = 4 bytes wide
const REGISTER_BYTES: usize = 4;

// Rows hold one bit per INTID (IGROUPR, ICENABLER) or one byte per INTID (IPRIORITYR)
const INTIDS_PER_BIT_REGISTER: usize = 32;
const INTIDS_PER_BYTE_REGISTER: usize = 4;

// Lower number = more urgent. Middle value like Linux (GICD_INT_DEF_PRI) ICC_PMR_EL1 = 0xFF lets it through
const DEFAULT_PRIORITY: u8 = 0xA0;

/// Offset of the register that holds `intid` in a register row starting at `row`
/// ("where is the address of my intid"), e.g. GICD_IGROUPR, INTID 33, 32 per register -> 0x0084
fn register_offset(row: usize, intid: usize, intids_per_register: usize) -> usize {
    row + (intid / intids_per_register) * REGISTER_BYTES
}

// Registers are hardware, not memory: volatile so the compiler neither drops,
// merges nor reorders the accesses. All registers used here are 32 bit.
fn read_register(base: usize, offset: usize) -> u32 {
    unsafe { read_volatile((base + offset) as *const u32) }
}

fn write_register(base: usize, offset: usize, value: u32) {
    unsafe { write_volatile((base + offset) as *mut u32, value) }
}

// ============================================================================================
// Distributor (GICD): one per system, SPIs
// ============================================================================================

// Register offsets
const GICD_CTLR: usize = 0x0000;
const GICD_TYPER: usize = 0x0004;
const GICD_IGROUPR: usize = 0x0080;
const GICD_ICENABLER: usize = 0x0180;
const GICD_IPRIORITYR: usize = 0x0400;

// GICD_CTLR.RWP: stays 1 while a write to GICD_CTLR has not taken effect yet
const GICD_CTLR_RWP: u32 = 1 << 31;

// GICD_CTLR with DS = 1 (one security state, QEMU): bit 1 enables Group 1, bit 4 is ARE (fixed 1 on QEMU)
const GICD_CTLR_ENABLE_GRP1: u32 = 1 << 1;
const GICD_CTLR_ARE: u32 = 1 << 4;

// GICD_TYPER.ITLinesNumber [4:0]: the distributor handles 32 * (N + 1) INTIDs
const GICD_TYPER_IT_LINES_MASK: u32 = 0b1_1111;
const INTIDS_PER_IT_LINE: usize = 32;

// SPIs start after the 16 SGIs and 16 PPIs, those belong to the redistributor
const FIRST_SPI: usize = 32;

/// The one distributor of the system (SPIs: routing, priority, group, on/off)
pub struct Distributor {
    base: usize,
}

impl Distributor {
    pub fn new(base: usize) -> Self {
        Self { base }
    }

    fn read(&self, offset: usize) -> u32 {
        read_register(self.base, offset)
    }

    fn write(&self, offset: usize, value: u32) {
        write_register(self.base, offset, value)
    }

    pub fn ctlr(&self) -> u32 {
        self.read(GICD_CTLR)
    }

    /// Number of INTIDs the distributor knows (SGIs + PPIs + SPIs)
    pub fn interrupt_count(&self) -> usize {
        ((self.read(GICD_TYPER) & GICD_TYPER_IT_LINES_MASK) + 1) as usize * INTIDS_PER_IT_LINE
    }

    /// Switch the distributor off (no group enabled) before configuring the SPIs
    pub fn disable(&self) {
        self.write(GICD_CTLR, 0);
        self.wait_for_rwp();
    }

    /// Defined state for every SPI, whatever the firmware left: off, Group 1, DEFAULT_PRIORITY
    /// Same as Linux gic_dist_config. Call while the distributor is disabled
    pub fn configure_spis(&self) {
        let count = self.interrupt_count();

        for intid in (FIRST_SPI..count).step_by(INTIDS_PER_BIT_REGISTER) {
            // 1 bit = "switch off" -> all 32 SPIs of this block off
            self.write(register_offset(GICD_ICENABLER, intid, INTIDS_PER_BIT_REGISTER), u32::MAX);
            // 1 bit = Group 1 -> all 32 arrive as IRQ
            self.write(register_offset(GICD_IGROUPR, intid, INTIDS_PER_BIT_REGISTER), u32::MAX);
        }

        for intid in (FIRST_SPI..count).step_by(INTIDS_PER_BYTE_REGISTER) {
            // one byte per INTID -> DEFAULT_PRIORITY for all four SPIs of this register
            self.write(register_offset(GICD_IPRIORITYR, intid, INTIDS_PER_BYTE_REGISTER), u32::from_ne_bytes([DEFAULT_PRIORITY; 4]));
        }

        // Disabling through GICD_ICENABLER is tracked by RWP as well
        self.wait_for_rwp();
    }

    /// Switch the distributor on again: affinity routing + Group 1
    pub fn enable(&self) {
        self.write(GICD_CTLR, GICD_CTLR_ARE | GICD_CTLR_ENABLE_GRP1);
        self.wait_for_rwp();
    }

    /// Writes to GICD_CTLR take effect asynchronously, RWP is 1 until they did
    fn wait_for_rwp(&self) {
        while self.read(GICD_CTLR) & GICD_CTLR_RWP != 0 {
            core::hint::spin_loop();
        }
    }
}
