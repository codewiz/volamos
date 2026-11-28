/* keymapprobe.c: records keymap.library's MapRawKey, MapANSI and the
 * default keymap AskKeyMapDefault returns, for comparing volamos with
 * real Kickstart (issue #462). One line per case:
 *   <label> <actual> <hex bytes written>
 * The buffer is prefilled with 0xEE so writes past "actual" show up.
 *
 * Build: see build.sh. Run it on a real Kickstart 3.1 before any SetMap,
 * so the ROM's default keymap is in force, with its output redirected
 * or named as its one argument; the result is
 * crates/volamos-core/tests/data/keymap-ks31.txt.
 *
 * The "k" and "d" lines use the same labels and cases as
 * tools/rawkeyprobe, so the two outputs can be diffed directly. */
#include <exec/types.h>
#include <devices/inputevent.h>
#include <devices/keymap.h>
#include <proto/exec.h>
#include <proto/keymap.h>
#include <exec/io.h>
#include <devices/conunit.h>
#include <proto/console.h>
#include <stdio.h>
#include <string.h>

struct Library *KeymapBase;
struct Device *ConsoleDevice;

static UBYTE buf[64];

static void show(const char *label, LONG actual, int dumplen)
{
    int i;
    printf("%s %ld", label, (long)actual);
    for (i = 0; i < dumplen; i++)
        printf(" %02x", buf[i]);
    printf("\n");
    fflush(stdout);
}

static void key(struct InputEvent *ie, UBYTE cls, UWORD code, UWORD qual)
{
    memset(ie, 0, sizeof(*ie));
    ie->ie_Class = cls;
    ie->ie_Code = code;
    ie->ie_Qualifier = qual;
}

static LONG maprawkey(struct InputEvent *ie, LONG len, struct KeyMap *km)
{
    memset(buf, 0xEE, sizeof(buf));
    return MapRawKey(ie, (STRPTR)buf, len, km);
}

/* RawKeyConvert's result for the same event, compared with MapRawKey's
 * in buf: counts the cases that differ, printing each. */
static UBYTE buf2[64];

static int rkc_differs(const char *label, struct InputEvent *ie, LONG n)
{
    LONG m;
    memset(buf2, 0xEE, sizeof(buf2));
    m = RawKeyConvert(ie, (STRPTR)buf2, sizeof(buf2), NULL);
    if (m == n && (n <= 0 || memcmp(buf, buf2, n) == 0))
        return 0;
    printf("rkc-diff %s %ld %ld\n", label, (long)n, (long)m);
    return 1;
}

static LONG mapansi(const char *s, LONG count, LONG pairs)
{
    memset(buf, 0xEE, sizeof(buf));
    return MapANSI((STRPTR)s, count, (STRPTR)buf, pairs, NULL);
}

static void dumpbytes(const char *label, const UBYTE *p, int n)
{
    int i;
    printf("%s %08lx", label, (unsigned long)p);
    for (i = 0; i < n; i++)
        printf(" %02x", p[i]);
    printf("\n");
}

