// ARM Generic Timer: the EL1 physical timer of this core (CNTP_*_EL0)
//
// The counter CNTPCT_EL0 counts up at CNTFRQ_EL0 Hz, the same on every core
// The timer compares against it: CNTP_TVAL_EL0 = "fire in n ticks", CNTP_CTL_EL0 switches it on
// Its interrupt is a PPI with the same INTID on every core, taken from the GTDT (QEMU: 30)
// Level-triggered: the line stays up while ISTATUS = 1, so a handler sets a new timeout before the EOI
//
// Registers: Arm ARM DDI 0487, chapter "The Generic Timer in AArch64 state"

// CNTP_CTL_EL0
const CNTP_CTL_ENABLE: u64 = 1 << 0;
// bit 1 IMASK stays 0: the timer condition raises the interrupt line
const CNTP_CTL_ISTATUS: u64 = 1 << 2; // read-only, 1 = time is up

/// Counter ticks per second
pub fn frequency() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

/// Current counter value. isb so the CPU does not read it ahead of earlier instructions
pub fn counter() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("isb", "mrs {}, cntpct_el0", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

/// Let the timer fire in ticks counter ticks. CNTP_TVAL_EL0 is a signed 32 bit value
/// ticks has to stay below 2^31!
pub fn set_timeout(ticks: u64) {
    unsafe {
        core::arch::asm!(
        "msr cntp_tval_el0, {ticks}",
        "msr cntp_ctl_el0, {enable}",
        "isb",
        ticks = in(reg) ticks,
        enable = in(reg) CNTP_CTL_ENABLE,
        options(nomem, nostack, preserves_flags)
        );
    }
}

/// Time is up (ISTATUS), whether or not the GIC delivers the interrupt
pub fn is_expired() -> bool {
    let value: u64;
    unsafe {
        core::arch::asm!(
        "mrs {value}, cntp_ctl_el0",
        value = out(reg) value,
        options(nomem, nostack, preserves_flags)
        );
    }
    (value & CNTP_CTL_ISTATUS) != 0
}
