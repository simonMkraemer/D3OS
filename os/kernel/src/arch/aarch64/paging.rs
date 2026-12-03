// Stage 1 translation for TTBR0_EL1 (4 KiB granule): what a translation table is
//
// It reads table entries through their physical address, so it only works while the tables are identity mapped
// Which table the kernel uses and how the MMU is switched to it: mmu.rs

use crate::mmu::{read_tcr, read_ttbr0};

pub(crate) const OUTPUT_ADDRESS_MASK: usize = 0x0000_ffff_ffff_f000;
const DESCRIPTOR_VALID: usize = 1 << 0;
// Levels 0-2: 1 = points to the next table, 0 = block. Level 3: must be 1 (page).
const DESCRIPTOR_TABLE_OR_PAGE: usize = 1 << 1;
pub(crate) const ENTRIES_PER_TABLE: usize = 512;
pub(crate) const PAGE_SHIFT: usize = 12;
const BITS_PER_LEVEL: usize = 9;
const LAST_LEVEL: usize = 3;
const ATTR_INDEX_SHIFT: usize = 2;
const ACCESS_FLAG: usize = 1 << 10;
// SH (bits 9:8) which cores keep this memory coherent. 0b11 = Inner Shareable (all cores)
// Only matters for Normal memory, Device memory ignores it
const SHAREABILITY_SHIFT: usize = 8;
const INNER_SHAREABLE: usize = 0b11;
// Execute never 1 = EL1 (privileged) / EL0 (unprivileged) must not execute from here
const PRIVILEGED_EXECUTE_NEVER: usize = 1 << 53;
const UNPRIVILEGED_EXECUTE_NEVER: usize = 1 << 54;
// AP (bits 7:6) 0b00 = EL1 read/write, 0b10 = EL1 read-only. EL0 has no access in both cases
const ACCESS_PERMISSION_SHIFT: usize = 6;
const AP_EL1_READ_WRITE: usize = 0b00;
const AP_EL1_READ_ONLY: usize = 0b10;

/// What the kernel may do with a block or page
/// A writable page is never executable
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// code (.text)
    ReadExecute,
    /// constants (.rodata)
    ReadOnly,
    /// data, stack, page tables, devices
    ReadWrite,
}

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
    /// Valid bit 0: every access through this entry raises a translation fault
    pub const INVALID: PageTableEntry = PageTableEntry(0);

    /// Table entry for level 0-2: the next level of the walk is the table at `address`
    /// Format: Arm ARM (DDI 0487), VMSAv8-64 table descriptor
    pub fn table(address: usize) -> PageTableEntry {
        PageTableEntry((address & OUTPUT_ADDRESS_MASK) | DESCRIPTOR_VALID | DESCRIPTOR_TABLE_OR_PAGE)
    }

    /// Block entry for level 1 (1 GiB) or level 2 (2 MiB) and maps `address` directly, no further table
    /// The counterpart of `kind` there we read bits, here we set them.
    /// Format: Arm ARM (DDI 0487), VMSAv8-64 block descriptor (chapter D8 in newer issues, D5.3 in older ones)
    /// https://developer.arm.com/documentation/ddi0487/latest
    pub fn block(address: usize, attr_index: usize, access: Access) -> PageTableEntry {
        PageTableEntry(leaf_bits(address, attr_index, access))
    }

    /// Page entry for level 3 (4 KiB). Same bits as a block, but bit 1 must be 1 here
    pub fn page(address: usize, attr_index: usize, access: Access) -> PageTableEntry {
        PageTableEntry(leaf_bits(address, attr_index, access) | DESCRIPTOR_TABLE_OR_PAGE)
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

    /// AP (bits 7:6), see `AP_EL1_READ_WRITE` / `AP_EL1_READ_ONLY`
    pub fn access_permissions(&self) -> usize {
        (self.0 >> ACCESS_PERMISSION_SHIFT) & 0b11
    }
}

/// Everything a block and a page share: address, memory type, access flag, shareability, permissions
fn leaf_bits(address: usize, attr_index: usize, access: Access) -> usize {
    (address & OUTPUT_ADDRESS_MASK)
        | DESCRIPTOR_VALID
        | (attr_index << ATTR_INDEX_SHIFT)
        | ACCESS_FLAG
        | (INNER_SHAREABLE << SHAREABILITY_SHIFT)
        | permission_bits(access)
}

/// AP, PXN and UXN for `access`
fn permission_bits(access: Access) -> usize {
    match access {
        // AP 0b10: EL1 may only read. PXN stays 0: the kernel may execute. UXN 1: a process may not.
        Access::ReadExecute => (AP_EL1_READ_ONLY << ACCESS_PERMISSION_SHIFT) | UNPRIVILEGED_EXECUTE_NEVER,
        Access::ReadOnly => (AP_EL1_READ_ONLY << ACCESS_PERMISSION_SHIFT) | UNPRIVILEGED_EXECUTE_NEVER | PRIVILEGED_EXECUTE_NEVER,
        Access::ReadWrite => (AP_EL1_READ_WRITE << ACCESS_PERMISSION_SHIFT) | UNPRIVILEGED_EXECUTE_NEVER | PRIVILEGED_EXECUTE_NEVER,
    }
}

/// Bytes one entry of `level` covers: L1 1 GiB, L2 2 MiB, L3 4 KiB
pub(crate) fn level_size(level: usize) -> usize {
    1 << level_shift(level)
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
pub(crate) fn table_index(virtual_address: usize, level: usize) -> usize {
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
            "  -> {} KiB {} at {:#x} + offset {:#x} (AttrIndx {}, AF {}, AP {:#04b}, PXN {}, UXN {})",
            level_size(level) / 1024,
            kind,
            address,
            offset_in_level(virtual_address, level),
            entry.attr_index(),
            entry.access_flag(),
            entry.access_permissions(),
            entry.privileged_execute_never(),
            entry.unprivileged_execute_never()
        );
        return;
    }
}
