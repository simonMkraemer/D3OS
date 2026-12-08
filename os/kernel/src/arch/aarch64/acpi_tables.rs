// ACPI: tables the firmware leaves in RAM that describe the hardware (GIC, timer, UART, ...)
//
// RSDP (from the multiboot2 tag, start.rs) -> XSDT -> MADT (GIC addresses), GTDT (timer) etc.
// Same crate as x86 (acpi 5.2, lib.rs init_acpi_tables)
// DO NOT NAME THIS apci.rs, or it will clash with crate!

use acpi::madt::{Madt, MadtEntry};
use acpi::{AcpiTables, PhysicalMapping};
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
