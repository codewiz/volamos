/* publicports: AddPort/FindPort/RemPort, the rendezvous a server and its
 * clients use (issue #629's ARI server asks FindPort whether it is running).
 *
 * Adds two ports of the same name at different priorities and one of another
 * name, then reports what FindPort returns for each name, after RemPort of the
 * first, and for a name never added; a child process does the lookup too, as a
 * client would. The ports' addresses are not printed, only which port was found.
 *
 * Built with m68k-amigaos-gcc by build_publicports.sh; the source is the truth,
 * the binary is committed so the tests need no toolchain. */
#include <stdio.h>
#include <string.h>
#include <exec/types.h>
#include <exec/ports.h>
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/exec.h>
#include <proto/dos.h>

static struct MsgPort *low, *high, *other;
static struct Task *parent;
static ULONG done_bit;
static const char *child_saw = "?";

static const char *which(struct MsgPort *p)
{
    if (p == NULL) return "none";
    if (p == low) return "low";
    if (p == high) return "high";
    if (p == other) return "other";
    return "stranger";
}

static void client(void)
{
    Forbid();
    child_saw = which(FindPort("ports.test"));
    Permit();
    Signal(parent, 1UL << done_bit);
}

int main(void)
{
    struct MsgPort *found;
    struct Message probe;

    parent = FindTask(NULL);
    low = CreateMsgPort();
    high = CreateMsgPort();
    other = CreateMsgPort();
    done_bit = AllocSignal(-1);
    if (!low || !high || !other || (LONG)done_bit < 0) { printf("setup failed\n"); return 20; }

    low->mp_Node.ln_Name = "ports.test";   low->mp_Node.ln_Pri = 0;
    high->mp_Node.ln_Name = "ports.test";  high->mp_Node.ln_Pri = 50;
    other->mp_Node.ln_Name = "ports.other"; other->mp_Node.ln_Pri = 0;

    Forbid(); found = FindPort("ports.test"); Permit();
    printf("before AddPort: %s\n", which(found));

    AddPort(low);
    AddPort(high);
    AddPort(other);

    Forbid(); found = FindPort("ports.test"); Permit();
    printf("ports.test: %s\n", which(found));
    Forbid(); found = FindPort("ports.other"); Permit();
    printf("ports.other: %s\n", which(found));
    Forbid(); found = FindPort("Ports.Test"); Permit();
    printf("Ports.Test: %s\n", which(found));

    /* A port found by name is usable: PutMsg to it, GetMsg back. */
    memset(&probe, 0, sizeof probe);
    probe.mn_Node.ln_Type = NT_MESSAGE;
    probe.mn_Length = sizeof probe;
    Forbid(); found = FindPort("ports.other"); if (found) PutMsg(found, &probe); Permit();
    printf("message delivered: %s\n", GetMsg(other) == &probe ? "yes" : "no");

    if (CreateNewProcTags(NP_Entry, (ULONG)client, NP_Name, (ULONG)"publicports client",
                          NP_StackSize, 8192, TAG_DONE)) {
        Wait(1UL << done_bit);
        printf("another process finds: %s\n", child_saw);
    }

    RemPort(high);
    Forbid(); found = FindPort("ports.test"); Permit();
    printf("after RemPort(high): %s\n", which(found));
    RemPort(low);
    RemPort(other);
    Forbid(); found = FindPort("ports.test"); Permit();
    printf("after RemPort(low): %s\n", which(found));
    Forbid(); found = FindPort("ports.other"); Permit();
    printf("ports.other after RemPort: %s\n", which(found));

    FreeSignal(done_bit);
    DeleteMsgPort(low); DeleteMsgPort(high); DeleteMsgPort(other);
    return 0;
}
