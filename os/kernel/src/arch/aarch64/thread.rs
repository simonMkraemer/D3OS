// Kernel threads, cooperative for now
// a thread runs until it calls yield_now()
//
// A thread is just its own stack plus the saved stack pointer. thread_switch pushes the registers
// the compiler expects to survive a call onto the old stack, stores SP, loads the new SP and pops
// the same registers from there. `ret` then continues wherever the new thread called thread_switch.
//
// Which registers? AAPCS64 (Arm procedure call standard): a called function must preserve
//   x19-x28, x29 (frame pointer), x30 (return address), SP and the lower 64 bits of v8-v15 (d8-d15).
// Everything else (x0-x18, the rest of v0-v31) the caller already treats as lost across a call.
// An IRQ is different: it can stop any instruction, so exception_common saves everything (TrapFrame).
//
// Temporary like the dispatcher
//
// Similar to https://github.com/torvalds/linux/blob/master/arch/arm64/kernel/entry.S (cpu_switch_to)
//

use crate::frames::BumpFrameAllocator;
use crate::PAGE_SIZE;
use core::arch::naked_asm;
use core::sync::atomic::{AtomicUsize, Ordering};

const MAX_THREADS: usize = 4;
const STACK_FRAMES: usize = 4; // 16 KiB per thread

// What thread_switch pushes: x19-x30 (12 x 8 bytes) + d8-d15 (8 x 8 bytes)
const SWITCH_FRAME_SIZE: usize = 160;
// Offsets inside that frame, the same thread_switch uses
const SWITCH_FRAME_X19: usize = 0;
const SWITCH_FRAME_X30: usize = 88;

// Thread 0 is the code that called init() (start_aarch64). Atomics instead of `static mut`:
// one core, so Relaxed is enough, and Rust needs no unsafe to change them
static SAVED_SP: [AtomicUsize; MAX_THREADS] = [const { AtomicUsize::new(0) }; MAX_THREADS];
static COUNT: AtomicUsize = AtomicUsize::new(0);
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// The running code becomes thread 0. Its SP is saved by the first thread_switch
pub fn init() {
    COUNT.store(1, Ordering::Relaxed);
    CURRENT.store(0, Ordering::Relaxed);
}

/// New thread that starts in `entry` the first time another thread yields to it
pub fn spawn(entry: fn(), frame_allocator: &mut BumpFrameAllocator) {
    let index = COUNT.load(Ordering::Relaxed);
    assert!(index < MAX_THREADS, "no room for more than {} threads", MAX_THREADS);

    // Stacks grow down: start at the end. Physical = virtual, the RAM is identity mapped (mmu.rs)
    let stack_top = frame_allocator.alloc(STACK_FRAMES) + STACK_FRAMES * PAGE_SIZE;

    // Fake a switch frame, as if the thread had called thread_switch itself:
    // the first switch to it pops x30 = thread_start and x19 = entry, `ret` jumps to thread_start
    let sp = stack_top - SWITCH_FRAME_SIZE;
    unsafe {
        core::ptr::write_bytes(sp as *mut u8, 0, SWITCH_FRAME_SIZE);
        ((sp + SWITCH_FRAME_X19) as *mut usize).write(entry as usize);
        ((sp + SWITCH_FRAME_X30) as *mut usize).write(thread_start as *const () as usize);
    }

    SAVED_SP[index].store(sp, Ordering::Relaxed);
    COUNT.store(index + 1, Ordering::Relaxed);
}

/// Give the CPU to the next thread RR
/// Returns when it is this thread's turn again
pub fn yield_now() {
    let count = COUNT.load(Ordering::Relaxed);
    if count < 2 {
        return;
    }
    let current = CURRENT.load(Ordering::Relaxed);
    let next = (current + 1) % count; //cycle through the threads
    CURRENT.store(next, Ordering::Relaxed);

    unsafe { thread_switch(SAVED_SP[current].as_ptr(), SAVED_SP[next].load(Ordering::Relaxed)) };
}

/// Save the callee-saved registers on the current stack, store SP in *old_sp,
/// continue on new_sp with the registers saved there.
/// naked: the compiler adds no prologue, so nothing touches the stack except our own instructions
#[unsafe(naked)]
unsafe extern "C" fn thread_switch(old_sp: *mut usize, new_sp: usize) {
    naked_asm!(
        "sub sp, sp, #160", // SWITCH_FRAME_SIZE

        "stp x19, x20, [sp, #0]",
        "stp x21, x22, [sp, #16]",
        "stp x23, x24, [sp, #32]",
        "stp x25, x26, [sp, #48]",
        "stp x27, x28, [sp, #64]",
        "stp x29, x30, [sp, #80]",

        "stp d8, d9, [sp, #96]",
        "stp d10, d11, [sp, #112]",
        "stp d12, d13, [sp, #128]",
        "stp d14, d15, [sp, #144]",

        // SP cannot be stored directly
        // we take x9 (caller-saved) like Linux :p
        "mov x9, sp",
        "str x9, [x0]", // *old_sp = sp
        "mov sp, x1",   // from here on we are on the stack of the next thread

        "ldp x19, x20, [sp, #0]",
        "ldp x21, x22, [sp, #16]",
        "ldp x23, x24, [sp, #32]",
        "ldp x25, x26, [sp, #48]",
        "ldp x27, x28, [sp, #64]",
        "ldp x29, x30, [sp, #80]",

        "ldp d8, d9, [sp, #96]",
        "ldp d10, d11, [sp, #112]",
        "ldp d12, d13, [sp, #128]",
        "ldp d14, d15, [sp, #144]",
        "add sp, sp, #160",
        "ret", // to x30 where the next thread called thread_switch or thread_start
    )
}

/// First code of a new thread. thread_switch restored x19 = entry, hand it over as first argument
#[unsafe(naked)]
unsafe extern "C" fn thread_start() -> ! {
    naked_asm!("mov x0, x19", "b {run}", run = sym run_thread)
}

/// The main function for each thread
/// It is called by thread_start and runs the user-provided function
/// the ! is important here because run_thread never returns, it loops forever after the thread function finishes
extern "C" fn run_thread(entry: usize) -> ! {
    // spawn stored a fn() as a plain address in x19, turn it back into a function pointer
    let entry: fn() = unsafe { core::mem::transmute(entry) };
    entry();
    println!("thread {} finished, parking it", CURRENT.load(Ordering::Relaxed));
    loop {
        yield_now();
    }
}
