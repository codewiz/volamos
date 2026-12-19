/* ahihost: the host side of an AHI audio driver, as ahi.device and ARI's server
 * are for `DEVS:AHI/volamos.audio` (issue #629).
 *
 * Reads the audio mode file the driver comes with, opens the driver, asks it what
 * it is, allocates it, and plays half a second through it: the driver's task
 * calls this program's player hook, pre-timer, mixer hook and post-timer once per
 * pass, and the mixer writes a known pattern (the pre-timer asks for the third
 * pass to be skipped, which must come out silent). Then it stops and frees the
 * driver, and a second allocation made while the first is held is refused.
 *
 * Built with m68k-amigaos-gcc by build_ahihost.sh; the source is the truth, the
 * binary is committed so the tests need no toolchain. Run with --audio-wav:
 * the WAV file holds the pattern. */
#include <stdio.h>
#include <string.h>
#include <exec/types.h>
#include <exec/memory.h>
#include <dos/dos.h>
#include <dos/dosextens.h>
#include <utility/hooks.h>
#include <devices/ahi.h>
#include <libraries/ahi_sub.h>
#include <proto/exec.h>
#include <proto/dos.h>

struct Library *AHIsubBase;
#define AHI_SUB_BASE_NAME AHIsubBase
#include <proto/ahi_sub.h>

/* ---- the hooks: entered with a0 = hook, a2 = ahiac, a1 = message ---------- */

static int mono;   /* "mono" on the command line: a 16-bit mono mix, as stock AHI asks for */
static ULONG player_calls, pre_calls, mixer_calls, post_calls, frame_counter;
static ULONG skipped_pass_seen;

#define SKIPPED_PASS 2          /* the pre-timer asks to skip the third pass */

void player_c(struct Hook *h, struct AHIAudioCtrlDrv *ac, APTR msg)
{
    player_calls++;
}

/* The mixer hook writes 16-bit stereo: left i*97 % 20001 - 10000, right the
 * negative of it, for the frame number i counted over the whole run. */
void mixer_c(struct Hook *h, struct AHIAudioCtrlDrv *ac, WORD *buf)
{
    ULONG n = ac->ahiac_BuffSamples, i;
    mixer_calls++;
    for (i = 0; i < n; i++) {
        WORD l = (WORD)(((frame_counter * 97UL) % 20001UL) - 10000L);
        if (mono) {
            buf[i] = l;
        } else {
            buf[2 * i] = l;
            buf[2 * i + 1] = (WORD)-l;
        }
        frame_counter++;
    }
}

/* Called with a2 = ahiac; the answer, TRUE to skip the mix, is in d0. */
ULONG pretimer_c(struct AHIAudioCtrlDrv *ac)
{
    ULONG skip = pre_calls == SKIPPED_PASS;
    pre_calls++;
    if (skip) {
        /* The skipped pass is not mixed, so its frames are not counted by the
         * mixer: the pattern carries on where it left off, as a real mixer's
         * would. */
        skipped_pass_seen = 1;
    }
    return skip;
}

void posttimer_c(struct AHIAudioCtrlDrv *ac)
{
    post_calls++;
}

__asm__(
    "       .text\n"
    "       .even\n"
    "       .globl  _player_entry\n"
    "_player_entry:\n"
    "       movem.l d2-d7/a2-a6,-(sp)\n"
    "       move.l  a1,-(sp)\n"
    "       move.l  a2,-(sp)\n"
    "       move.l  a0,-(sp)\n"
    "       jsr     _player_c\n"
    "       lea     12(sp),sp\n"
    "       movem.l (sp)+,d2-d7/a2-a6\n"
    "       rts\n"
    "       .globl  _mixer_entry\n"
    "_mixer_entry:\n"
    "       movem.l d0-d7/a0-a6,-(sp)\n"
    "       move.l  a1,-(sp)\n"
    "       move.l  a2,-(sp)\n"
    "       move.l  a0,-(sp)\n"
    "       jsr     _mixer_c\n"
    "       lea     12(sp),sp\n"
    "       movem.l (sp)+,d0-d7/a0-a6\n"
    "       rts\n"
    "       .globl  _pretimer_entry\n"
    "_pretimer_entry:\n"
    "       movem.l d1-d7/a0-a6,-(sp)\n"
    "       move.l  a2,-(sp)\n"
    "       jsr     _pretimer_c\n"
    "       addq.l  #4,sp\n"
    "       movem.l (sp)+,d1-d7/a0-a6\n"
    "       rts\n"
    "       .globl  _posttimer_entry\n"
    "_posttimer_entry:\n"
    "       movem.l d0-d7/a0-a6,-(sp)\n"
    "       move.l  a2,-(sp)\n"
    "       jsr     _posttimer_c\n"
    "       addq.l  #4,sp\n"
    "       movem.l (sp)+,d0-d7/a0-a6\n"
    "       rts\n");

