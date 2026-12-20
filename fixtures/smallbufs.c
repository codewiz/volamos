/* smallbufs: calls that take a buffer and its size, with a size too small to hold even the NUL
 * (issue #655). Each must fail and leave the byte after the buffer alone. Also the
 * CreateIORequest argument checks: a NULL port or a size under sizeof(struct Message) is NULL. */
#include <dos/dos.h>
#include <exec/io.h>
#include <exec/memory.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>

static char canary_buf[8];

static void check(const char *what, int failed)
{
    printf("%s: %s, canary %s\n", what, failed ? "failed" : "succeeded",
           canary_buf[0] == 0x55 ? "intact" : "OVERWRITTEN");
    canary_buf[0] = 0x55;
}

int main(void)
{
    BPTR lock = Lock("SYS:", SHARED_LOCK);
    struct MsgPort *port = CreateMsgPort();

    canary_buf[0] = 0x55; /* the first byte of a zero-size buffer: no NUL may land here */
    check("NameFromLock size 0", !NameFromLock(lock, canary_buf, 0));
    check("GetCurrentDirName size 0", !GetCurrentDirName(canary_buf, 0));
    check("GetCurrentDirName size -2147483647-1", !GetCurrentDirName(canary_buf, -2147483647 - 1));
    printf("CreateIORequest size 4: %s\n", CreateIORequest(port, 4) ? "block" : "NULL");
    printf("CreateIORequest NULL port: %s\n", CreateIORequest(NULL, 32) ? "block" : "NULL");
    printf("CreateIORequest size 32: %s\n", CreateIORequest(port, 32) ? "block" : "NULL");
    UnLock(lock);
    return 0;
}
