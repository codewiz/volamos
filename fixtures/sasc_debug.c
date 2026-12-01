#include <stdio.h>
typedef int myint;
union u { int i; char c[4]; };
struct bits { unsigned a : 3; unsigned b : 5; signed int c : 8; };
enum color { RED, GREEN, BLUE };
struct rec {
    int arr[4];
    char name[8];
    myint m;
    union u un;
    struct bits bf;
    enum color col;
    int (*fn)(int);
    void *data;
    char **words;
};
int initialized = 42;
int uninitialized;
static int calls;
struct pt { int x, y; } origin = { 1, 2 };
struct bits fixed = { 5, 17, -3 };
static int triple(int n)
{
    static int seen;
    int r = n * 3;
    calls++;
    uninitialized += n;
    seen++;
    return r;
}
static int bump(int v) { return v + 1; }
static int scoped(int a)
{
    typedef int local_t;
    struct lt { int p, q; };
    local_t t = a;
    struct lt s;
    s.p = t;
    {
        int inner = a + 1;
        s.q = inner;
        calls += inner - inner;
    }
    return s.p + s.q - 2 * a - 1;
}
static int look(struct rec *r)
{
    return r->fn(r->m) - 8;
}
int main(void)
{
    int i, total = 0;
    struct rec rec;
    char *w[2];
    for (i = 0; i < 3; i++)
        total += triple(i);
    printf("total=%d\n", total);
    rec.arr[0] = 4; rec.arr[1] = 5; rec.arr[2] = 6; rec.arr[3] = 7;
    rec.name[0] = 'a'; rec.name[1] = 'b'; rec.name[2] = 0;
    rec.m = 7;
    rec.un.i = 0x01020304;
    rec.bf = fixed;
    rec.col = GREEN;
    rec.fn = bump;
    rec.data = &total;
    w[0] = "ab"; w[1] = "cd";
    rec.words = w;
    return initialized - 42 + origin.x - 1 + calls - 3 + uninitialized - 3
        + scoped(5) + look(&rec) + (rec.bf.b - 17) + (rec.bf.a - 5) + (fixed.c + 3);
}
