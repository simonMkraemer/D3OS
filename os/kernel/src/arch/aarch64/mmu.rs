// Which translation table the kernel uses and how the MMU is pointed at it
//
// The table format itself (entries, levels, translate) lives in paging.rs. Everything here is
// specific to our kernel and to QEMU virt memory types in MAIR, the address space size in TCR,
// the regions we map and the switch away from the firmware's tables!!!

use crate::frames::BumpFrameAllocator;
use crate::paging::{Access, ENTRIES_PER_TABLE, OUTPUT_ADDRESS_MASK, PAGE_SHIFT, PageTable, PageTableEntry, level_size, table_index};

// Section bounds from the linker script (link/aarch64.ld) 4 KiB page boundaries
unsafe extern "C" {
    static ___TEXT_START__: u8;
    static ___TEXT_END__: u8;
    static ___RODATA_START__: u8;
    static ___RODATA_END__: u8;
    static ___KERNEL_DATA_END__: u8;
}

// Slots in MAIR_EL1 that AttrIndx points to
const MAIR_DEVICE_INDEX: usize = 0;
const MAIR_NORMAL_INDEX: usize = 1;

// https://support.arm.com/documentation/ddi0601/2025-03/AArch64-Registers/MAIR-EL1--Memory-Attribute-Indirection-Register--EL1-
const MAIR_BITS_PER_SLOT: usize = 8;
// Device-nGnRE: no gathering, no reordering, early write acknowledgement (UART, GIC)
const MAIR_DEVICE_NGNRE: usize = 0x04;
// Normal memory, inner and outer write-back cacheable (RAM)
const MAIR_NORMAL_WRITE_BACK: usize = 0xff;

// TCR_EL1.T0SZ (bits 5:0): 64 - 32 = 32-bit (4 GiB) address space, so the walk starts at level 1
const T0SZ_MASK: usize = 0b111111;
const KERNEL_T0SZ: usize = 32;

// QEMU virt layout: devices below 1 GiB, RAM from 1 GiB
// TODO: Add for raspi 4 later lol
const DEVICE_REGION: usize = 0x0000_0000;
const RAM_REGION: usize = 0x4000_0000;
// Our own table starts at level 1 (T0SZ 32): L1 entries cover 1 GiB, L2 2 MiB, L3 4 KiB
const KERNEL_TABLE_LEVEL: usize = 1;
const RAM_TABLE_LEVEL: usize = 2;
const KERNEL_PAGES_LEVEL: usize = 3;

/// Build our own translation tables, identity mapped:
///
/// L1[0] devices   1 GiB block, read/write, never executable
/// L1[1] RAM    -> L2[0]      -> L3: 512 pages for the first 2 MiB (the kernel image), rights per section
///                 L2[1..512] 2 MiB blocks, read/write, never executable
///
/// Returns the L1 address, later written to TTBR0_EL1 so the mmu sees it
pub fn create_kernel_table(frame_allocator: &mut BumpFrameAllocator) -> usize {
    let kernel_end = core::ptr::addr_of!(___KERNEL_DATA_END__) as usize;
    assert!(
        kernel_end <= RAM_REGION + level_size(RAM_TABLE_LEVEL),
        "kernel image ends at {:#x}, but only the first 2 MiB of RAM get pages",
        kernel_end
    );

    let (l1_address, l1) = new_table(frame_allocator);
    let (l2_address, l2) = new_table(frame_allocator);
    let (l3_address, l3) = new_table(frame_allocator);

    l1.set_entry(
        table_index(DEVICE_REGION, KERNEL_TABLE_LEVEL),
        PageTableEntry::block(DEVICE_REGION, MAIR_DEVICE_INDEX, Access::ReadWrite),
    );
    l1.set_entry(table_index(RAM_REGION, KERNEL_TABLE_LEVEL), PageTableEntry::table(l2_address));

    // L2[0]: the first 2 MiB of RAM go through L3, so each 4 KiB page can get its own rights
    l2.set_entry(0, PageTableEntry::table(l3_address));
    for index in 1..ENTRIES_PER_TABLE {
        let address = RAM_REGION + index * level_size(RAM_TABLE_LEVEL);
        l2.set_entry(index, PageTableEntry::block(address, MAIR_NORMAL_INDEX, Access::ReadWrite));
    }

    for index in 0..ENTRIES_PER_TABLE {
        let address = RAM_REGION + index * level_size(KERNEL_PAGES_LEVEL);
        l3.set_entry(index, PageTableEntry::page(address, MAIR_NORMAL_INDEX, kernel_access(address)));
    }

    l1_address
}

/// Rights for the kernel page at `address`, decided by the section it lies in
fn kernel_access(address: usize) -> Access {
    let text = core::ptr::addr_of!(___TEXT_START__) as usize..core::ptr::addr_of!(___TEXT_END__) as usize;
    let rodata = core::ptr::addr_of!(___RODATA_START__) as usize..core::ptr::addr_of!(___RODATA_END__) as usize;

    // Everything outside .text and .rodata (.boot header, .bss with the stack, .data, page tables
    // and free frames behind the kernel) is data
    if text.contains(&address) {
        Access::ReadExecute
    } else if rodata.contains(&address) {
        Access::ReadOnly
    } else {
        Access::ReadWrite
    }
}

