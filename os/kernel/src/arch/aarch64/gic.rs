// GICv3 interrupt controller, top-down: what the kernel uses first, details below
//   gic           the only public part: Gic::new finds the parts, init runs them in order,
//                 enable switches one interrupt on, acknowledge/end_of_interrupt for the IRQ handler
//   distributor   one per system, SPIs (INTID 32 and up)
//   redistributor one per core, SGIs/PPIs (INTID 0-31, e.g. the timer)
//   cpu interface one per core, ICC_* system registers
//   shared        register rows and MMIO access used by distributor and redistributor
//
// Addresses come from the MADT (acpi_tables.rs), on QEMU virt GICD 0x0800_0000, GICR 0x080A_0000
// They lie in the device block L1[0] of mmu.rs, so nothing has to be mapped here
// Order follows Linux drivers/irqchip/irq-gic-v3.c (gic_dist_init)

use core::ptr::{read_volatile, write_volatile};

// ============================================================================================
// Gic: the only public part, hides which building block does what
// ============================================================================================

/// The GIC as the rest of the kernel sees it: distributor + the redistributor of this core
pub struct Gic {
    distributor: Distributor,
    redistributor: Redistributor,
}

impl Gic {
    /// Only find the parts, write nothing: print_state then shows what the firmware left
    pub fn new(distributor_base: usize, redistributor_region: usize) -> Self {
        Self {
            distributor: Distributor::new(distributor_base),
            redistributor: Redistributor::find_for_current_core(redistributor_region),
        }
    }

    /// Defined state for all three parts, every interrupt still off
    pub fn init(&self) {
        self.distributor.disable();
        self.distributor.configure_spis();
        self.distributor.enable();

        self.redistributor.wake();
        self.redistributor.configure_sgis_ppis();

        init_cpu_interface();
    }

    /// Switch one interrupt on. Only SGIs/PPIs for now
    ///TODO: an SPI (UART) would also need its target core in GICD_IROUTER
    pub fn enable(&self, intid: u32) {
        assert!((intid as usize) < SGIS_AND_PPIS, "enabling SPI {} is not supported yet", intid);
        self.redistributor.enable_interrupt(intid);
    }

    //debug
    pub fn print_state(&self) {
        println!("  GICD: {} INTIDs, GICD_CTLR {:#x}", self.distributor.interrupt_count(), self.distributor.ctlr());
        println!("  GICR: at {:#x}, GICR_WAKER {:#x}", self.redistributor.base(), self.redistributor.waker());
        println!("  ICC:  ICC_SRE_EL1 {:#x}, ICC_PMR_EL1 {:#x}, ICC_IGRPEN1_EL1 {:#x}", read_sre(), read_pmr(), read_igrpen1());
    }
}

// ============================================================================================
// Distributor (GICD): one per system, SPIs
// ============================================================================================

// Register offsets
const GICD_CTLR: usize = 0x0000;
const GICD_TYPER: usize = 0x0004;
const GICD_IGROUPR: usize = 0x0080;
const GICD_ICENABLER: usize = 0x0180;
const GICD_ICACTIVER: usize = 0x0380;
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
struct Distributor {
    base: usize,
}

impl Distributor {
    fn new(base: usize) -> Self {
        Self { base }
    }

    fn read(&self, offset: usize) -> u32 {
        read_register(self.base, offset)
    }


    fn ctlr(&self) -> u32 {
        self.read(GICD_CTLR)
    }

    /// Number of INTIDs the distributor knows (SGIs + PPIs + SPIs)
    fn interrupt_count(&self) -> usize {
        ((self.read(GICD_TYPER) & GICD_TYPER_IT_LINES_MASK) + 1) as usize * INTIDS_PER_IT_LINE
    }

    /// Switch the distributor off (no group enabled) before configuring the SPIs
    fn disable(&self) {
        write_register(self.base, GICD_CTLR, 0);
        self.wait_for_rwp();
    }

    /// Defined state for every SPI, whatever the firmware left: off, not active, Group 1, DEFAULT_PRIORITY
    /// Same as Linux gic_dist_config. Call while the distributor is disabled
    fn configure_spis(&self) {
        let count = self.interrupt_count();

        for intid in (FIRST_SPI..count).step_by(INTIDS_PER_BIT_REGISTER) {
            // 1 bit = "switch off" -> all 32 SPIs of this block off
            write_register(self.base, register_offset(GICD_ICENABLER, intid, INTIDS_PER_BIT_REGISTER), u32::MAX);
            // 1 bit = "deactivate" -> drops an active state the firmware acknowledged but never ended
            write_register(self.base, register_offset(GICD_ICACTIVER, intid, INTIDS_PER_BIT_REGISTER), u32::MAX);
            // 1 bit = Group 1 -> all 32 arrive as IRQ
            write_register(self.base, register_offset(GICD_IGROUPR, intid, INTIDS_PER_BIT_REGISTER), u32::MAX);
        }

        for intid in (FIRST_SPI..count).step_by(INTIDS_PER_BYTE_REGISTER) {
            // one byte per INTID -> DEFAULT_PRIORITY for all four SPIs of this register
            write_register(self.base, register_offset(GICD_IPRIORITYR, intid, INTIDS_PER_BYTE_REGISTER), u32::from_ne_bytes([DEFAULT_PRIORITY; 4]));
        }

        // Disabling through GICD_ICENABLER is tracked by RWP as well
        self.wait_for_rwp();
    }

