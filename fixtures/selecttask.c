/* selecttask: WaitSelect lets other tasks run (issue #651). Needs --net=loopback.
 *
 * A child process (priority 4) waits in WaitSelect on a signal; the main task (priority 0)
 * only gets the CPU if WaitSelect parks the child, signals it, and the child wakes. Then
 * the child's WaitSelect times out while main sleeps, and a lone WaitSelect times out.
 * Prints what happened, in order, once both are done. */
#include <dos/dos.h>
#include <dos/dostags.h>
#include <exec/execbase.h>
#include <proto/dos.h>
#include <proto/exec.h>
#include <stdio.h>
#include <string.h>

extern struct ExecBase *SysBase;

struct tv {
    LONG sec, usec;
};

/* bsdsocket.library WaitSelect, LVO -126: D0 nfds, A0/A1/A2 sets, A3 timeout, D1 signals. */
static LONG wait_select(struct Library *base, LONG nfds, struct tv *timeout, ULONG *sigs)
{
    register LONG d0 __asm("d0") = nfds;
    register struct tv *a3 __asm("a3") = timeout;
    register ULONG *d1 __asm("d1") = sigs;
    register struct Library *a6 __asm("a6") = base;
    register void *a0 __asm("a0") = 0;
    register void *a1 __asm("a1") = 0;
    register void *a2 __asm("a2") = 0;
    __asm volatile("jsr -126(%%a6)"
                   : "+r"(d0), "+r"(a0), "+r"(a1)
                   : "r"(a2), "r"(a3), "r"(d1), "r"(a6)
                   : "cc", "memory");
    return d0;
}

/* Time now in 1/50 s, from DateStamp. */
static LONG ticks(void)
{
    struct DateStamp ds;

    DateStamp(&ds);
    return ds.ds_Minute * 3000 + ds.ds_Tick;
}

static char trace[512];
static volatile int done, waiting;
static struct Process *child_proc;

static void note(const char *s)
{
    strcat(trace, s);
    strcat(trace, "\n");
}

static void child(void)
{
    struct Library *sock = OpenLibrary("bsdsocket.library", 4);
    ULONG sigs = SIGBREAKF_CTRL_E;
    struct tv tv = {0, 200000};
    LONG rc, t0;

    if (!sock) {
        note("child: no bsdsocket.library");
        done = 1;
        return;
    }
    note("child: waiting for a signal");
    waiting = 1;
    rc = wait_select(sock, 0, NULL, &sigs);
    note(rc == 0 && (sigs & SIGBREAKF_CTRL_E) ? "child: woken by the signal" : "child: WRONG wake");
    /* After a wake by signal, a timed call waits its whole timeout (200 ms is 10 ticks)... */
    sigs = 0;
    t0 = ticks();
    rc = wait_select(sock, 0, &tv, &sigs);
    note(rc == 0 && ticks() - t0 >= 9 ? "child: timed out after its whole timeout"
                                        : "child: WRONG timeout result");
    /* ... and so does a Delay (5 ticks): no entry of the WaitSelect is left to cut it short. */
    t0 = ticks();
    Delay(5);
    note(ticks() - t0 >= 4 ? "child: Delay waited" : "child: WRONG Delay");
    CloseLibrary(sock);
    done = 1;
}

int main(void)
{
    struct Library *sock = OpenLibrary("bsdsocket.library", 4);
    struct tv tv = {0, 30000};
    LONG rc;

    if (!sock) {
        printf("no bsdsocket.library (run with --net=loopback)\n");
        return 20;
    }
    child_proc = CreateNewProcTags(NP_Entry, (ULONG)child, NP_Name, (ULONG) "selecttask child",
                                   NP_Priority, 4, TAG_END);
    if (!child_proc) {
        printf("no process\n");
        return 20;
    }
    /* The child is in WaitSelect before the signal is sent. */
    while (!waiting)
        Delay(1);
    Delay(2);
    note("main: ran while the child waits");
    Signal((struct Task *)child_proc, SIGBREAKF_CTRL_E);
    while (!done)
        Delay(1);
    rc = wait_select(sock, 0, &tv, NULL);
    note(rc == 0 ? "main: lone timeout" : "main: WRONG lone result");
    printf("%s", trace);
    CloseLibrary(sock);
    return 0;
}
