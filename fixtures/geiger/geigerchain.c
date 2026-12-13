/*
 * geigerchain, known call chains for proving Geiger's call stacks.
 *
 *      Geiger CALLS=8 OUT=chain.prof geigerchain [N=n]
 *
 * Two chains end in the same leaf and do the same work in it:
 *
 *      main -> chain_outer_a -> chain_mid -> chain_leaf
 *      main -> chain_outer_b -> chain_leaf
 *
 * so the samples in chain_leaf must split about evenly between the two, and
 * every one of them must carry exactly its own chain.  geiger-report checks
 * that with --expect-stack.  Built with frame pointers and without inlining
 * (see the Makefile), or there would be no chain to walk.
 *
 * SPDX-License-Identifier: MIT
 */

#include <exec/types.h>
#include <dos/dos.h>
#include <proto/exec.h>
#include <proto/dos.h>

/* GCC must not inline the chain away; vbcc does not inline at -O1. */
#ifdef __GNUC__
#define NOINLINE __attribute__((noinline))
#else
#define NOINLINE
#endif

volatile ULONG chain_sink;

NOINLINE void chain_leaf(ULONG n)
{
ULONG i;

    for (i = 0UL; i < n; i++)
    {
        chain_sink += i ^ (chain_sink >> 3);
    }
}

NOINLINE void chain_mid(ULONG n)
{
    chain_leaf(n);
    chain_sink++;       /* not a tail call: the frame must stay */
}

NOINLINE void chain_outer_a(ULONG n)
{
    chain_mid(n);
    chain_sink++;
}

NOINLINE void chain_outer_b(ULONG n)
{
    chain_leaf(n);
    chain_sink++;
}

int main(void)
{
LONG           opt[1] = { 0 };
struct RDArgs *rd = ReadArgs((STRPTR)"N/K/N", opt, NULL);
ULONG          n = 200000UL, rounds;

    if (rd == NULL)
    {
        PrintFault(IoErr(), (STRPTR)"geigerchain");
        return(RETURN_ERROR);
    }
    if (opt[0] != 0L)
    {
    LONG given = *(LONG *)opt[0];

        /* A negative N would wrap to four billion turns of a loop nothing
           could stop; past fifty million the run is minutes on a 68000. */
        if (given < 1L || given > 50000000L)
        {
            Printf((STRPTR)"geigerchain: N must be 1 to 50000000\n");
            FreeArgs(rd);
            return(RETURN_ERROR);
        }
        n = (ULONG)given;
    }
    FreeArgs(rd);
    /* Interleaved, so a slow start or a busy moment lands on both chains. */
    for (rounds = 0UL; rounds < 20UL; rounds++)
    {
        if ((SetSignal(0UL, SIGBREAKF_CTRL_C) & SIGBREAKF_CTRL_C) != 0UL)
        {
            PrintFault(ERROR_BREAK, (STRPTR)"geigerchain");
            return(RETURN_WARN);
        }
        chain_outer_a(n);
        chain_outer_b(n);
    }
    Printf((STRPTR)"geigerchain: %lu rounds of %lu\n", rounds, n);
    return(0);
}