    /// Switch the distributor on again: affinity routing + Group 1
    fn enable(&self) {
        write_register(self.base, GICD_CTLR, GICD_CTLR_ARE | GICD_CTLR_ENABLE_GRP1);
        self.wait_for_rwp();
    }

    /// Writes to GICD_CTLR take effect asynchronously, RWP is 1 until they did
    fn wait_for_rwp(&self) {
        while self.read(GICD_CTLR) & GICD_CTLR_RWP != 0 {
            core::hint::spin_loop();
        }
    }
}

// ============================================================================================
// Redistributor (GICR): one per core, SGIs (0-15) and PPIs (16-31, e.g. the timer) of that core
// ============================================================================================

// Every redistributor has two 64 KiB frames: RD_base (control) and SGI_base (SGI/PPI rows)
// GICv3 without virtual LPIs: 2 frames = 0x2_0000 per core (GICv4 would have 4)
const GICR_SGI_FRAME_OFFSET: usize = 0x1_0000;
const GICR_STRIDE: usize = 0x2_0000;

// RD_base frame
const GICR_CTLR: usize = 0x0000;
const GICR_TYPER: usize = 0x0008;
const GICR_WAKER: usize = 0x0014;

// SGI_base frame: same rows as the distributor, but one register covers all 32 SGIs/PPIs
const GICR_IGROUPR0: usize = 0x0080;
const GICR_ISENABLER0: usize = 0x0100;
const GICR_ICENABLER0: usize = 0x0180;
const GICR_ICACTIVER0: usize = 0x0380;
const GICR_IPRIORITYR: usize = 0x0400;

// GICR_CTLR.RWP (bit 3): like GICD_CTLR.RWP, tracks writes to GICR_ICENABLER0
const GICR_CTLR_RWP: u32 = 1 << 3;

// GICR_TYPER: Last (bit 4) = no redistributor follows, Affinity [63:32] = core it belongs to
const GICR_TYPER_LAST: u64 = 1 << 4;
const GICR_TYPER_AFFINITY_SHIFT: u32 = 32;

// GICR_WAKER: ProcessorSleep (bit 1) we clear, ChildrenAsleep (bit 2) the GIC clears once awake
const GICR_WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
const GICR_WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;

// SGIs + PPIs, all handled by the redistributor
const SGIS_AND_PPIS: usize = 32;

/// The redistributor of the core this code runs on
struct Redistributor {
    rd_base: usize,
    sgi_base: usize,
}

impl Redistributor {
    /// Walk the redistributor region (from the MADT) until GICR_TYPER names this core
    /// Same idea as Linux gic_populate_rdist
    fn find_for_current_core(region_base: usize) -> Self {
        let affinity = current_core_affinity();
        let mut rd_base = region_base;

        loop {
            let typer = read_register64(rd_base, GICR_TYPER);
            if (typer >> GICR_TYPER_AFFINITY_SHIFT) as u32 == affinity {
                return Self { rd_base, sgi_base: rd_base + GICR_SGI_FRAME_OFFSET };
            }
            assert!(typer & GICR_TYPER_LAST == 0, "no GIC redistributor for core affinity {:#x}", affinity);
            rd_base += GICR_STRIDE;
        }
    }

    fn base(&self) -> usize {
        self.rd_base
    }

    fn waker(&self) -> u32 {
        read_register(self.rd_base, GICR_WAKER)
    }

    /// Tell the GIC this core is awake, otherwise it delivers no interrupts to it
    /// https://support.arm.com/documentation/198123/0302/Configuring-the-Arm-GIC
    fn wake(&self) {
        let waker = self.waker();
        write_register(self.rd_base, GICR_WAKER, waker & !GICR_WAKER_PROCESSOR_SLEEP);

        while self.waker() & GICR_WAKER_CHILDREN_ASLEEP != 0 {
            core::hint::spin_loop();
        }
    }

    /// Switch one SGI/PPI on. ISENABLER0 a 1 bit switches on, a 0 bit changes nothing,
    /// so no read-modify-write is needed (like the counterpart of ICENABLER0)
    fn enable_interrupt(&self, intid: u32) {
        write_register(self.sgi_base, register_offset(GICR_ISENABLER0, intid as usize, INTIDS_PER_BIT_REGISTER), 1 << (intid % 32));
        self.wait_for_rwp();
    }

