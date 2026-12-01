// Stage 1 translation for TTBR0_EL1 (4 KiB granule)
//
// It reads table entries through their physical address, so it only works while the tables are identity mapped

const OUTPUT_ADDRESS_MASK: usize = 0x0000_ffff_ffff_f000;
const DESCRIPTOR_VALID: usize = 1 << 0;
// Levels 0-2: 1 = points to the next table, 0 = block. Level 3: must be 1 (page).
const DESCRIPTOR_TABLE_OR_PAGE: usize = 1 << 1;
const ENTRIES_PER_TABLE: usize = 512;
const PAGE_SHIFT: usize = 12;
const BITS_PER_LEVEL: usize = 9;
const LAST_LEVEL: usize = 3;
const ATTR_INDEX_SHIFT: usize = 2;
const ACCESS_FLAG: usize = 1 << 10;
// SH (bits 9:8): which cores keep this memory coherent. 0b11 = Inner Shareable (all cores).
// Only matters for Normal memory, Device memory ignores it.
const SHAREABILITY_SHIFT: usize = 8;
const INNER_SHAREABLE: usize = 0b11;
// Execute never: 1 = EL1 (privileged) / EL0 (unprivileged) must not execute from here
const PRIVILEGED_EXECUTE_NEVER: usize = 1 << 53;
const UNPRIVILEGED_EXECUTE_NEVER: usize = 1 << 54;

// Slots in MAIR_EL1 that AttrIndx points to (MAIR itself is set in part B)
const MAIR_DEVICE_INDEX: usize = 0;
const MAIR_NORMAL_INDEX: usize = 1;

// QEMU virt layout: devices below 1 GiB, RAM from 1 GiB
// TODO: Add for raspi 4 later lol
const DEVICE_REGION: usize = 0x0000_0000;
const RAM_REGION: usize = 0x4000_0000;
// Our own table starts at level 1 (T0SZ 32), so every entry is a 1 GiB block
const KERNEL_TABLE_LEVEL: usize = 1;

/// One translation table: 512 entries of 8 bytes, exactly one 4 KiB frame
#[repr(C, align(4096))]
pub struct PageTable {
    entries: [PageTableEntry; ENTRIES_PER_TABLE],
}

impl PageTable {
    /// View the table stored in the frame at `address`.
    /// the caller must ensure that `address` is a valid physical address of a frame
    pub unsafe fn at(address: usize) -> &'static PageTable {
        unsafe { &*(address as *const PageTable) }
    }

    /// Like `at`, but writable. Same promise from the caller, plus: nobody else uses this table right now.
    pub unsafe fn at_mut(address: usize) -> &'static mut PageTable {
        unsafe { &mut *(address as *mut PageTable) }
    }

    pub fn entry(&self, index: usize) -> PageTableEntry {
        self.entries[index]
    }

    pub fn set_entry(&mut self, index: usize, entry: PageTableEntry) {
        self.entries[index] = entry;
    }
}

/// Build our own level-1 table in `frame` (a fresh frame from the frame allocator):
/// entry 0 = devices, entry 1 = RAM, both identity mapped 1 GiB blocks, everything else invalid
/// Returns the table address, later written to TTBR0_EL1 so the mmu sees it
pub fn create_kernel_table(frame: usize) -> usize {
    let table = unsafe { PageTable::at_mut(frame) };

    for index in 0..ENTRIES_PER_TABLE {
        table.set_entry(index, PageTableEntry(0));
    }

    let device_index = table_index(DEVICE_REGION, KERNEL_TABLE_LEVEL);
    let ram_index = table_index(RAM_REGION, KERNEL_TABLE_LEVEL);

    table.set_entry(device_index, PageTableEntry::block(DEVICE_REGION, MAIR_DEVICE_INDEX));
    table.set_entry(ram_index, PageTableEntry::block(RAM_REGION, MAIR_NORMAL_INDEX));

    frame
}

