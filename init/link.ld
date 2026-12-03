/* User program layout (OD40, SYSCALLS.md "User address space"): linked at 0x10000, one
 * page-aligned PT_LOAD per kind of memory so each gets its own permissions (R+X text,
 * R rodata, R+W data/bss); nothing is both writable and executable. */
OUTPUT_ARCH(riscv)
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FLAGS(5);   /* R X */
    rodata PT_LOAD FLAGS(4);   /* R   */
    data   PT_LOAD FLAGS(6);   /* R W */
    note   PT_NOTE FLAGS(4);   /* the ABI version the program was built against (AC1b) */
}

SECTIONS
{
    . = 0x10000;

    .text : ALIGN(4K) {
        *(.text._start)
        *(.text .text.*)
    } :text

    /* AC1b: the ABI version note (`abi::version`) opens the read-only segment, which is also a PT_NOTE of its own; KEEP survives --gc-sections. It comes first so
     * that a section the script does not name, placed after .rodata, is in the read-only segment only and never in the note's. */
    .note.sysabi : ALIGN(4K) { KEEP(*(.note.sysabi)) } :rodata :note

    .rodata : {
        *(.rodata .rodata.*)
        *(.srodata .srodata.*)
    } :rodata

    .data : ALIGN(4K) {
        *(.data .data.*)
        *(.sdata .sdata.*)
        *(.sbss .sbss.*)
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /DISCARD/ : { *(.eh_frame .eh_frame_hdr .comment .riscv.attributes) }
}