extern void player_entry(void), mixer_entry(void), pretimer_entry(void), posttimer_entry(void);

/* ---- the mode file -------------------------------------------------------- */

static ULONG be32(const UBYTE *p)
{
    return (ULONG)p[0] << 24 | (ULONG)p[1] << 16 | (ULONG)p[2] << 8 | p[3];
}

/* Lists DEVS:AudioModes, then reads the file and prints what it says. */
static int read_mode_file(void)
{
    static UBYTE file[512];
    struct FileInfoBlock *fib = AllocDosObject(DOS_FIB, NULL);
    BPTR lock = Lock("DEVS:AudioModes", SHARED_LOCK), fh;
    LONG n;
    ULONG off;

    if (!fib || !lock) { printf("no DEVS:AudioModes\n"); return 0; }
    if (Examine(lock, fib))
        while (ExNext(lock, fib))
            printf("DEVS:AudioModes has %s\n", fib->fib_FileName);
    UnLock(lock);
    FreeDosObject(DOS_FIB, fib);
    fh = Open("DEVS:AudioModes/VOLAMOS", MODE_OLDFILE);
    if (!fh) { printf("no DEVS:AudioModes/VOLAMOS\n"); return 0; }
    n = Read(fh, file, sizeof file);
    Close(fh);
    if (n < 12 || memcmp(file, "FORM", 4) || memcmp(file + 8, "AHIM", 4)) {
        printf("not an AHI mode file\n");
        return 0;
    }
    for (off = 12; off + 8 <= (ULONG)n;) {
        const UBYTE *id = file + off, *body = file + off + 8;
        ULONG len = be32(file + off + 4);
        if (!memcmp(id, "AUDN", 4))
            printf("mode file driver: %s\n", (char *)body);
        else if (!memcmp(id, "AUDM", 4))
            printf("mode file mode id: 0x%08lx, name: %s\n", be32(body + 4),
                   (char *)body + be32(body + 6 * 8 + 4));
        off += 8 + len + (len & 1);
    }
    return 1;
}

