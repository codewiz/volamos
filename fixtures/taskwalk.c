/* taskwalk: where exec lists the tasks (issue #629).
 *
 * Guest code finds out whether a task still exists by walking ExecBase->TaskReady
 * and TaskWait, as ARI's server does for its clients (a task on neither, and not
 * ThisTask, is gone). A child blocked in Wait() must be on TaskWait with tc_State
 * TS_WAIT, one that is able to run on TaskReady with TS_READY, the running task on
 * neither with TS_RUN, and a task that has ended on neither list. Prints that,
 * which is what a real Kickstart 3.1 prints too.
 *
 * Built with m68k-amigaos-gcc by build_taskwalk.sh; the source is the truth, the
 * binary is committed so the tests need no toolchain. */
#include <stdio.h>
#include <string.h>
#include <exec/types.h>
#include <exec/execbase.h>
#include <exec/tasks.h>
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/exec.h>
#include <proto/dos.h>

extern struct ExecBase *SysBase;

static volatile LONG stop;
static volatile ULONG sleeper_bit;

static void sleeper(void)
{
    BYTE bit = AllocSignal(-1);
    sleeper_bit = bit;
    Wait(1UL << bit);
    FreeSignal(bit);
}

static void spinner(void)
{
    while (!stop)
        ;
}

static const char *where(struct Task *t)
{
    struct Node *n;
    if (t == SysBase->ThisTask) return "running";
    for (n = SysBase->TaskReady.lh_Head; n->ln_Succ; n = n->ln_Succ)
        if (n == &t->tc_Node) return "TaskReady";
    for (n = SysBase->TaskWait.lh_Head; n->ln_Succ; n = n->ln_Succ)
        if (n == &t->tc_Node) return "TaskWait";
    return "neither";
}

static void report(const char *label, struct Task *t)
{
    printf("%s: %s", label, where(t));
    if (t != SysBase->ThisTask || 1)
        printf(", state %d\n", (int)t->tc_State);
}

int main(void)
{
    struct Task *me = FindTask(NULL), *a, *b;

    CreateNewProcTags(NP_Entry, (ULONG)sleeper, NP_Name, (ULONG)"taskwalk sleeper",
                      NP_StackSize, 8192, TAG_DONE);
    CreateNewProcTags(NP_Entry, (ULONG)spinner, NP_Name, (ULONG)"taskwalk spinner",
                      NP_StackSize, 8192, TAG_DONE);
    Delay(10);                      /* the sleeper blocks, the spinner spins */
    a = FindTask("taskwalk sleeper");
    b = FindTask("taskwalk spinner");
    if (!a || !b) { printf("children not found\n"); return 20; }
    report("this task", me);
    report("sleeper", a);
    report("spinner", b);

    Signal(a, 1UL << sleeper_bit);
    stop = 1;
    Delay(10);                      /* both end */
    printf("after they end: sleeper %s, spinner %s\n",
           FindTask("taskwalk sleeper") ? "still listed" : "gone",
           FindTask("taskwalk spinner") ? "still listed" : "gone");
    return 0;
}
