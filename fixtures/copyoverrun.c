/* copyoverrun: CopyMem past the end of a heap block, which --sanitize must report as an
 * invalid write into the block's redzone (issue #655). */
#include <exec/memory.h>
#include <proto/exec.h>
#include <stdio.h>

int main(void)
{
    UBYTE *src = AllocMem(16, MEMF_CLEAR);
    UBYTE *dst = AllocMem(8, MEMF_CLEAR);

    if (!src || !dst)
        return 20;
    CopyMem(src, dst, 16); /* 8 bytes too many */
    printf("copied\n");
    FreeMem(dst, 8);
    FreeMem(src, 16);
    return 0;
}
