#include <stdio.h>
int initialized = 42;
int uninitialized;
static int calls;
struct pt { int x, y; } origin = { 1, 2 };
static int triple(int n)
{
    int r = n * 3;
    calls++;
    uninitialized += n;
    return r;
}
int main(void)
{
    int i, total = 0;
    for (i = 0; i < 3; i++)
        total += triple(i);
    printf("total=%d\n", total);
    return initialized - 42 + origin.x - 1 + calls - 3 + uninitialized - 3;
}
