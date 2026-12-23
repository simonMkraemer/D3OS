#![no_std]
#![no_main]

extern crate alloc;

// serial first
#[macro_use]
mod serial;
mod exception;
mod framebuffer;
mod frames;
mod paging;
mod mmu;
mod heap;
mod acpi_tables;
mod gic;
mod timer;
mod thread;

use crate::framebuffer::Framebuffer;
use crate::framebuffer::FramebufferInfo;
use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr;
use multiboot2::{BootInformation, BootInformationHeader, ModuleTag, TagHeader};
use uefi::data_types::Handle;
use uefi::mem::memory_map::{MemoryMap, MemoryMapOwned};
use uefi_raw::table::boot::MemoryType;
use uefi_raw::table::system::SystemTable;

// Entry point, multiboot2 header and exception vectors
core::arch::global_asm!(include_str!("boot.S"), options(raw));

unsafe extern "C" {
    static ___KERNEL_DATA_START__: u8;
    static ___KERNEL_DATA_END__: u8;
    static ___TEXT_START__: u8;
}

#[derive(Clone, Copy)]
struct Region {
    start: usize,
    end: usize,
}

const PAGE_SIZE: usize = 0x1000;
const MEBIBYTE: usize = 1024 * 1024;
const MAX_MEMORY_REGIONS: usize = 64;

#[derive(Clone, Copy)]
struct MemorySummary {
    total_ram: usize,
    free_ram: usize,
}

// TODO: remove warn later, annoys me right now
#[warn(unused)]
struct Aarch64BootInfo {
    efi_memory_map: MemoryMapOwned,
    kernel_region: Region,
    bootinfo_region: Region,
    initrd_region: Option<Region>,
    framebuffer_region: Option<Region>,
    framebuffer: Option<FramebufferInfo>,
    acpi_rsdp: Option<usize>,
    usable_regions: [Region; MAX_MEMORY_REGIONS],
    usable_region_count: usize,
    memory_summary: MemorySummary,
}

