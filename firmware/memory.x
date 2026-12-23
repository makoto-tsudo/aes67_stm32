/* 末尾の256 KB（128 KBのセクター2つ）は設定の保存に使う。firmware/src/flash.rs を参照。 */
MEMORY
{
    FLASH : ORIGIN = 0x08000000, LENGTH = 1792K
    RAM   : ORIGIN = 0x24000000, LENGTH = 512K /* AXI SRAM */
}