//TODO: Vielleicht auch noch oben bewegen
// https://support.arm.com/documentation/ddi0601/2025-03/AArch64-Registers/MAIR-EL1--Memory-Attribute-Indirection-Register--EL1-
const MAIR_BITS_PER_SLOT: usize = 8;
// Device-nGnRE: no gathering, no reordering, early write acknowledgement (UART, GIC)
const MAIR_DEVICE_NGNRE: usize = 0x04;
// Normal memory, inner and outer write-back cacheable (RAM)
const MAIR_NORMAL_WRITE_BACK: usize = 0xff;
// TCR_EL1.T0SZ (bits 5:0): 64 - 32 = 32-bit (4 GiB) address space, so the walk starts at level 1
const T0SZ_MASK: usize = 0b111111;
const KERNEL_T0SZ: usize = 32;

/// Point the MMU at `table_address` (from `create_kernel_table`)
/// The caller must ensure the table maps everything in use right now (code, stack, UART)
///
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
            // MMU off meanwhile: everything is identity mapped, so the next instruction has the same address.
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

/// what an entry means depends on its level: bit 1 is "table" on levels 0-2 but "page" on level 3
pub enum EntryKind {
    Invalid,
    Table(usize),
    Block(usize),
    Page(usize),
}

/// 64-bit descriptor - all bit knowledge lives here, so `translate` only asks questions
#[derive(Clone, Copy)]
//Transparent to be exactly usize nothing more or less
#[repr(transparent)]
pub struct PageTableEntry(usize);


impl PageTableEntry {
    /// Block entry for level 1 (1 GiB) or level 2 (2 MiB): maps `address` directly, no further table.
    /// The counterpart of `kind`: there we read bits, here we set them.
    /// AP (bits 7:6) stays 0 = EL1 read/write, EL0 no access. PXN/UXN stay 0 = executable.
    /// Format: Arm ARM (DDI 0487), VMSAv8-64 block descriptor (chapter D8 in newer issues, D5.3 in older ones)
    /// https://developer.arm.com/documentation/ddi0487/latest
    pub fn block(address: usize, attr_index: usize) -> PageTableEntry {
        PageTableEntry((address & OUTPUT_ADDRESS_MASK) | DESCRIPTOR_VALID | (attr_index << ATTR_INDEX_SHIFT) | ACCESS_FLAG | (INNER_SHAREABLE << SHAREABILITY_SHIFT))
    }

    pub fn raw(&self) -> usize {
        self.0
    }

    pub fn kind(&self, level: usize) -> EntryKind {
        // Bits 47:12 of a descriptor or TTBR: physical address of the next table, block or page.
        let address = self.0 & OUTPUT_ADDRESS_MASK;

        let is_table_or_page = self.0 & DESCRIPTOR_TABLE_OR_PAGE != 0;
        match (self.0 & DESCRIPTOR_VALID != 0, level == LAST_LEVEL, is_table_or_page) {
            //valid, level 3, and bit 1 = 0
            (false, _, _) => EntryKind::Invalid,
            (true, false, true) => EntryKind::Table(address), //go to next table/level
            (true, false, false) => EntryKind::Block(address),//block, so we re done
            (true, true, true) => EntryKind::Page(address),//page, we re done
            // treat as invalid based on arm doc
            (true, true, false) => EntryKind::Invalid,// reserved, so treat as invalid
        }
    }

    /// index into MAIR_EL1 (bits 4:2): which memory type (Device, Normal, ...) applies
    pub fn attr_index(&self) -> usize {
        (self.0 >> ATTR_INDEX_SHIFT) & 0b111
    }

    /// Access flag (bit 10): must be 1, otherwise the first access raises an Access Flag Fault
    pub fn access_flag(&self) -> bool {
        self.0 & ACCESS_FLAG != 0
    }

    /// PXN (bit 53): the kernel (EL1) must not execute from here
    pub fn privileged_execute_never(&self) -> bool {
        self.0 & PRIVILEGED_EXECUTE_NEVER != 0
    }

