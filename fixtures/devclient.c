/* devclient: exercises OpenDevice/CloseDevice of a device loaded from
 * DEVS: (issue #629), against fixtures/testdev. Prints one line per step and
 * exits 0 when every step came out as expected. */
#include <exec/io.h>
#include <exec/ports.h>
#include <exec/devices.h>
#include <exec/errors.h>
#include <exec/execbase.h>
#include <exec/lists.h>
#include <proto/exec.h>
#include <stdio.h>

extern struct ExecBase *SysBase;
static int failures;

static void check(const char *what, int ok)
{
    printf("%s: %s\n", what, ok ? "ok" : "FAILED");
    if (!ok)
        failures++;
}

int main(void)
{
    struct MsgPort *port = CreateMsgPort();
    struct IOStdReq *a = (struct IOStdReq *)CreateIORequest(port, sizeof(struct IOStdReq));
    struct IOStdReq *b = (struct IOStdReq *)CreateIORequest(port, sizeof(struct IOStdReq));
    struct IOStdReq *c = (struct IOStdReq *)CreateIORequest(port, sizeof(struct IOStdReq));
    struct Library *dev;

    check("open unit 0 (loads test.device)", OpenDevice("test.device", 0, (struct IORequest *)a, 7) == 0);
    dev = (struct Library *)a->io_Device;
    check("io_Device is the device", dev && dev->lib_Node.ln_Type == NT_DEVICE);
    check("lib_Revision is the init marker", dev && dev->lib_Revision == 0xD00D);
    check("Open saw the flags", dev && *(ULONG *)((UBYTE *)dev + 40) == 7);
    check("it is on DeviceList", FindName(&SysBase->DeviceList, "test.device") == (struct Node *)dev);

    check("open unit 0 again", OpenDevice("test.device", 0, (struct IORequest *)b, 0) == 0);
    check("same base", b->io_Device == a->io_Device);
    check("lib_OpenCnt is 2", dev && dev->lib_OpenCnt == 2);

    check("unit 3 is refused", OpenDevice("test.device", 3, (struct IORequest *)c, 0) == IOERR_OPENFAIL);
    check("a refused open leaves io_Device NULL", c->io_Device == NULL);
    CloseDevice((struct IORequest *)c);

    CloseDevice((struct IORequest *)a);
    check("closed once: io_Device is -1", a->io_Device == (struct Device *)-1);
    check("still on DeviceList", FindName(&SysBase->DeviceList, "test.device") != NULL);
    CloseDevice((struct IORequest *)b);
    check("expunged after the last close", FindName(&SysBase->DeviceList, "test.device") == NULL);

    check("open by path loads it", OpenDevice("DEVS:test.device", 0, (struct IORequest *)a, 0) == 0);
    check("open by name finds the same device", OpenDevice("test.device", 0, (struct IORequest *)b, 0) == 0 && b->io_Device == a->io_Device);
    CloseDevice((struct IORequest *)a);
    CloseDevice((struct IORequest *)b);

    check("a second load works", OpenDevice("test.device", 0, (struct IORequest *)a, 0) == 0);
    CloseDevice((struct IORequest *)a);

    check("a device that is not there fails", OpenDevice("nonesuch.device", 0, (struct IORequest *)c, 0) == IOERR_OPENFAIL);

    DeleteIORequest((struct IORequest *)a);
    DeleteIORequest((struct IORequest *)b);
    DeleteIORequest((struct IORequest *)c);
    DeleteMsgPort(port);
    return failures ? 10 : 0;
}