impl Aarch64BootInfo {
    fn retained_region_count(&self) -> usize {
        let mandatory = [self.kernel_region, self.bootinfo_region, memory_map_region(&self.efi_memory_map)];
        mandatory.iter().filter(|region| region.end > region.start).count() + self.initrd_region.is_some() as usize + self.framebuffer_region.is_some() as usize
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn start_aarch64(x0: usize, x1: usize, _x2: usize, _x3: usize) -> ! {
    if x0 != multiboot2::MAGIC as usize {
        println!("invalid AArch64 boot magic");
        halt();
    }

    // UEFI state at handoff that towboot leaves IRQs unmasked for the UEFI timer
    println!("DAIF at entry: {:#06b}", exception::read_daif());

    // load once, then read each tag where it is needed
    let multiboot = unsafe { BootInformation::load(x1 as *const BootInformationHeader) }.expect("Failed to get Multiboot2 information");
    // towboot always hands over with active boot services on AArch64
    if multiboot.efi_bs_not_exited_tag().is_none() {
        panic!("EFI boot services have already been exited");
    }

    //D3OS is chef
    let efi_memory_map = exit_boot_services(&multiboot);

    //defined CPU state now that UEFI no longer owns
    println!("DAIF after ExitBootServices: {:#06b}", exception::read_daif());
    exception::init();

    let boot_info = build_aarch64_boot_info(&multiboot, efi_memory_map);
    report_boot_summary(&boot_info);

    let mut frame_allocator = frames::BumpFrameAllocator::new(boot_info.usable_regions, boot_info.usable_region_count);
    test_frame_allocator(&mut frame_allocator);

    match boot_info.framebuffer {
        Some(framebuffer) => {
            print_framebuffer_status(framebuffer, &boot_info);
        }
        None => println!("framebuffer tag missing"),
    }

    // Synchronous exception test: BRK must reach handle_exception and return here.
    exception::trigger_breakpoint();
    println!("returned from BRK exception");

    // small svc test
    // unsafe { core::arch::asm!("svc #0") };

    //lands in panic!
    //exception::trigger_data_abort();
    //println!("returned from data abort exception");


    //paging

    println!("SCTLR_EL1: {:#018x}", exception::read_sctlr());
    let tcr = mmu::read_tcr();
    println!(
        "TCR_EL1: {:#018x} (T0SZ {}, EPD0 {}, TG0 {:#04b}, T1SZ {}, EPD1 {}, IPS {:#05b})",
        tcr,
        tcr & 0b111111,
        (tcr >> 7) & 0b1,
        (tcr >> 14) & 0b11,
        (tcr >> 16) & 0b111111,
        (tcr >> 23) & 0b1,
        (tcr >> 32) & 0b111
    );


    //test the
    println!(" ");
    println!("test demo block");
    let entry = paging::PageTableEntry::block(0x4000_0000, 1, paging::Access::ReadWrite);
    println!("block entry {:#018x}, AttrIndx {}, AF {}", entry.raw(), entry.attr_index(), entry.access_flag());

    let kernel_table = mmu::create_kernel_table(&mut frame_allocator);
    let table = unsafe { paging::PageTable::at(kernel_table) };
    for index in 0..4 {
        println!("own L1[{}] = {:#018x}", index, table.entry(index).raw());
    }

    //before with firmware
    demo_translation(&boot_info, frame_allocator.alloc(1));

    let firmware_table = mmu::read_ttbr0();

    unsafe { mmu::switch_to(kernel_table) };
    println!("================================================");
    println!("running on our own translation table at {:#018x}", kernel_table);
    println!("================================================");
    demo_translation(&boot_info, frame_allocator.alloc(1));

    exception::trigger_breakpoint();
    println!("returned from BRK exception again ");

    // The firmware's page tables live in BOOT_SERVICES_DATA. Only now that the MMU uses our
    // table may this memory be handed out
    let mut boot_services = [Region { start: 0, end: 0 }; MAX_MEMORY_REGIONS];
    let boot_services_count = collect_usable_efi_regions(
        &boot_info.efi_memory_map,
        &[MemoryType::BOOT_SERVICES_CODE, MemoryType::BOOT_SERVICES_DATA],
        &mut boot_services,
    );
    let added = &boot_services[..boot_services_count];
    frame_allocator.add_regions(added);

    let added_bytes: usize = added.iter().map(|region| region.end - region.start).sum();
    let contains_firmware_table = added.iter().any(|region| (region.start..region.end).contains(&firmware_table));
    println!(
        "added {} BOOT_SERVICES regions ({} KiB), old firmware table {:#x} now free: {}",
        boot_services_count,
        added_bytes / 1024,
        firmware_table,
        contains_firmware_table
    );

    let (heap_start, heap_size) = heap::init(&mut frame_allocator);
    println!("heap at {:#x}, {} KiB", heap_start, heap_size / 1024);
    test_heap();

    // ACPI: the RSDP comes from the multiboot2 tag, the acpi crate reads everything behind it
    match boot_info.acpi_rsdp {
        Some(rsdp) => {
            println!("ACPI RSDP at {:#x}", rsdp);
            let tables = acpi_tables::init(rsdp);
            acpi_tables::print_tables(&tables);
            acpi_tables::print_gic(&tables);

            let gic = gic::Gic::new(
                acpi_tables::gic_distributor_address(&tables),
                acpi_tables::gic_redistributor_region(&tables),
            );
            // Measured on purpose: shows why init sets a defined state instead of trusting the firmware
            println!("GICv3 as the firmware left it:");
            gic.print_state();
            gic.init();
            println!("GICv3 ready:");
            gic.print_state();

            let (timer_intid, timer_flags) = acpi_tables::timer_interrupt(&tables);
            println!("Generic Timer: {} Hz, INTID {} (GTDT flags {:#x})", timer::frequency(), timer_intid, timer_flags);
            test_timer(&gic, timer_intid);

            // From now on once per second, handle_interrupt prints a line
            timer::start_periodic(timer_intid, timer::frequency());
            test_fp_preserved();
            test_threads(&mut frame_allocator);
        }
        None => println!("no ACPI RSDP from the bootloader"),
    }

    // =========== RESULTS IN PANIC!!!!! ===========
    // Page permissions: .text is read-only now, so this write must end in a Data Abort with
    // DFSC 0b001111 (permission fault, level 3), ESR 0x9600004f
    //
    // let code = core::ptr::addr_of!(___TEXT_START__) as usize;
    // println!("writing to kernel code at {:#x}, expecting a permission fault", code);
    // unsafe { core::ptr::write_volatile(code as *mut u32, 0) };
    // println!("ERROR: kernel code is writable");
    // =========== RESULTS IN PANIC!!!!! ===========

    loop {
        core::hint::spin_loop();
    }
}

/// copy of x86 boot.rs -> hand the pointers from Multiboot2 to the uefi crate, exit afterward
fn exit_boot_services(multiboot: &BootInformation<'_>) -> MemoryMapOwned {
    let image_tag = multiboot.efi_ih64_tag().expect("EFI image handle not available!");
    let sdt_tag = multiboot.efi_sdt64_tag().expect("EFI system table not available!");

    let memory_map = unsafe {
        let image_handle = Handle::from_ptr(image_tag.image_handle() as *mut c_void).expect("Failed to create EFI image handle struct from pointer!");
        uefi::table::set_system_table(sdt_tag.sdt_address() as *const SystemTable);
        uefi::boot::set_image_handle(image_handle);
        // Allocates the map buffer as LOADER_DATA, retries once and resets the machine if exiting fails
        uefi::boot::exit_boot_services(None)
    };
    println!("EFI Boot Services exited");
    memory_map
}

/// The buffer the uefi crate allocated for the memory map; it must not be handed out as free memory
fn memory_map_region(memory_map: &MemoryMapOwned) -> Region {
    let buffer = memory_map.buffer();
    Region {
        start: buffer.as_ptr() as usize,
        end: buffer.as_ptr() as usize + buffer.len(),
    }
}

fn halt() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// The module named "initrd", searched like in x86 boot.rs
fn find_initrd<'a>(multiboot: &'a BootInformation<'_>) -> Option<&'a ModuleTag> {
    multiboot.module_tags().find(|module| module.cmdline().is_ok_and(|name| name == "initrd"))
}

/// The RSDP is stored inside the tag, directly after its header (like x86 boot.rs)
fn acpi_rsdp_address(multiboot: &BootInformation<'_>) -> Option<usize> {
    let v2 = multiboot.rsdp_v2_tag().map(|tag| ptr::from_ref(tag) as usize);
    let v1 = multiboot.rsdp_v1_tag().map(|tag| ptr::from_ref(tag) as usize);
    v2.or(v1).map(|tag_address| tag_address + size_of::<TagHeader>())
}

fn build_aarch64_boot_info(multiboot: &BootInformation<'_>, efi_memory_map: MemoryMapOwned) -> Aarch64BootInfo {
    let kernel_region = Region {
        start: core::ptr::addr_of!(___KERNEL_DATA_START__) as usize,
        end: core::ptr::addr_of!(___KERNEL_DATA_END__) as usize,
    };
    let bootinfo_region = Region {
        start: multiboot.start_address(),
        end: multiboot.end_address(),
    };
    let initrd = find_initrd(multiboot).expect("Initrd not found!");
    let initrd_region = Some(Region {
        start: initrd.start_address() as usize,
        end: initrd.end_address() as usize,
    });
    // TODO: optional for now so kernel can still boot with UART only... fix later
    let framebuffer = multiboot.framebuffer_tag().and_then(Result::ok).map(|tag| FramebufferInfo {
        address: tag.address() as usize,
        pitch: tag.pitch() as usize,
        width: tag.width() as usize,
        height: tag.height() as usize,
        bpp: tag.bpp() as usize,
    });
    let framebuffer_region = framebuffer.map(|framebuffer| Region {
        start: framebuffer.address,
        end: framebuffer.address.saturating_add(framebuffer.pitch.saturating_mul(framebuffer.height)),
    });
    let mut reserved = [Region { start: 0, end: 0 }; 5];
    let mut reserved_count = 0;
    for region in [
        Some(kernel_region),
        Some(bootinfo_region),
        Some(memory_map_region(&efi_memory_map)),
        initrd_region,
        framebuffer_region,
    ]
    .iter()
    .flatten()
    {
        reserved[reserved_count] = *region;
        reserved_count += 1;
    }

    let mut usable = [Region { start: 0, end: 0 }; MAX_MEMORY_REGIONS];
    let mut usable_count = collect_usable_efi_regions(&efi_memory_map, &[MemoryType::CONVENTIONAL], &mut usable);
    for reserved_region in reserved.iter().copied().take(reserved_count) {
        usable_count = subtract_reserved_regions(&mut usable, usable_count, reserved_region);
    }

    let free_ram = usable
        .iter()
        .copied()
        .take(usable_count)
        .fold(0usize, |total, region| total.saturating_add(region.end - region.start));

    // RAM = every type from LOADER_CODE (1) to ACPI_NON_VOLATILE (10); excludes RESERVED and MMIO
    let ram_types = MemoryType::LOADER_CODE.0..=MemoryType::ACPI_NON_VOLATILE.0;
    let total_ram = efi_memory_map
        .entries()
        .filter(|descriptor| ram_types.contains(&descriptor.ty.0))
        .fold(0usize, |total, descriptor| total.saturating_add((descriptor.page_count as usize).saturating_mul(PAGE_SIZE)));

    Aarch64BootInfo {
        efi_memory_map,
        kernel_region,
        bootinfo_region,
        initrd_region,
        framebuffer_region,
        framebuffer,
        acpi_rsdp: acpi_rsdp_address(multiboot),
        usable_regions: usable,
        usable_region_count: usable_count,
        memory_summary: MemorySummary { total_ram, free_ram },
    }
}


/// Collect all regions of the given EFI memory `types`, page aligned
/// At boot only CONVENTIONAL, BOOT_SERVICES_* after the switch to our own page table
//TODO: ACPI_RECLAIM once the ACPI tables are read
fn collect_usable_efi_regions(efi_memory_map: &MemoryMapOwned, types: &[MemoryType], out: &mut [Region; MAX_MEMORY_REGIONS]) -> usize {
    let mut count = 0usize;
    for descriptor in efi_memory_map.entries().filter(|descriptor| types.contains(&descriptor.ty)) {
        if count == out.len() {
            println!("warning: more than {} usable memory regions, ignoring the rest", MAX_MEMORY_REGIONS);
            break;
        }

        let start = descriptor.phys_start as usize;
        let Some(length) = (descriptor.page_count as usize).checked_mul(PAGE_SIZE) else {
            continue;
        };

        let region = Region {
            start: align_up(start, PAGE_SIZE),
            end: align_down(start.saturating_add(length), PAGE_SIZE),
        };
        if region.end > region.start {
            out[count] = region;
            count += 1;
        }
    }

    count
}

fn subtract_reserved_regions(regions: &mut [Region; MAX_MEMORY_REGIONS], count: usize, reserved: Region) -> usize {
    let reserved = Region {
        start: align_down(reserved.start, PAGE_SIZE),
        end: align_up(reserved.end, PAGE_SIZE),
    };

    if reserved.end <= reserved.start {
        return count;
    }

    let mut next = [Region { start: 0, end: 0 }; MAX_MEMORY_REGIONS];
    let mut next_count = 0usize;

    for region in regions.iter().copied().take(count) {
        if region.end <= reserved.start || region.start >= reserved.end {
            if next_count < next.len() {
                next[next_count] = region;
                next_count += 1;
            }
            continue;
        }

        if region.start < reserved.start && next_count < next.len() {
            let left = Region {
                start: region.start,
                end: reserved.start,
            };
            if left.end > left.start {
                next[next_count] = left;
                next_count += 1;
            }
        }

        if region.end > reserved.end && next_count < next.len() {
            let right = Region {
                start: reserved.end,
                end: region.end,
            };
            if right.end > right.start {
                next[next_count] = right;
                next_count += 1;
            }
        }
    }

    regions[..next_count].copy_from_slice(&next[..next_count]);
    next_count
}

fn align_up(value: usize, align: usize) -> usize {
    if align == 0 {
        return value;
    }

    let mask = align - 1;
    value.saturating_add(mask) & !mask
}

fn align_down(value: usize, align: usize) -> usize {
    if align == 0 {
        return value;
    }

    value & !(align - 1)
}

fn report_boot_summary(boot_info: &Aarch64BootInfo) {
    let acpi = if boot_info.acpi_rsdp.is_some() { ", ACPI" } else { "" };
    println!(
        "AArch64 boot: {} free frames, {} retained regions, {} EFI descriptors (v{}){}",
        boot_info.memory_summary.free_ram / PAGE_SIZE,
        boot_info.retained_region_count(),
        boot_info.efi_memory_map.len(),
        boot_info.efi_memory_map.meta().desc_version,
        acpi,
    );
}

/// Show where the firmware's translation tables live and how the MMU translates a few addresses
/// with them: software walk step by step, cross-checked against the MMU itself.
fn demo_translation(boot_info: &Aarch64BootInfo, allocated_frame: usize) {
    let ttbr0 = mmu::read_ttbr0();
    let table_memory_type = boot_info
        .efi_memory_map
        .entries()
        .find(|descriptor| {
            let start = descriptor.phys_start as usize;
            (start..start + descriptor.page_count as usize * PAGE_SIZE).contains(&ttbr0)
        })
        .map(|descriptor| descriptor.ty);
    println!("TTBR0_EL1: {:#x}, in EFI memory type {:?}", ttbr0, table_memory_type);

    let samples = [
        ("UART", serial::PL011_UART0_BASE),
        ("kernel code", start_aarch64 as *const () as usize),
        ("allocated frame", allocated_frame + 0x123),
        ("outside", 0x0000_ffff_0000_0000),
    ];
    for (name, virtual_address) in samples {
        println!("--------DEMO--------");
        println!("translate {} {:#x}:", name, virtual_address);
        paging::print_walk(virtual_address);
        let walked = paging::translate(virtual_address);
        println!("  software walk {:x?}, MMU {:x?}", walked, mmu::translate_with_mmu(virtual_address));
    }
}

/// Two kernel threads next to start_aarch64, cooperative: everyone prints and yields.
/// Expected order: main 0, A 0, B 0, main 1, A 1, B 1, ... then start_aarch64 goes on, A and B stay frozen in their yield_now
fn test_threads(frame_allocator: &mut frames::BumpFrameAllocator) {
    const ROUNDS: usize = 3;
    thread::init();
    thread::spawn(thread_a, frame_allocator);
    thread::spawn(thread_b, frame_allocator);

    for round in 0..ROUNDS {
        println!("main {}", round);
        thread::yield_now();
    }
    println!("threads test done, back in start_aarch64");
}

fn thread_a() {
    for round in 0.. {
        println!("  A {}", round);
        thread::yield_now();
    }
}

fn thread_b() {
    for round in 0.. {
        println!("    B {}", round);
        thread::yield_now();
    }
}

/// FP/SIMD registers survive an IRQ
/// put a pattern into v0, sleep through timer interrupts, read v0 back
/// All in one asm block, so the compiler cannot use v0 in between
/// it only fails if the handler really touches v0
fn test_fp_preserved() {
    const PATTERN: u64 = 0x0123_4567_89ab_cdef;
    let interrupts_before = timer::interrupt_count();
    let after: u64;

    unsafe {
        core::arch::asm!(
        "dup v0.2d, {pattern}",
        "wfi",
        "wfi",
        "mov {after}, v0.d[0]",
        pattern = in(reg) PATTERN,
        after = out(reg) after,
        out("v0") _,
        options(nostack, preserves_flags)
        )
    };

    let interrupts = timer::interrupt_count() - interrupts_before;
    assert!(interrupts > 0, "no IRQ came in during the FP/SIMD test");
    if after == PATTERN {
        println!("FP/SIMD preserved across {} IRQs: v0 = {:#x}", interrupts, after);
    } else {
        println!("ERROR: FP/SIMD not preserved, v0 = {:#x} instead of {:#x}", after, PATTERN);
    }
}

/// Generic Timer in two steps, every step measured (counter ticks)
/// first on its own by polling, then the same timer as interrupt through the GIC
fn test_timer(gic: &gic::Gic, timer_intid: u32) {
    const TEST_INTERRUPTS: u64 = timer::INTERRUPTS_PER_SECOND; // 1 s
    let interval = timer::frequency() / timer::INTERRUPTS_PER_SECOND; // 10 ms in counter ticks

    // 1. Polling that sets it and wait until it is expired, no GIC involved
    let start = timer::counter();
    timer::set_timeout(interval);
    while !timer::is_expired() {
        core::hint::spin_loop();
    }
    println!("timer expired after {} ticks, expected about {}", timer::counter() - start, interval);

    // 2. Interrupt: GIC on for its INTID, then let IRQs through DAIF last
    let start = timer::counter();
    timer::start_periodic(timer_intid, interval);
    gic.enable(timer_intid);
    exception::unmask_irq();
    while timer::interrupt_count() < TEST_INTERRUPTS {
        // sleep until the next interrupt; no nomem, the handler changes the count meanwhile
        unsafe { core::arch::asm!("wfi", options(nostack, preserves_flags)) };
    }
    println!(
        "{} timer interrupts after {} ticks, expected about {}",
        TEST_INTERRUPTS,
        timer::counter() - start,
        TEST_INTERRUPTS * interval
    );
}

/// Allocate a few frames, check they are aligned and back to back, and that the memory is usable.
/// Heap test: Vec, String and Box only work if the global allocator has memory
fn test_heap() {
    use alloc::boxed::Box;
    use alloc::format;
    use alloc::vec::Vec;

    let mut numbers = Vec::new();
    for number in 1..=100 {
        numbers.push(number);
    }
    let sum: usize = numbers.iter().sum();
    println!("heap test: Vec with {} numbers at {:#x}, sum {} (expected 5050)", numbers.len(), numbers.as_ptr() as usize, sum);

    let text = format!("formatted on the heap: {:#x}", 0xd3_05);
    println!("heap test: String {:?} at {:#x}", text, text.as_ptr() as usize);

    let boxed = Box::new(42u64);
    println!("heap test: Box {} at {:#x}", boxed, &*boxed as *const u64 as usize);
}

fn test_frame_allocator(frame_allocator: &mut frames::BumpFrameAllocator) {
    let first = frame_allocator.alloc(1);
    let second = frame_allocator.alloc(2);
    let third = frame_allocator.alloc(1);
    println!("frames: {:#x}, {:#x} (2 frames), {:#x}", first, second, third);

    assert!(first % PAGE_SIZE == 0 && second % PAGE_SIZE == 0 && third % PAGE_SIZE == 0, "frame not aligned");
    assert!(second == first + PAGE_SIZE && third == second + 2 * PAGE_SIZE, "frames not back to back");

    let pattern: u64 = 0xd3_05_ca_fe;
    let frame = third as *mut u64;
    unsafe {
        ptr::write_volatile(frame, pattern);
        assert!(ptr::read_volatile(frame) == pattern, "frame {:#x} not writable", third);
    }
    println!("frame allocator ok");
}

fn print_framebuffer_status(framebuffer: FramebufferInfo, boot_info: &Aarch64BootInfo) {
    let Some(console) = Framebuffer::new(framebuffer.address, framebuffer.pitch, framebuffer.width, framebuffer.height, framebuffer.bpp) else {
        println!("framebuffer console unavailable");
        return;
    };

    console.clear(0x00, 0x00, 0x00);
    console.write_line(1, "ARM BOOT OK");
    console.write_line(2, "FRAMEBUFFER OK");
    console.write_line(3, "RAM TOTAL MIB");
    console.write_dec_usize(8, console.line_y(4), boot_info.memory_summary.total_ram / MEBIBYTE);
    console.write_line(5, "RAM FREE MIB");
    console.write_dec_usize(8, console.line_y(6), boot_info.memory_summary.free_ram / MEBIBYTE);

    //uefi usable regioons
    const FIRST_LINE: usize = 8;
    console.write_line(FIRST_LINE, "NR  TYP  START               SEITEN");

    for (index, descriptor) in boot_info.efi_memory_map.entries().enumerate() {
        let y = console.line_y(FIRST_LINE + 1 + index);
        console.write_dec_usize(8, y, index);
        let typ = descriptor.ty.0;
        console.write_dec_usize(8 + 4 * 6, y, typ as usize);
        let start = descriptor.phys_start as usize;
        console.write_hex_usize(8 + 9 * 6, y, start);
        let pages = descriptor.page_count as usize;
        console.write_dec_usize(8 + 29 * 6, y, pages);

    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    println!("AArch64 kernel panic: {}", info);
    loop {
        core::hint::spin_loop();
    }
}
