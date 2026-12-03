/*
 * Active AArch64 linker script.
 *
 * os/kernel/Makefile.toml invokes rust-lld with this script via -T when
 * building the AArch64 kernel image.
 */

ENTRY(aarch64_entry)

PHDRS {
    text PT_LOAD;
    data PT_LOAD;
    bss PT_LOAD;
}

SECTIONS {
    . = 0x40000000;

    ___KERNEL_DATA_START__ = .;

    .boot :
    {
        KEEP(*(.boot_header*))
        KEEP(*(.multiboot2_header))
    } :text

    /*
     * Page permissions (mmu.rs) are set per 4 KiB page, so code, constants and writable data
     * must never share a page: every section below starts and ends on a page boundary.
     */

    /* Code: read-only and executable */
    .text ALIGN (4K) :
    {
        ___TEXT_START__ = .;
        *(.text*)
        . = ALIGN(4K);
        ___TEXT_END__ = .;
    } :text

    /* Constants, string literals and unwind tables: read-only, not executable */
    .rodata ALIGN (4K) :
    {
        ___RODATA_START__ = .;
        *(.rodata*)
    } :text

    .eh_frame_hdr : {
        *(.eh_frame_hdr)
    } :text
    .eh_frame : {
        *(.eh_frame)
    } :text

    . = ALIGN(4K);
    ___RODATA_END__ = .;

    /* Writable data, including the boot stack in .bss: not executable */
   .bss ALIGN (4K) :
    {
      ___BSS_START__ = .;
      *(.bss*)
      ___BSS_END__ = .;
    } :bss

    .data ALIGN (4K) :
    {
        *(.data*)
    } :data
    ___KERNEL_DATA_END__ = .;
}
