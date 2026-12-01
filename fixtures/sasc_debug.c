#include <stdio.h>
static int triple(int n)
{
    int r = n * 3;
    return r;
}
int main(void)
{
    int i, total = 0;
    for (i = 0; i < 3; i++)
        total += triple(i);
    printf("total=%d\n", total);
    return 0;
}