/// A fresh frame with all 512 entries invalid
fn new_table(frame_allocator: &mut BumpFrameAllocator) -> (usize, &'static mut PageTable) {
    let address = frame_allocator.alloc(1);
    let table = unsafe { PageTable::at_mut(address) };
    for index in 0..ENTRIES_PER_TABLE {
        table.set_entry(index, PageTableEntry::INVALID);
    }
    (address, table)
}

/// Point the MMU at `table_address` (from `create_kernel_table`)
/// The caller must ensure the table maps everything in use right now (code, stack, UART)
///
/// Barriers and TLB maintenance: Arm ARM (DDI 0487), VMSA chapter, "TLB maintenance requirements"
/// and the description of SCTLR_EL1.M. Compare Linux: `__cpu_setup` in arch/arm64/mm/proc.S
/// (MAIR/TCR while the MMU is off) and `local_flush_tlb_all` in arch/arm64/include/asm/tlbflush.h.
/// https://support.arm.com/documentation/ddi0601/2025-03/AArch64-Registers/SCTLR-EL1--System-Control-Register--EL1-
/// https://support.arm.com/documentation/ddi0601/2025-03/AArch64-Registers/TTBR0-EL1--Translation-Table-Base-Register-0--EL1-
pub unsafe fn switch_to(table_address: usize) {
    // Each memory type goes into the slot its AttrIndx points to (0xff04)
    let mair = (MAIR_NORMAL_WRITE_BACK << (MAIR_NORMAL_INDEX * MAIR_BITS_PER_SLOT))
        | (MAIR_DEVICE_NGNRE << (MAIR_DEVICE_INDEX * MAIR_BITS_PER_SLOT));

    // Keep everything the firmware set (granule, IPS, cache bits, TTBR1 off), only replace T0SZ
    let tcr = (read_tcr() & !T0SZ_MASK) | KERNEL_T0SZ;

    unsafe {
        core::arch::asm!(
        "dsb ishst",              // our table writes must reach memory before the MMU walks it
        // MAIR, TCR and TTBR0 cannot change at the same instant. In between, the firmware's table
        // would be read with our MAIR/TCR (or ours with the firmware's), which faults. So turn the
        // MMU off meanwhile: everything is identity mapped, so the next instruction has the same address
        "mrs {sctlr}, SCTLR_EL1",
        "bic {sctlr}, {sctlr}, #1", // SCTLR_EL1.M (bit 0) = 0: MMU off
        "msr SCTLR_EL1, {sctlr}",
        "isb",
        "msr MAIR_EL1, {mair}",   // memory types, so AttrIndx 0/1 mean what our entries expect
        "msr TCR_EL1, {tcr}",     // start the walk at level 1
        "msr TTBR0_EL1, {table}", // our table
        "tlbi vmalle1",           // drop translations the TLB still caches from the firmware's tables
        "dsb ish",                // wait until the TLB invalidation is done
        "isb",
        "orr {sctlr}, {sctlr}, #1", // MMU on again: from here on the MMU reads our table
        "msr SCTLR_EL1, {sctlr}",
        "isb",                    // fetch the following instructions with the new translation
        mair = in(reg) mair,
        tcr = in(reg) tcr,
        table = in(reg) table_address,
        sctlr = out(reg) _,
        options(nostack, preserves_flags)
        )
    };
}

/// Read TCR_EL1 (Translation Control Register) to see how the firmware set up translation
/// T0SZ (bits 5:0), EPD0 (7), TG0 (15:14), T1SZ (21:16), EPD1 (23), IPS (34:32)
/// https://support.arm.com/documentation/ddi0601/2025-03/AArch64-Registers/TCR-EL1--Translation-Control-Register--EL1-
pub fn read_tcr() -> usize {
    let value: usize;
    unsafe { core::arch::asm!("mrs {}, TCR_EL1", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

/// physical address of the top-level table used for the lower address range
pub fn read_ttbr0() -> usize {
    let value: usize;
    unsafe { core::arch::asm!("mrs {}, TTBR0_EL1", out(reg) value, options(nomem, nostack, preserves_flags)) };
    // Bits 63:48 hold the ASID, bit 0 CnP ... we only what the table
    value & OUTPUT_ADDRESS_MASK
}

//TODO: demo fn to remove later maybe

/// Demo to check translate
///
/// MMU translate (AT S1E1R = stage 1, EL1, read)
pub fn translate_with_mmu(virtual_address: usize) -> Option<usize> {
    let par: usize;
    unsafe {
        core::arch::asm!(
        "at s1e1r, {va}",
        "isb",
        "mrs {par}, PAR_EL1",
        va = in(reg) virtual_address,
        par = out(reg) par,
        options(nostack, preserves_flags)
        )
    };

    // PAR_EL1.F (bit 0) = 1: the translation failed.
    if par & 0b1 != 0 {
        return None;
    }
    Some((par & OUTPUT_ADDRESS_MASK) | (virtual_address & ((1 << PAGE_SHIFT) - 1)))
}