    /// Defined state for the 32 SGIs/PPIs off, not active, Group 1, DEFAULT_PRIORITY (Linux gic_cpu_config)
    fn configure_sgis_ppis(&self) {
        write_register(self.sgi_base, GICR_ICENABLER0, u32::MAX);
        write_register(self.sgi_base, GICR_ICACTIVER0, u32::MAX);
        write_register(self.sgi_base, GICR_IGROUPR0, u32::MAX);

        for intid in (0..SGIS_AND_PPIS).step_by(INTIDS_PER_BYTE_REGISTER) {
            write_register(self.sgi_base, register_offset(GICR_IPRIORITYR, intid, INTIDS_PER_BYTE_REGISTER), u32::from_ne_bytes([DEFAULT_PRIORITY; 4]))
        }

        self.wait_for_rwp();
    }

    /// RWP lives in GICR_CTLR of the RD frame
    fn wait_for_rwp(&self) {
        while read_register(self.rd_base, GICR_CTLR) & GICR_CTLR_RWP != 0 {
            core::hint::spin_loop();
        }
    }
}

/// Affinity of this core as GICR_TYPER stores it Aff3.Aff2.Aff1.Aff0, 8 bits each
/// MPIDR_EL1 keeps Aff0-2 in bits [23:0] but Aff3 in bits [39:32], so Aff3 has to move down
fn current_core_affinity() -> u32 {
    let mpidr: u64;
    unsafe { core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };

    let aff0_to_aff2 = mpidr & 0xFF_FFFF;
    let aff3 = (mpidr >> 32) & 0xFF;
    ((aff3 << 24) | aff0_to_aff2) as u32
}

/// INTID IAR returns when nothing (or nothing of Group 1) is pending anymore
pub const SPURIOUS_INTID: u32 = 1023;

/// Called first in the IRQ handler
/// which interrupt is it? Reading IAR also marks it active and raises the running priority
/// Read it exactly once per interrupt
/// ICC_* are registers of the current core, no state needed
pub fn acknowledge() -> u32 {
    let intid: u64;
    unsafe { core::arch::asm!("mrs {}, icc_iar1_el1", out(reg) intid, options(nostack, preserves_flags)) };
    intid as u32
}

/// Called last in the IRQ handler with the INTID from acknowledge
pub fn end_of_interrupt(intid: u32) {
    unsafe { core::arch::asm!("msr icc_eoir1_el1, {}", "isb", in(reg) intid as u64, options(nostack, preserves_flags)) };
}

// ============================================================================================
// CPU interface (ICC_*): one per core, system registers instead of MMIO, so no base address
// ============================================================================================

// ICC_SRE_EL1.SRE (bit 0): reach the CPU interface through system registers
const ICC_SRE_ENABLE: u64 = 1 << 0;

// ICC_PMR_EL1: only interrupts with a priority value below this pass, so 0xFF lets DEFAULT_PRIORITY through
const PRIORITY_MASK_ALLOW_ALL: u64 = 0xFF;

// ICC_IGRPEN1_EL1.Enable (bit 0): deliver Group 1 interrupts to this core
const ICC_IGRPEN1_ENABLE: u64 = 1 << 0;

/// Last station before the core
/// let Group 1 interrupts of every priority through
/// Nothing fires yet, every interrupt is still off and DAIF masks IRQs
/// Same as Linux gic_cpu_sys_reg_init
fn init_cpu_interface() {
    // The other ICC_* registers may only be used once SRE is set, hence the isb
    unsafe { core::arch::asm!("msr icc_sre_el1, {}", "isb", in(reg) read_sre() | ICC_SRE_ENABLE, options(nostack, preserves_flags)) };
    assert!(read_sre() & ICC_SRE_ENABLE != 0, "GIC CPU interface has no system register access");

    // Priority filter wide open. QEMU keeps only the upper 5 bits, so it reads back as 0xF8
    unsafe { core::arch::asm!("msr icc_pmr_el1, {}", in(reg) PRIORITY_MASK_ALLOW_ALL, options(nostack, preserves_flags)) };

    // Binary Point 0: we do not nest interrupts, so the whole priority decides
    unsafe { core::arch::asm!("msr icc_bpr1_el1, {}", in(reg) 0u64, options(nostack, preserves_flags)) };

    // Open the door last: first the filter, then Group 1. isb so it holds before the next instruction
    unsafe { core::arch::asm!("msr icc_igrpen1_el1, {}", "isb", in(reg) ICC_IGRPEN1_ENABLE, options(nostack, preserves_flags)) };
}

fn read_sre() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mrs {}, icc_sre_el1", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

fn read_pmr() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mrs {}, icc_pmr_el1", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

fn read_igrpen1() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mrs {}, icc_igrpen1_el1", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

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
// merges nor reorders the accesses. All registers used here are 32 bit, except GICR_TYPER
fn read_register(base: usize, offset: usize) -> u32 {
    unsafe { read_volatile((base + offset) as *const u32) }
}

fn read_register64(base: usize, offset: usize) -> u64 {
    unsafe { read_volatile((base + offset) as *const u64) }
}

fn write_register(base: usize, offset: usize, value: u32) {
    unsafe { write_volatile((base + offset) as *mut u32, value) }
}
