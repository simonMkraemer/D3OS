// ACPI: tables the firmware leaves in RAM that describe the hardware (GIC, timer, UART, ...)
//
// RSDP (from the multiboot2 tag, start.rs) -> XSDT -> MADT (GIC addresses), GTDT (timer) etc.
// Same crate as x86 (acpi 5.2, lib.rs init_acpi_tables)
// DO NOT NAME THIS apci.rs, or it will clash with crate!

use acpi::madt::{Madt, MadtEntry};
use acpi::sdt::{SdtHeader, Signature};
use acpi::{AcpiTable, AcpiTables, PhysicalMapping};
use core::ptr::NonNull;

/// The acpi crate asks us to make physical memory readable before it reads a table
/// All RAM is identity mapped (mmu.rs) phsy = virt!
/// reference to x86 memory/acpi_handler.rs
#[derive(Clone)]
pub struct IdentityMappedHandler;

impl acpi::AcpiHandler for IdentityMappedHandler {
    unsafe fn map_physical_region<T>(&self, physical_address: usize, size: usize) -> PhysicalMapping<Self, T> {
        let virtual_address = NonNull::new(physical_address as *mut T).expect("ACPI table at address 0");
        unsafe { PhysicalMapping::new(physical_address, virtual_address, size, size, IdentityMappedHandler) }
    }

    // Nothing was mapped, so nothing to unmap
    fn unmap_physical_region<T>(_region: &PhysicalMapping<Self, T>) {}
}

/// Parse the tables starting at the RSDP (checks signatures and checksums)
pub fn init(rsdp_address: usize) -> AcpiTables<IdentityMappedHandler> {
    match unsafe { AcpiTables::from_rsdp(IdentityMappedHandler, rsdp_address) } {
        Ok(tables) => tables,
        Err(error) => panic!("failed to parse ACPI tables at RSDP {:#x}: {:?}", rsdp_address, error),
    }
}

/// One line per table the firmware provides
pub fn print_tables(tables: &AcpiTables<IdentityMappedHandler>) {
    for header in tables.headers() {
        // SdtHeader is packed: copy fields out with { } before formatting them
        println!("  ACPI table {} ({} bytes, revision {})", header.signature, { header.length }, header.revision);
    }
}


// debug
/// Base address of the GIC distributor (MADT GICD entry, exactly one per system).
/// Panics on anything but GICv3, the only version D3OS supports (GICv2: ausblick)
pub fn gic_distributor_address(tables: &AcpiTables<IdentityMappedHandler>) -> usize {
    let madt = tables.find_table::<Madt>().expect("no MADT in the ACPI tables");
    let (address, version) = madt
        .get()
        .entries()
        .find_map(|entry| match entry {
            MadtEntry::Gicd(gicd) => Some((gicd.physical_base_address as usize, gicd.gic_version)),
            _ => None,
        })
        .expect("no GIC distributor in the MADT");

    assert!(version == 3, "GIC version {} found, D3OS only supports GICv3", version);
    address
}

/// Start of the region that holds the redistributors of all cores (MADT GICR entry)
pub fn gic_redistributor_region(tables: &AcpiTables<IdentityMappedHandler>) -> usize {
    let madt = tables.find_table::<Madt>().expect("no MADT in the ACPI tables");
    madt.get()
        .entries()
        .find_map(|entry| match entry {
            MadtEntry::GicRedistributor(gicr) => Some(gicr.discovery_range_base_address as usize),
            _ => None,
        })
        .expect("no GIC redistributor region in the MADT")
}

/// Layout from the ACPI specification (GTDT), only the fields up to the EL2 timer
#[repr(C, packed)]
pub struct Gtdt {
    header: SdtHeader,
    cnt_control_base: u64,
    _reserved: u32,
    secure_el1_timer_gsiv: u32,
    secure_el1_timer_flags: u32,
    non_secure_el1_timer_gsiv: u32,
    non_secure_el1_timer_flags: u32,
    virtual_el1_timer_gsiv: u32,
    virtual_el1_timer_flags: u32,
    el2_timer_gsiv: u32,
    el2_timer_flags: u32,
}

unsafe impl AcpiTable for Gtdt {
    const SIGNATURE: Signature = Signature::GTDT;

    fn header(&self) -> &SdtHeader {
        &self.header
    }
}

/// INTID (GSIV) and flags of the timer D3OS uses: the "non-secure EL1" timer is the EL1 physical
/// timer (CNTP_*). Flags bit 0: 0 = level-, 1 = edge-triggered
pub fn timer_interrupt(tables: &AcpiTables<IdentityMappedHandler>) -> (u32, u32) {
    let gtdt = tables.find_table::<Gtdt>().expect("no GTDT in the ACPI tables");
    let gtdt = gtdt.get();
    ({ gtdt.non_secure_el1_timer_gsiv }, { gtdt.non_secure_el1_timer_flags })
}

/// GIC addresses from the MADT (signature APIC also describes the GIC on ARM)
pub fn print_gic(tables: &AcpiTables<IdentityMappedHandler>) {
    let madt = tables.find_table::<Madt>().expect("no MADT in the ACPI tables");

    for entry in madt.get().entries() {
        match entry {
            MadtEntry::Gicd(gicd) => {
                println!("  GICD: physical_base_address = {:#x}, gic_version = {}", { gicd.physical_base_address }, { gicd.gic_version });
            }
            MadtEntry::Gicc(gicc) => {
                println!("  GICC: cpu_interface_number = {}, gic_registers_address = {:#x}", { gicc.cpu_interface_number }, { gicc.gic_registers_address });
            }
            MadtEntry::GicRedistributor(gicr) => {
                println!("  GICR: discovery_range_base_address = {:#x}", { gicr.discovery_range_base_address });
            }
            _ => {}
        }
    }
}
