#include <stdio.h>

struct opaque;
union uopaque;
enum eopaque;

struct late;
struct late { int a; struct late *next; };

struct holder {
    struct opaque *o;
    union uopaque *u;
    enum eopaque *e;
    struct late *l;
};

struct opaque *gp;
struct holder gh;
struct late gl;

static int use(struct opaque *p)
{
    union uopaque *q;
    int after;
    q = 0;
    after = (p == 0) + (q == 0);
    return after;
}

int main(void)
{
    gl.a = 4;
    gh.l = &gl;
    printf("%d\n", use(gp));
    return 0;
}
