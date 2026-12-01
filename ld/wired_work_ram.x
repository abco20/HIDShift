/* ESP32-S3's 32 KiB D-cache uses the high half of 0x3fcf0000..0x3fd00000.
 * NOLOAD leaves this bank alone until the application has configured cache.
 */
SECTIONS
{
  .wired_work_ram 0x3fcf0000 (NOLOAD) : ALIGN(16)
  {
    *(.wired_work_ram .wired_work_ram.*)
  }
}
ASSERT(SIZEOF(.wired_work_ram) <= 0x8000, "Wired work RAM overlaps ESP32-S3 D-cache");
ASSERT(SIZEOF(.wired_work_ram) == 0 || SIZEOF(.stack) >= 0xa000,
       "dual-S3 needs at least 40 KiB ProCpu main stack");
