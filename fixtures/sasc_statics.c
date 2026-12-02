/* Module 1 of the sasc_statics fixture: an exported variable in BSS and
   statics in both data and BSS. Module 2 (sasc_statics2.c) has statics only. */
int e1;
static int z1;
static int d1 = 3;
extern int bump2(void);
int main(void)
{
    z1 += d1 + e1;
    return z1 + bump2() - 11;
}
