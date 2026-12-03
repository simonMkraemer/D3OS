// Kernel heap for Vec, String, Box, ... on frames from the frame allocator
// Placeholder until both kernels go togehter ... then AArch64 uses the shared x86 KernelAllocator (memory/heap.rs)
// The heap frames lie in RAM that mmu.rs already maps read/write, so nothing has to be mapped here

use crate::frames::BumpFrameAllocator;
use crate::PAGE_SIZE;
use linked_list_allocator::LockedHeap;

// Same size as x86
const KERNEL_HEAP_PAGES: usize = 0x1000;

// Every Vec/String/Box in the kernel asks this allocator. Until `init` it has no memory,
// so an allocation before that fails (and panics)
#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// Give the heap its memory. Call once, after the switch to our own tables
/// Returns start address and size in bytes
pub fn init(frame_allocator: &mut BumpFrameAllocator) -> (usize, usize) {
    let start = frame_allocator.alloc(KERNEL_HEAP_PAGES);

    let size = KERNEL_HEAP_PAGES * PAGE_SIZE;

    unsafe {
        ALLOCATOR.lock().init(start as *mut u8, size)
    }

    (start, size)
}
