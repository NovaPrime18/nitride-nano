/* 512 KiB part, but the top 128 KiB is the NVS run log (see board.rs):
 *   0x0806_0000 .. 0x0808_0000
 * The code region therefore stops at 384 KiB, so the linker can never place
 * code or constants in a page the run log erases. */
MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 384K
  RAM   : ORIGIN = 0x20000000, LENGTH = 128K
}

_stack_start = ORIGIN(RAM) + LENGTH(RAM);

/* The NVS run log owns 0x0806_0000..0x0808_0000. This fails the link if the
 * code region ever grows into it. */
ASSERT(ORIGIN(FLASH) + LENGTH(FLASH) <= 0x08060000,
       "code region overlaps the NVS at 0x08060000");