int main(int argc, char **argv)
{
    struct AHIAudioCtrlDrv *ac, *ac2;
    struct Hook player, mixer;
    ULONG flags, samples, i;

    mono = argc > 1 && strcmp(argv[1], "mono") == 0;
    if (!read_mode_file())
        return 20;

    AHIsubBase = OpenLibrary("DEVS:AHI/volamos.audio", 2);
    if (!AHIsubBase) { printf("cannot open the driver\n"); return 20; }
    printf("driver version %ld\n", (long)AHIsubBase->lib_Version);
    printf("bits %ld, %ld rates, index of 40000 Hz is %ld (%ld Hz)\n",
           AHIsub_GetAttr(AHIDB_Bits, 0, 0, NULL, NULL),
           AHIsub_GetAttr(AHIDB_Frequencies, 0, 0, NULL, NULL),
           AHIsub_GetAttr(AHIDB_Index, 40000, 0, NULL, NULL),
           AHIsub_GetAttr(AHIDB_Frequency,
                          AHIsub_GetAttr(AHIDB_Index, 40000, 0, NULL, NULL), 0, NULL, NULL));
    printf("author %s, version %s", (char *)AHIsub_GetAttr(AHIDB_Author, 0, 0, NULL, NULL),
           (char *)AHIsub_GetAttr(AHIDB_Version, 0, 0, NULL, NULL));

    ac = AllocVec(sizeof *ac, MEMF_PUBLIC | MEMF_CLEAR);
    ac2 = AllocVec(sizeof *ac2, MEMF_PUBLIC | MEMF_CLEAR);
    if (!ac || !ac2) return 20;
    memset(&player, 0, sizeof player);
    memset(&mixer, 0, sizeof mixer);
    player.h_Entry = (HOOKFUNC)player_entry;
    mixer.h_Entry = (HOOKFUNC)mixer_entry;

    ac->ahiac_MixFreq = 44100;
    ac->ahiac_Channels = 1;
    ac->ahiac_Sounds = 1;
    ac->ahiac_PlayerFunc = &player;
    ac->ahiac_PlayerFreq = 100UL << 16;     /* 100 passes a second */
    ac->ahiac_MinPlayerFreq = 100UL << 16;
    ac->ahiac_MaxPlayerFreq = 100UL << 16;
    ac->ahiac_Flags = AHIACF_STEREO;
    flags = AHIsub_AllocAudio(NULL, ac);
    printf("AllocAudio: error=%d mixing=%d timing=%d stereo=%d, rate %lu\n",
           !!(flags & AHISF_ERROR), !!(flags & AHISF_MIXING), !!(flags & AHISF_TIMING),
           !!(flags & AHISF_KNOWSTEREO), (unsigned long)ac->ahiac_MixFreq);

    /* The second allocation, while the first is held. */
    ac2->ahiac_MixFreq = 22050;
    printf("second AllocAudio refused: %d\n",
           !!(AHIsub_AllocAudio(NULL, ac2) & AHISF_ERROR));
    AHIsub_FreeAudio(ac2);                  /* harmless: it does not hold the driver */

    /* What the host does with TIMING: the buffer length from the player rate. */
    samples = (ac->ahiac_MixFreq << 8) / (ac->ahiac_PlayerFreq >> 8);
    ac->ahiac_BuffSamples = samples;
    ac->ahiac_MinBuffSamples = samples;
    ac->ahiac_MaxBuffSamples = samples;
    ac->ahiac_BuffType = mono ? AHIST_M16S : AHIST_S16S;
    /* What a host sets: the bytes of its buffer, two a frame for mono. */
    ac->ahiac_BuffSize = samples * (mono ? 2 : 4) + 80;
    ac->ahiac_MixerFunc = &mixer;
    ac->ahiac_PreTimer = (BOOL (*)(void))pretimer_entry;
    ac->ahiac_PostTimer = (void (*)(void))posttimer_entry;
    printf("%lu frames a pass\n", (unsigned long)samples);

    printf("Start: %lu\n", (unsigned long)AHIsub_Start(AHISF_PLAY, ac));
    Delay(25);                              /* half a second: about 50 passes */
    AHIsub_Stop(AHISF_PLAY, ac);
    Delay(2);                               /* the pump ends at its next wake */
    AHIsub_FreeAudio(ac);

    printf("passes: player %s, pre-timer %s, mixer %s, post-timer %s\n",
           player_calls >= 49 && player_calls <= 52 ? "ok" : "BAD",
           pre_calls == player_calls ? "ok" : "BAD",
           mixer_calls == player_calls - 1 ? "ok" : "BAD",
           post_calls == player_calls ? "ok" : "BAD");
    printf("third pass skipped: %s\n", skipped_pass_seen ? "yes" : "no");
    printf("frames mixed: %lu\n", (unsigned long)frame_counter);
    printf("passes %lu\n", (unsigned long)player_calls);

    /* The driver can be allocated again once freed. */
    ac2->ahiac_MixFreq = 22050;
    printf("AllocAudio after FreeAudio: error=%d",
           !!(AHIsub_AllocAudio(NULL, ac2) & AHISF_ERROR));
    /* The sink runs at the first rate, so asking for 22050 Hz again gets that. */
    printf(", asked 22050 Hz, got %lu\n", (unsigned long)ac2->ahiac_MixFreq);
    AHIsub_FreeAudio(ac2);
    CloseLibrary(AHIsubBase);
    FreeVec(ac);
    FreeVec(ac2);
    (void)i;
    return 0;
}
