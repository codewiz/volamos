/* clockdelay: what a guest sees of time while it waits (issue #629).
 *
 * Reads timer.device's E-clock around Delay() and reports how long each wait took
 * by that clock, rounded to 50 ms; a second process waits in between, so the order
 * its waits end in is the scheduler's. Under --clock-mhz the E-clock is emulated
 * time and the waits cost the host nothing: the same output, with no real delay.
 * `exact` prints the raw E-clock ticks of one Delay(50), which --clock-mhz makes
 * identical from run to run.
 *
 * Built with m68k-amigaos-gcc by build_clockdelay.sh; the source is the truth,
 * the binary is committed so the tests need no toolchain. */
#include <stdio.h>
#include <string.h>
#include <exec/types.h>
#include <devices/timer.h>
#include <dos/dos.h>
#include <dos/dostags.h>
#include <proto/exec.h>
#include <proto/dos.h>
#include <proto/timer.h>

struct Device *TimerBase;
static ULONG efreq;

static unsigned long long eclock(void)
{
    struct EClockVal ev;
    efreq = ReadEClock(&ev);
    return ((unsigned long long)ev.ev_hi << 32) | ev.ev_lo;
}

/* Milliseconds from `from` to now, rounded to the nearest 50. */
static unsigned long since_ms(unsigned long long from)
{
    unsigned long long ticks = eclock() - from;
    unsigned long ms = (unsigned long)(ticks * 1000 / efreq);
    return (ms + 25) / 50 * 50;
}

static unsigned long long t0;
static struct Task *parent;
static ULONG done_bit;

static void child(void)
{
    Delay(25);                                   /* 500 ms */
    printf("child awake at %lu ms\n", since_ms(t0));
    Delay(50);                                   /* 1000 ms more */
    printf("child done at %lu ms\n", since_ms(t0));
    Signal(parent, 1UL << done_bit);
}

int main(int argc, char **argv)
{
    struct timerequest *tr;
    struct MsgPort *port = CreateMsgPort();
    unsigned long long start;

    if (!port || !(tr = CreateIORequest(port, sizeof *tr)) ||
        OpenDevice("timer.device", UNIT_ECLOCK, (struct IORequest *)tr, 0)) {
        printf("no timer.device\n");
        return 20;
    }
    TimerBase = tr->tr_node.io_Device;

    if (argc > 1 && !strcmp(argv[1], "exact")) {
        start = eclock();
        Delay(50);
        printf("Delay(50) took %llu ticks of %lu Hz\n", eclock() - start, efreq);
        return 0;
    }

    parent = FindTask(NULL);
    done_bit = AllocSignal(-1);
    t0 = start = eclock();
    printf("E-clock %lu Hz\n", efreq);
    if (!CreateNewProcTags(NP_Entry, (ULONG)child, NP_Name, (ULONG)"clockdelay child",
                           NP_StackSize, 8192, TAG_DONE)) {
        printf("no child\n");
        return 20;
    }
    Delay(50);                                   /* 1000 ms */
    printf("main awake at %lu ms\n", since_ms(t0));
    Wait(1UL << done_bit);
    printf("all done at %lu ms\n", since_ms(t0));
    Delay(100);                                  /* 2000 ms */
    printf("after Delay(100): %lu ms\n", since_ms(t0));
    CloseDevice((struct IORequest *)tr);
    return 0;
}
