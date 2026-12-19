/* devio: I/O to a device loaded from DEVS: (issue #629), against
 * fixtures/testdev: DoIO and SendIO of commands the device completes at once,
 * keeps (CMD_HOLD) and replies later, aborts, and a DoIO that blocks until
 * another process releases it. Prints one line per check; exits 0 when every
 * check passed. */
#include <dos/dostags.h>
#include <exec/errors.h>
#include <exec/io.h>
#include <exec/ports.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>

#define CMD_ECHO 100
#define CMD_HOLD 101
#define CMD_RELEASE 102
#define CMD_REPLYNOW 103

static int failures;

static void check(const char *what, int ok)
{
    printf("%s: %s\n", what, ok ? "ok" : "FAILED");
    if (!ok)
        failures++;
}

static struct MsgPort *new_port(void)
{
    return CreateMsgPort();
}

static struct IOStdReq *new_req(struct MsgPort *port, UWORD command)
{
    struct IOStdReq *io = (struct IOStdReq *)CreateIORequest(port, sizeof(struct IOStdReq));
    if (io) {
        if (OpenDevice("test.device", 0, (struct IORequest *)io, 0) != 0) {
            DeleteIORequest((struct IORequest *)io);
            return NULL;
        }
        io->io_Command = command;
    }
    return io;
}

/* The second process: waits a moment, then releases whatever is held. */
static struct IOStdReq *child_release;
static volatile int child_done;

static void child(void)
{
    Delay(5);
    DoIO((struct IORequest *)child_release);
    child_done = 1;
}

int main(void)
{
    struct MsgPort *port = new_port();
    struct IOStdReq *a = new_req(port, CMD_ECHO);
    struct IOStdReq *b = new_req(port, CMD_HOLD);
    struct IOStdReq *c = new_req(port, CMD_RELEASE);
    struct IOStdReq *bad = new_req(port, 999);
    struct IOStdReq *now = new_req(port, CMD_REPLYNOW);
    struct MsgPort *cport = new_port();
    struct IOStdReq *crel = new_req(cport, CMD_RELEASE);

    if (!a || !b || !c || !bad || !now || !crel) {
        printf("setup failed\n");
        return 20;
    }

    /* DoIO of a command the device completes inline: no reply, quick stays set. */
    a->io_Length = 123;
    a->io_Actual = 0;
    check("DoIO echo returns 0", DoIO((struct IORequest *)a) == 0);
    check("DoIO echo: io_Actual", a->io_Actual == 123);
    check("DoIO echo: no message on the port", GetMsg(port) == NULL);

    /* SendIO of the same: the device replies at once. */
    a->io_Length = 7;
    SendIO((struct IORequest *)a);
    check("SendIO echo: CheckIO says done", CheckIO((struct IORequest *)a) != NULL);
    check("SendIO echo: WaitIO returns 0", WaitIO((struct IORequest *)a) == 0);
    check("SendIO echo: io_Actual", a->io_Actual == 7);

    /* A kept request: not done until released, then replied. */
    SendIO((struct IORequest *)b);
    check("held request is not done", CheckIO((struct IORequest *)b) == NULL);
    check("DoIO release returns 0", DoIO((struct IORequest *)c) == 0);
    check("released request is done", CheckIO((struct IORequest *)b) != NULL);
    check("WaitIO of the released request", WaitIO((struct IORequest *)b) == 0);

    /* AbortIO of a kept request replies it IOERR_ABORTED. */
    SendIO((struct IORequest *)b);
    AbortIO((struct IORequest *)b);
    check("WaitIO after AbortIO is IOERR_ABORTED", WaitIO((struct IORequest *)b) == IOERR_ABORTED);

    /* A device that replies inside BeginIO although the DoIO was not asked to
     * wait: the call must not consume the port's signal, which an earlier
     * reply (still on the port) is also owed. */
    a->io_Length = 1;
    SendIO((struct IORequest *)a);
    check("DoIO of an inline-replied request returns 0", DoIO((struct IORequest *)now) == 0);
    check("the earlier reply's signal is still set", (SetSignal(0, 0) & (1UL << port->mp_SigBit)) != 0);
    check("WaitIO of the earlier request", WaitIO((struct IORequest *)a) == 0);
    check("nothing is left on the port", GetMsg(port) == NULL);

    /* A command the device does not know. */
    check("unknown command is IOERR_NOCMD", DoIO((struct IORequest *)bad) == IOERR_NOCMD);

    /* A DoIO that blocks until another process releases it. */
    child_release = crel;
    if (CreateNewProcTags(NP_Entry, (ULONG)child, NP_Name, (ULONG) "devio child", TAG_END)) {
        check("blocking DoIO is released by another process", DoIO((struct IORequest *)b) == 0);
        while (!child_done)
            Delay(1);
        check("the other process finished", child_done == 1);
    } else
        check("CreateNewProc", 0);

    CloseDevice((struct IORequest *)a);
    CloseDevice((struct IORequest *)b);
    CloseDevice((struct IORequest *)c);
    CloseDevice((struct IORequest *)bad);
    CloseDevice((struct IORequest *)now);
    CloseDevice((struct IORequest *)crel);
    return failures ? 10 : 0;
}