int main(int argc, char **argv)
{
    static const UWORD quals[] = {
        0,
        IEQUALIFIER_LSHIFT,
        IEQUALIFIER_RSHIFT,
        IEQUALIFIER_CAPSLOCK,
        IEQUALIFIER_CONTROL,
        IEQUALIFIER_LSHIFT | IEQUALIFIER_CAPSLOCK,
        IEQUALIFIER_LSHIFT | IEQUALIFIER_CONTROL,
        IEQUALIFIER_CAPSLOCK | IEQUALIFIER_CONTROL,
        IEQUALIFIER_LALT,
        IEQUALIFIER_LALT | IEQUALIFIER_LSHIFT,
        IEQUALIFIER_LCOMMAND,
        IEQUALIFIER_NUMERICPAD,
        IEQUALIFIER_REPEAT,
        IEQUALIFIER_RALT,
        IEQUALIFIER_RALT | IEQUALIFIER_LSHIFT,
        IEQUALIFIER_RCOMMAND,
        IEQUALIFIER_REPEAT | IEQUALIFIER_LSHIFT,
        IEQUALIFIER_REPEAT | IEQUALIFIER_CONTROL,
        IEQUALIFIER_REPEAT | IEQUALIFIER_CAPSLOCK,
        IEQUALIFIER_REPEAT | IEQUALIFIER_LSHIFT | IEQUALIFIER_CONTROL,
        /* Beyond rawkeyprobe: the combinations console.rs never measured. */
        IEQUALIFIER_LALT | IEQUALIFIER_CONTROL,
        IEQUALIFIER_LALT | IEQUALIFIER_CAPSLOCK,
        IEQUALIFIER_LALT | IEQUALIFIER_LSHIFT | IEQUALIFIER_CONTROL,
        IEQUALIFIER_LALT | IEQUALIFIER_CAPSLOCK | IEQUALIFIER_CONTROL,
        IEQUALIFIER_LALT | IEQUALIFIER_REPEAT,
    };
    static const UWORD deadquals[] = {
        0,
        IEQUALIFIER_LSHIFT,
        IEQUALIFIER_CAPSLOCK,
        IEQUALIFIER_CONTROL,
        IEQUALIFIER_LALT,
        IEQUALIFIER_LSHIFT | IEQUALIFIER_CONTROL,
        IEQUALIFIER_LALT | IEQUALIFIER_LSHIFT,
        IEQUALIFIER_REPEAT,
        IEQUALIFIER_LCOMMAND,
    };
    struct KeyMap *km;
    struct IOStdReq ior;
    unsigned same = 0, differ = 0;
    struct InputEvent e1, e2;
    char label[40];
    char s[8];
    unsigned q, code, dk, i;
    LONG n;

    /* An optional output file, for runs without a redirecting shell. */
    if (argc > 1 && !freopen(argv[1], "w", stdout))
        return 20;

    KeymapBase = OpenLibrary((STRPTR)"keymap.library", 0);
    if (!KeymapBase) {
        printf("open failed\n");
        return 20;
    }
    printf("open ok version=%d.%d\n", KeymapBase->lib_Version, KeymapBase->lib_Revision);

    /* The default keymap, raw: types, entries, capsable, repeatable, and
     * 96 bytes at every entry a string or dead type makes a pointer. */
    km = AskKeyMapDefault();
    dumpbytes("lotypes", km->km_LoKeyMapTypes, 64);
    dumpbytes("hitypes", km->km_HiKeyMapTypes, 64);
    dumpbytes("locaps", km->km_LoCapsable, 8);
    dumpbytes("hicaps", km->km_HiCapsable, 8);
    dumpbytes("lorept", km->km_LoRepeatable, 8);
    dumpbytes("hirept", km->km_HiRepeatable, 8);
    for (code = 0; code < 0x80; code++) {
        UBYTE type = code < 0x40 ? km->km_LoKeyMapTypes[code] : km->km_HiKeyMapTypes[code - 0x40];
        ULONG entry = code < 0x40 ? km->km_LoKeyMap[code] : km->km_HiKeyMap[code - 0x40];
        sprintf(label, "map%02x/t%02x", code, type);
        if (type & (KCF_STRING | KCF_DEAD))
            dumpbytes(label, (const UBYTE *)entry, 96);
        else
            printf("%s %08lx\n", label, (unsigned long)entry);
    }

    /* Every raw code under every qualifier set. */
    for (q = 0; q < sizeof(quals) / sizeof(quals[0]); q++) {
        for (code = 0; code < 0x80; code++) {
            key(&e1, IECLASS_RAWKEY, code, quals[q]);
            n = maprawkey(&e1, sizeof(buf), NULL);
            sprintf(label, "k%02x/q%04x", code, quals[q]);
            show(label, n, n > 0 ? n : 0);
        }
    }

    /* A dead key (Alt+F/G/H/J/K) as ie_Prev1DownCode/Qual, then every
     * raw code under each of deadquals. */
    for (dk = 0x23; dk <= 0x27; dk++) {
        for (q = 0; q < sizeof(deadquals) / sizeof(deadquals[0]); q++) {
            for (code = 0; code < 0x80; code++) {
                key(&e1, IECLASS_RAWKEY, code, deadquals[q]);
                e1.ie_position.ie_dead.ie_prev1DownCode = dk;
                e1.ie_position.ie_dead.ie_prev1DownQual = IEQUALIFIER_LALT;
                n = maprawkey(&e1, sizeof(buf), NULL);
                sprintf(label, "d%02x/k%02x/q%04x", dk, code, deadquals[q]);
                show(label, n, n > 0 ? n : 0);
            }
        }
    }

    /* The dead key's own qualifier varied: before 'e'. */
    for (q = 0; q < sizeof(quals) / sizeof(quals[0]); q++) {
        key(&e1, IECLASS_RAWKEY, 0x12, 0);
        e1.ie_position.ie_dead.ie_prev1DownCode = 0x23;
        e1.ie_position.ie_dead.ie_prev1DownQual = quals[q];
        sprintf(label, "dq%04x-d23-e", quals[q]);
        show(label, maprawkey(&e1, sizeof(buf), NULL), 4);
    }
    /* Only ie_Prev2 set, and both. */
    key(&e1, IECLASS_RAWKEY, 0x12, 0);
    e1.ie_position.ie_dead.ie_prev2DownCode = 0x23;
    e1.ie_position.ie_dead.ie_prev2DownQual = IEQUALIFIER_LALT;
    show("prev2-d23-e", maprawkey(&e1, sizeof(buf), NULL), 4);
    e1.ie_position.ie_dead.ie_prev1DownCode = 0x24;
    e1.ie_position.ie_dead.ie_prev1DownQual = IEQUALIFIER_LALT;
    show("prev2-d23-prev1-d24-e", maprawkey(&e1, sizeof(buf), NULL), 4);

    /* ie_Code above 0xFF, key-up, other classes, subclass. */
    key(&e1, IECLASS_RAWKEY, 0x0120, 0);
    show("hi0120", maprawkey(&e1, sizeof(buf), NULL), 4);
    key(&e1, IECLASS_RAWKEY, 0x20 | IECODE_UP_PREFIX, 0);
    show("up-a", maprawkey(&e1, sizeof(buf), NULL), 4);
    key(&e1, IECLASS_NULL, 0x20, 0);
    show("null-a", maprawkey(&e1, sizeof(buf), NULL), 4);
    key(&e1, IECLASS_RAWKEY, 0x20, 0);
    e1.ie_SubClass = 5;
    show("subclass-a", maprawkey(&e1, sizeof(buf), NULL), 4);

    /* "The event list is not traversed." */
    key(&e1, IECLASS_RAWKEY, 0x20, 0);
    key(&e2, IECLASS_RAWKEY, 0x35, 0);
    e1.ie_NextEvent = &e2;
    show("chain-a-b", maprawkey(&e1, sizeof(buf), NULL), 4);
    key(&e1, IECLASS_RAWKEY, 0x20 | IECODE_UP_PREFIX, 0);
    e1.ie_NextEvent = &e2;
    show("chain-up-b", maprawkey(&e1, sizeof(buf), NULL), 4);

    /* Capacity. */
    key(&e1, IECLASS_RAWKEY, 0x20, 0);
    show("len0-a", maprawkey(&e1, 0, NULL), 4);
    show("len1-a", maprawkey(&e1, 1, NULL), 4);
    show("lenneg-a", maprawkey(&e1, -1, NULL), 4);
    key(&e1, IECLASS_RAWKEY, 0x50, 0);
    show("len1-f1", maprawkey(&e1, 1, NULL), 4);
    show("len2-f1", maprawkey(&e1, 2, NULL), 4);
    show("len3-f1", maprawkey(&e1, 3, NULL), 4);

    /* The default keymap passed explicitly. */
    key(&e1, IECLASS_RAWKEY, 0x20, IEQUALIFIER_LSHIFT);
    show("explicit-A", maprawkey(&e1, sizeof(buf), km), 4);

    /* MapANSI: every single byte, room for 3 pairs. */
    for (code = 0; code < 0x100; code++) {
        s[0] = code;
        n = mapansi(s, 1, 3);
        sprintf(label, "a%02x", code);
        show(label, n, n > 0 ? 2 * n : 0);
    }
    /* Strings, counts and capacity. */
    show("a-abc", mapansi("abc", 3, 8), 8);
    show("a-abc-count2", mapansi("abc", 2, 8), 8);
    show("a-abc-count0", mapansi("abc", 0, 8), 8);
    show("a-abc-len2", mapansi("abc", 3, 2), 8);
    show("a-abc-len0", mapansi("abc", 3, 0), 8);
    show("a-e9-len1", mapansi("\xe9", 1, 1), 8);
    show("a-e9x-len3", mapansi("\xe9x", 2, 3), 8);
    show("a-xe9-len2", mapansi("x\xe9", 2, 2), 8);
    show("a-a-nul-b", mapansi("a\0b", 3, 8), 8);
    show("a-csi", mapansi("\x9b" "A", 2, 8), 8);
    show("a-esc-bracket-A", mapansi("\x1b[A", 3, 8), 8);
    show("a-crlf", mapansi("\r\n", 2, 8), 8);
    show("a-unmappable-mid", mapansi("a\x80" "b", 3, 8), 8);

    /* RawKeyConvert against MapRawKey over every key event above. */
    memset(&ior, 0, sizeof(ior));
    if (OpenDevice((STRPTR)"console.device", CONU_LIBRARY, (struct IORequest *)&ior, 0) == 0) {
        ConsoleDevice = ior.io_Device;
        for (q = 0; q < sizeof(quals) / sizeof(quals[0]); q++) {
            for (code = 0; code < 0x80; code++) {
                key(&e1, IECLASS_RAWKEY, code, quals[q]);
                n = maprawkey(&e1, sizeof(buf), NULL);
                sprintf(label, "k%02x/q%04x", code, quals[q]);
                if (rkc_differs(label, &e1, n)) differ++; else same++;
            }
        }
        for (dk = 0x23; dk <= 0x27; dk++) {
            for (q = 0; q < sizeof(deadquals) / sizeof(deadquals[0]); q++) {
                for (code = 0; code < 0x80; code++) {
                    key(&e1, IECLASS_RAWKEY, code, deadquals[q]);
                    e1.ie_position.ie_dead.ie_prev1DownCode = dk;
                    e1.ie_position.ie_dead.ie_prev1DownQual = IEQUALIFIER_LALT;
                    n = maprawkey(&e1, sizeof(buf), NULL);
                    sprintf(label, "d%02x/k%02x/q%04x", dk, code, deadquals[q]);
                    if (rkc_differs(label, &e1, n)) differ++; else same++;
                }
            }
        }
        for (q = 0; q < sizeof(quals) / sizeof(quals[0]); q++) {
            key(&e1, IECLASS_RAWKEY, 0x12, 0);
            e1.ie_position.ie_dead.ie_prev1DownCode = 0x23;
            e1.ie_position.ie_dead.ie_prev1DownQual = quals[q];
            n = maprawkey(&e1, sizeof(buf), NULL);
            sprintf(label, "dq%04x-d23-e", quals[q]);
            if (rkc_differs(label, &e1, n)) differ++; else same++;
        }
        printf("rkc-same %u rkc-differ %u\n", same, differ);
        CloseDevice((struct IORequest *)&ior);
    } else {
        printf("console open failed\n");
    }

    CloseLibrary(KeymapBase);
    printf("done\n");
    return 0;
}
