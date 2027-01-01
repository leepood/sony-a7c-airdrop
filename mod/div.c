#include <stdint.h>

/* ARM EABI runtime helpers: Cortex-A5 has no hardware integer division.
 *
 * IMPORTANT: Under ARM RTABI, __aeabi_uidivmod returns quotient in r0 and
 * remainder in r1 (value_in_regs). Returning an 8-byte C struct under AAPCS
 * would instead expect a hidden sret pointer in r0 and segfault callers!
 */
__attribute__((used, visibility("hidden"), noinline))
uint32_t a7c_divmod32(uint32_t num, uint32_t den, uint32_t *rem)
{
    uint32_t q = 0;
    uint64_t r = 0;
    int i;
    if (!den) { if (rem) *rem = 0; return 0; }
    for (i = 0; i < 32; i++) {
        r = (r << 1) | ((num >> 31) & 1u);
        num <<= 1;
        q <<= 1;
        if (r >= den) { r -= den; q |= 1u; }
    }
    if (rem) *rem = (uint32_t)r;
    return q;
}

__attribute__((visibility("hidden")))
uint32_t __aeabi_uidiv(uint32_t num, uint32_t den)
{
    return a7c_divmod32(num, den, 0);
}

__attribute__((naked, visibility("hidden")))
void __aeabi_uidivmod(void)
{
    __asm__ volatile(
        "push {r2, r3, lr}\n"
        "sub  sp, sp, #4\n"
        "mov  r2, sp\n"
        "bl   a7c_divmod32\n"
        "ldr  r1, [sp]\n"
        "add  sp, sp, #4\n"
        "pop  {r2, r3, pc}\n"
    );
}