    /// UXN (bit 54): a process (EL0) must not execute from here
    pub fn unprivileged_execute_never(&self) -> bool {
        self.0 & UNPRIVILEGED_EXECUTE_NEVER != 0
    }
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

/// level the walk starts at: every level resolves 9 address bits above the 12-bit page offset
/// T0SZ 20 (44 bit) -> level 0, T0SZ 32 (32 bit) -> level 1.
fn start_level(t0sz: usize) -> usize {
    let levels = (64 - t0sz - PAGE_SHIFT).div_ceil(BITS_PER_LEVEL);
    LAST_LEVEL + 1 - levels
}

/// Address bits below `level` log2 of the size one entry covers (L1 = 30 -> 1 GiB, L2 = 21 -> 2 MiB, L3 = 12 -> 4 KiB)
fn level_shift(level: usize) -> usize {
    PAGE_SHIFT + BITS_PER_LEVEL * (LAST_LEVEL - level)
}

/// Index of the entry for `virtual_address` in a table of `level`
fn table_index(virtual_address: usize, level: usize) -> usize {
    (virtual_address >> level_shift(level)) % ENTRIES_PER_TABLE
}

/// Part of `virtual_address` below `level`: the offset into a block or page of that level
fn offset_in_level(virtual_address: usize, level: usize) -> usize {
    virtual_address & ((1 << level_shift(level)) - 1)
}

/// root table and start level of the current TTBR0 translation, or None if
/// `virtual_address` lies outside the range TCR_EL1.T0SZ allows
fn root_table(virtual_address: usize) -> Option<(&'static PageTable, usize)> {
    let t0sz = read_tcr() & 0b111111;
    if virtual_address >> (64 - t0sz) != 0 {
        return None;
    }
    Some((unsafe { PageTable::at(read_ttbr0()) }, start_level(t0sz)))
}

/// Translate a virtual address to a physical address with the current tables,
/// or None where the MMU would raise a translation fault. Same shape as x86 `translate`
/// in memory/pages.rs.
pub fn translate(virtual_address: usize) -> Option<usize> {
    let (table, level) = root_table(virtual_address)?;
    translate_in_table(table, virtual_address, level)
}

fn translate_in_table(table: &PageTable, virtual_address: usize, level: usize) -> Option<usize> {
    let entry = table.entry(table_index(virtual_address, level));
    match entry.kind(level) {
        EntryKind::Invalid => None,
        EntryKind::Table(next) => translate_in_table(unsafe { PageTable::at(next) }, virtual_address, level + 1),
        EntryKind::Block(address) | EntryKind::Page(address) => Some(address + offset_in_level(virtual_address, level)),
    }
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

/// Debug print walk to see if it works :D
pub fn print_walk(virtual_address: usize) {
    let Some((mut table, start_level)) = root_table(virtual_address) else {
        println!("  outside the TTBR0 range -> translation fault level 0");
        return;
    };

    for level in start_level..=LAST_LEVEL {
        let index = table_index(virtual_address, level);
        let entry = table.entry(index);
        println!("  L{} table {:#x} [{:3}] = {:#018x}", level, table as *const PageTable as usize, index, entry.raw());

        let (kind, address) = match entry.kind(level) {
            EntryKind::Invalid => {
                println!("  -> invalid entry -> translation fault level {}", level);
                return;
            }
            EntryKind::Table(next) => {
                table = unsafe { PageTable::at(next) };
                continue;
            }
            EntryKind::Block(address) => ("block", address),
            EntryKind::Page(address) => ("page", address),
        };
        println!(
            "  -> {} KiB {} at {:#x} + offset {:#x} (AttrIndx {}, AF {}, PXN {}, UXN {})",
            (1usize << level_shift(level)) / 1024,
            kind,
            address,
            offset_in_level(virtual_address, level),
            entry.attr_index(),
            entry.access_flag(),
            entry.privileged_execute_never(),
            entry.unprivileged_execute_never()
        );
        return;
    }
}
