#include <stdio.h>

union u {
    struct { int a; int b; } s;
    long whole;
    union { char c1; short s1; } in;
};

struct outer {
    int tag;
    union {
        struct { short lo; short hi; } w;
        long l;
    } v;
    struct { int x; int y; } pt;
    enum { OFF, ON } state;
    int tail;
};

union u gu;
struct outer go;

int main(void)
{
    union u lu;
    struct outer lo;
    int last;
    lu.whole = 0x00010002;
    lu.s.b = 3;
    lo.tag = 1;
    lo.v.l = 0x00030004;
    lo.pt.x = 5;
    lo.pt.y = 6;
    lo.state = ON;
    lo.tail = 9;
    gu.whole = 7;
    go.tag = lu.whole + lo.v.l;
    last = lo.pt.x;
    printf("%ld %d\n", lu.whole, last);
    return 0;
}
