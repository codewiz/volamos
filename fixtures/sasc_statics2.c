/* Module 2 of the sasc_statics fixture: file-scope statics and nothing
   exported, so no symbol says where its data and BSS are. */
static int z2;
static int d2 = 7;
int bump2(void)
{
    z2++;
    return d2 + z2;
}
