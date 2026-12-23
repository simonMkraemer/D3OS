// Self tests and demos that run once at boot (start_aarch64 calls them in order)
// Each one prints what it measured, so the serial log doubles as a test report
// Kept out of start.rs so the boot path stays readable; most go away or become real tests when merging.

use crate::{exception, frames, gic, mmu, paging, serial, start_aarch64, thread, timer, Aarch64BootInfo, PAGE_SIZE};
use core::ptr;
use uefi::mem::memory_map::MemoryMap;

/// Show where the firmware's translation tables live and how the MMU translates a few addresses
/// with them: software walk step by step, cross-checked against the MMU itself.
pub fn demo_translation(boot_info: &Aarch64BootInfo, allocated_frame: usize) {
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
pub fn test_threads(frame_allocator: &mut frames::BumpFrameAllocator) {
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
pub fn test_fp_preserved() {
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
pub fn test_timer(gic: &gic::Gic, timer_intid: u32) {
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

/// Allocate a few frames, check they are aligned and back to back, and that the memory is usable
/// Heap test: Vec, String and Box only work if the global allocator has memory
pub fn test_heap() {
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

pub fn test_frame_allocator(frame_allocator: &mut frames::BumpFrameAllocator) {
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
