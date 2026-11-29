/*
 * gdbdemo: something for a debugger to hold on to (issue #444).
 *
 * A function to break in and return from, a data and a BSS variable to
 * print, a dos.library call made straight from main() to step over (its
 * return is performed by volamos, not by an RTS), and a printf() to step
 * over as well, which is 68k code all the way down to Write().
 *
 * Prints "starting" and "total=18 uninitialized=6", and returns 0.
 * Built with debug information by build_gdbdemo.sh.
 */

#include <proto/dos.h>
#include <stdio.h>

int initialized = 42;
int uninitialized;

static int triple(int n)
{
    uninitialized += n;
    return n * 3;
}

int main(void)
{
    int total = 0;

    PutStr("starting\n");
    for (int i = 1; i <= 3; i++) {
        total += triple(i);
    }
    printf("total=%d uninitialized=%d\n", total, uninitialized);
    return total == 18 ? 0 : 1;
}
