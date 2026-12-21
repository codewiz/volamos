/* cpuprobe: records how the CPU it runs on behaves, as one line per test, so the output of a real
 * Amiga and of volamos (--cpu ...) can be diffed (issue #668).
 *
 * Each test is a few raw instruction words run in user mode under a trap catcher. If the CPU takes
 * an exception, the catcher (exec's tc_TrapCode, entered in supervisor mode with the exception
 * number pushed on top of the CPU's own stack frame, RKRM Libraries, "Exec Tasks") records the
 * vector number and the frame, throws the frame away and goes back to user mode after the test. A
 * test that does not trap reports the registers it left. Instructions are raw words, not
 * mnemonics, so the result does not depend on what the assembler knows, and an instruction the
 * running CPU lacks is still run: the trap is the answer.
 *
 * Built for the plain 68000 so it runs anywhere. No test writes a vector, a control register or
 * memory it does not own. Run it from a Shell and redirect the output, or name a file:
 *
 *     cpuprobe >RAM:result.txt
 *     cpuprobe RAM:result.txt
 *     cpuprobe -s RAM:result.txt      also send each result to the serial port as it is made
 *
 * The results are printed after all the tests have run, so a crash or a hang part way loses them.
 * With -s (or -sBAUD, default 9600, 8N1) each result is also written to the serial port straight
 * after its test, by poking Paula, with no OS calls, so what was sent survives whatever the test
 * did. "# running NAME" goes out first, so the last one seen names the test that hung. Lines that
 * start with # are not results. It takes the serial port over without asking serial.device.
 *
 * Boot normally if you want what a program sees, with the CPU library and SetPatch; boot without
 * them to see the chip itself. The header says which. */
#include <exec/execbase.h>
#include <exec/tasks.h>
#include <proto/exec.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define PROBE_VERSION 1

/* Where the result goes: stdout, or the file named on the command line. */
static FILE *out;

/* The serial port, driven through Paula's registers so that nothing here can be disturbed by a
 * test, nor disturb one. SERDATR bit 13 is "transmit buffer empty", bit 12 "shift register empty". */
#define SERDATR (*(volatile unsigned short *)0xDFF018)
#define SERDAT (*(volatile unsigned short *)0xDFF030)
#define SERPER (*(volatile unsigned short *)0xDFF032)
#define TBE 0x2000
#define TSRE 0x1000
/* Many seconds even on a fast CPU, far longer than a character takes at 300 baud (33 ms). */
#define SPIN_LIMIT 20000000UL
static int serial_on, serial_failed;
static int to_serial; /* outf goes to the serial port instead of `out` */

static void serial_putc(unsigned char c)
{
    unsigned long spin;

    if (!serial_on)
        return;
    for (spin = 0; !(SERDATR & TBE); spin++)
        if (spin > SPIN_LIMIT) { /* no Paula answering: give up rather than hang */
            serial_on = 0;
            serial_failed = 1;
            return;
        }
    SERDAT = 0x100 | c; /* bit 8 is the stop bit; 8 data bits, no parity */
}

static void serial_flush(void)
{
    unsigned long spin;

    for (spin = 0; serial_on && !(SERDATR & TSRE) && spin < SPIN_LIMIT; spin++)
        ;
}

static void serial_open(unsigned long baud)
{
    /* the colour clock is five times the EClock, which is what the system exposes */
    SERPER = (unsigned short)((SysBase->ex_EClockFrequency * 5UL) / baud - 1);
    serial_on = 1;
}

/* All output goes through here: to the file/stdout, or (to_serial) only to the serial port. */
static void outf(const char *fmt, ...)
{
    char buf[512];
    va_list ap;
    const char *p;

    va_start(ap, fmt);
    vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    if (!to_serial) {
        fputs(buf, out);
        return;
    }
    for (p = buf; *p; p++)
        serial_putc((unsigned char)*p);
}

extern struct ExecBase *SysBase;

/* What the catcher leaves behind (all of it written in supervisor mode, read back in user mode). */
extern volatile long probe_vector;         /* -1: the test ran to its end without an exception */
extern volatile long probe_bad_format;     /* the frame's format is not one the catcher knows */
extern volatile long probe_frame_size;     /* bytes the CPU pushed */
extern volatile unsigned short probe_frame[24]; /* the first 24 words of the frame */
extern volatile long probe_d0, probe_d1;   /* D0 and D1 after a test that did not trap */
extern volatile long probe_is_010;         /* set by main: frames carry a format word */
/* What A0 (aligned to 16, for MOVE16) and A1 (odd) point into: 32 bytes inside a larger buffer,
 * since a hunk's BSS is only longword aligned. */
static unsigned char probe_scratch_raw[48];
unsigned char *probe_scratch_ptr __asm__("_probe_scratch_ptr");
#define probe_scratch probe_scratch_ptr
#define SCRATCH_SIZE 32

/* probe_run(test): runs `test` with D0 = D1 = 0, A0 = probe_scratch, A1 = probe_scratch + 1. */
extern void probe_run(void (*test)(void)) __asm__("_probe_run");
extern void probe_trap(void) __asm__("_probe_trap");

#define TEST(name) extern void name(void) __asm__("_" #name)
TEST(t_move_from_ccr);
TEST(t_move_from_sr);
TEST(t_movec_sfc);
TEST(t_movec_vbr);
TEST(t_movec_cacr);
TEST(t_movec_pcr);
TEST(t_bkpt);
TEST(t_extb_l);
TEST(t_bfextu);
TEST(t_mulu_l);
TEST(t_divu_l);
TEST(t_cmp2_b);
TEST(t_pack);
TEST(t_movep_w);
TEST(t_illegal);
TEST(t_divu_w_zero);
TEST(t_chk_w);
TEST(t_trapv);
TEST(t_trap0);
TEST(t_odd_word_read);
TEST(t_odd_long_read);
TEST(t_fnop);
TEST(t_fmovecr);
TEST(t_fsin);
TEST(t_jmp_odd);
TEST(t_trapeq);
TEST(t_trapeq_w);
TEST(t_trapf);
TEST(t_rtd);
TEST(t_chk2_l);
TEST(t_divs_l_overflow);
TEST(t_divu_l_zero);
TEST(t_divs_l_64);
TEST(t_mulu_l_64);
TEST(t_cas_w_odd);
TEST(t_cas2_l);
TEST(t_moves_l);
TEST(t_pflusha);
TEST(t_cpusha);
TEST(t_move16);
TEST(t_fadd);
TEST(t_fdiv_zero);
TEST(t_fsqrt_neg);
TEST(t_fcmp);
TEST(t_fcmp_nan);
TEST(t_ftst_neg_zero);
TEST(t_fint);
TEST(t_fintrz);
TEST(t_fmovecr_pi);
TEST(t_fmovecr_e);
TEST(t_fmovecr_zero);
TEST(t_fmovecr_one);
TEST(t_fmovecr_ten);
TEST(t_fsin_x);
TEST(t_fetoxm1);
TEST(t_flognp1);
TEST(t_fscale);
TEST(t_frem);
TEST(t_fmod);
TEST(t_fgetexp);

/* How a test's result is shown. */
enum { PLAIN, FP };

struct test {
    const char *name;
    void (*fn)(void);
    int kind;                    /* FP: D0 is FPSR, D1 FPIAR, and the scratch holds FP0 */
    const unsigned char *init;   /* copied to the start of the scratch buffer first */
    unsigned init_len;
    unsigned show;               /* scratch bytes to print after an ok result */
    unsigned short undef_sr;     /* SR bits the manuals call undefined after this test: not printed */
};

static const unsigned char bounds_1_2[] = {0, 0, 0, 1, 0, 0, 0, 2};
static const unsigned char pattern16[] = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15};

static const struct test tests[] = {
    {"move.w ccr,d0", t_move_from_ccr},
    {"move.w sr,d0", t_move_from_sr},
    {"movec sfc,d0", t_movec_sfc},
    {"movec vbr,d0", t_movec_vbr},
    {"movec cacr,d0", t_movec_cacr},
    {"movec pcr,d0", t_movec_pcr},
    {"bkpt #0", t_bkpt},
    {"extb.l d0", t_extb_l},
    {"bfextu d0{0:32},d1", t_bfextu},
    {"mulu.l d0,d1", t_mulu_l},
    {"divu.l d0,d1", t_divu_l},
    {"cmp2.b (a0),d0", t_cmp2_b},
    {"pack d0,d1,#0", t_pack},
    {"movep.w d0,0(a0)", t_movep_w},
    {"illegal", t_illegal},
    {"divu.w d1,d0 (d1=0)", t_divu_w_zero, PLAIN, 0, 0, 0, 0x000E},
    {"chk.w d0,d1 (d1=-1)", t_chk_w, PLAIN, 0, 0, 0, 0x0007},
    {"trapv (v set)", t_trapv},
    {"trap #0", t_trap0},
    {"move.w (a1),d0 (odd)", t_odd_word_read},
    {"move.l (a1),d0 (odd)", t_odd_long_read},
    {"fnop", t_fnop},
    {"fmovecr #0,fp0", t_fmovecr},
    {"fsin fp0", t_fsin},
    {"jmp (a1) (odd)", t_jmp_odd, PLAIN, 0, 0, 0},
    {"trapeq (z set)", t_trapeq, PLAIN, 0, 0, 0},
    {"trapeq.w #$1234 (z set)", t_trapeq_w, PLAIN, 0, 0, 0},
    {"trapf", t_trapf, PLAIN, 0, 0, 0},
    {"rtd #4", t_rtd, PLAIN, 0, 0, 0},
    {"chk2.l (a0),d0 (0 < 1)", t_chk2_l, PLAIN, bounds_1_2, sizeof bounds_1_2, 0, 0x000A},
    {"divs.l d0,d1 (overflow), trapv", t_divs_l_overflow, PLAIN, 0, 0, 0, 0x000C},
    {"divu.l d0,d1 (d0=0)", t_divu_l_zero, PLAIN, 0, 0, 0, 0x000E},
    {"divs.l d0,d2:d1 (64/32)", t_divs_l_64, PLAIN, 0, 0, 0},
    {"mulu.l d0,d2:d1 (64 bit)", t_mulu_l_64, PLAIN, 0, 0, 0},
    {"cas.w d0,d1,(a1) (odd)", t_cas_w_odd, PLAIN, 0, 0, 4},
    {"cas2.l d0:d1,d2:d3,(a0):(a2)", t_cas2_l, PLAIN, 0, 0, 12},
    {"moves.l (a0),d0", t_moves_l, PLAIN, 0, 0, 0},
    {"pflusha", t_pflusha, PLAIN, 0, 0, 0},
    {"cpusha dc", t_cpusha, PLAIN, 0, 0, 0},
    {"move16 (a0)+,(a1)+", t_move16, PLAIN, pattern16, sizeof pattern16, 32},
    {"fadd.x 1+2", t_fadd, FP, 0, 0, 0},
    {"fdiv.x 1/0", t_fdiv_zero, FP, 0, 0, 0},
    {"fsqrt.x -1", t_fsqrt_neg, FP, 0, 0, 0},
    {"fcmp.x 1:2", t_fcmp, FP, 0, 0, 0},
    {"fcmp.x nan:1", t_fcmp_nan, FP, 0, 0, 0},
    {"ftst.x -0", t_ftst_neg_zero, FP, 0, 0, 0},
    {"fint.x 2.5", t_fint, FP, 0, 0, 0},
    {"fintrz.x -2.5", t_fintrz, FP, 0, 0, 0},
    {"fmovecr #$00 (pi)", t_fmovecr_pi, FP, 0, 0, 0},
    {"fmovecr #$0c (e)", t_fmovecr_e, FP, 0, 0, 0},
    {"fmovecr #$0f (0)", t_fmovecr_zero, FP, 0, 0, 0},
    {"fmovecr #$32 (1)", t_fmovecr_one, FP, 0, 0, 0},
    {"fmovecr #$33 (10)", t_fmovecr_ten, FP, 0, 0, 0},
    {"fsin.x 1", t_fsin_x, FP, 0, 0, 0},
    {"fetoxm1.x 1", t_fetoxm1, FP, 0, 0, 0},
    {"flognp1.x 1", t_flognp1, FP, 0, 0, 0},
    {"fscale.x 1 by 2", t_fscale, FP, 0, 0, 0},
    {"frem.x 2.5 rem 2", t_frem, FP, 0, 0, 0},
    {"fmod.x 2.5 mod 2", t_fmod, FP, 0, 0, 0},
    {"fgetexp.x 2.5", t_fgetexp, FP, 0, 0, 0},
};

#define COUNT (sizeof tests / sizeof tests[0])

/* What one test left behind, copied out of the catcher's variables so that nothing is printed
 * (and no stdio runs) while the trap code is ours. */
struct record {
    long vector, bad_format, frame_size, d0, d1;
    unsigned short frame[24];
    unsigned char scratch[SCRATCH_SIZE];
};
static struct record records[COUNT];

/* A word of the frame that holds an address: shown relative to the test's code or to the scratch
 * buffer when it lies in either, so two machines print the same thing. */
static void print_addr(unsigned long a, const struct test *t)
{
    unsigned long code = (unsigned long)t->fn, data = (unsigned long)probe_scratch;

    if (a >= code && a < code + 256)
        outf("code%+ld", (long)(a - code));
    else if (a >= data && a < data + SCRATCH_SIZE)
        outf("scratch%+ld", (long)(a - data));
    else
        outf("%08lx", a);
}

static unsigned long frame_long(const struct record *r, unsigned word)
{
    return ((unsigned long)r->frame[word] << 16) | r->frame[word + 1];
}

/* What the CPU pushed. SR and PC are in every frame, but not where: a 68000 bus or address error
 * has a longer one with them at the end. Addresses are shown relative where the layout is known
 * (the 68000 access address, a 68010 format 8 fault address, a format 2 instruction address, the
 * 68060 format 4 addresses); any
 * other format is printed as raw words, whose addresses are absolute and so differ between
 * machines. */
static void print_frame(const struct record *r, const struct test *t, unsigned undef_sr)
{
    unsigned i, words = (unsigned)r->frame_size / 2;

    outf("trap vector=%ld", r->vector);
    if (!probe_is_010 && (r->vector == 2 || r->vector == 3)) {
        /* Only the function code, instruction/not and read/write bits of the status word are
         * defined; the rest is whatever the bus left. */
        outf(" status=%02x access=", r->frame[0] & 0x1F);
        print_addr(frame_long(r, 1), t);
        outf(" ir=%04x sr=%04x pc=", r->frame[3], r->frame[4]);
        print_addr(frame_long(r, 5), t);
        return;
    }
    outf(" sr=%04x pc=", r->frame[0] & ~undef_sr);
    print_addr(frame_long(r, 1), t);
    if (!probe_is_010)
        return;
    outf(" format=%x voffset=%03x", r->frame[3] >> 12, r->frame[3] & 0xFFF);
    if (r->bad_format)
        outf(" UNKNOWN-FORMAT");
    if ((r->frame[3] >> 12) == 2 && words >= 6) {
        /* The address of the instruction that trapped, or of the fault for an 040/060 address
         * error. */
        outf(" addr=");
        print_addr(frame_long(r, 4), t);
        return;
    }
    if ((r->frame[3] >> 12) == 4 && words >= 8) {
        if (r->vector == 11) {
            /* 68060 FPU frame (unimplemented FPU instruction): the effective address at offset
             * 8 and the address of the faulting instruction at $C. */
            outf(" ea=");
            print_addr(frame_long(r, 4), t);
            outf(" fpc=");
            print_addr(frame_long(r, 6), t);
        } else {
            /* 68060 access error: the fault address at offset 8 and the fault status long word
             * (FSLW) at $C, which is a bit field and not an address. */
            outf(" fault=");
            print_addr(frame_long(r, 4), t);
            outf(" fslw=%08lx", frame_long(r, 6));
        }
        return;
    }
    if (((r->frame[3] >> 12) == 0xA || (r->frame[3] >> 12) == 0xB) && words >= 10) {
        /* 68020/030 short and long bus-fault frames: the special status word at offset $A and
         * the fault address at $10. */
        outf(" ssw=%04x fault=", r->frame[5]);
        print_addr(frame_long(r, 8), t);
        /* A long (format B) frame also holds the stage B address at offset $24, where an
         * instruction-fetch fault puts the address. */
        if ((r->frame[3] >> 12) == 0xB && words >= 20) {
            outf(" stageb=");
            print_addr(frame_long(r, 18), t);
        }
        return;
    }
    if ((r->frame[3] >> 12) == 8 && words >= 7) {
        outf(" ssw=%04x fault=", r->frame[4]);
        print_addr(frame_long(r, 5), t);
        return;
    }
    if (words > 4) {
        outf(" extra=");
        for (i = 4; i < words && i < 24; i++)
            outf("%04x%s", r->frame[i], i + 1 < words ? "." : "");
    }
}

static void run_one(unsigned n)
{
    struct Task *me = FindTask(NULL);
    APTR old_trap = me->tc_TrapCode;
    struct record *r = &records[n];
    unsigned i;

    memset(probe_scratch, 0, SCRATCH_SIZE);
    if (tests[n].init)
        memcpy(probe_scratch, tests[n].init, tests[n].init_len);
    me->tc_TrapCode = (APTR)probe_trap;
    probe_run(tests[n].fn);
    me->tc_TrapCode = old_trap;
    r->vector = probe_vector;
    r->bad_format = probe_bad_format;
    r->frame_size = probe_frame_size;
    r->d0 = probe_d0;
    r->d1 = probe_d1;
    for (i = 0; i < 24; i++)
        r->frame[i] = probe_frame[i];
    for (i = 0; i < sizeof r->scratch; i++)
        r->scratch[i] = probe_scratch[i];
}

static void print_scratch(const struct record *r, unsigned bytes)
{
    unsigned i;

    outf(" x=");
    for (i = 0; i < bytes && i < sizeof r->scratch; i++)
        outf("%02x%s", r->scratch[i], (i & 3) == 3 && i + 1 < bytes ? "." : "");
}

static void print_one(unsigned n)
{
    const struct record *r = &records[n];

    outf("%s\t", tests[n].name); /* a tab, so a result file splits cleanly */
    if (r->vector < 0 && tests[n].kind == FP) {
        outf("ok fpsr=%08lx fpiar=", (unsigned long)r->d0);
        print_addr((unsigned long)r->d1, &tests[n]);
        print_scratch(r, 12);
    } else if (r->vector < 0) {
        outf("ok d0=%08lx d1=%08lx", (unsigned long)r->d0, (unsigned long)r->d1);
        if (tests[n].show)
            print_scratch(r, tests[n].show);
    } else {
        print_frame(r, &tests[n], tests[n].undef_sr);
    }
    outf("\n");
}

static void print_header(unsigned attn)
{
    outf("cpuprobe %d\n", PROBE_VERSION);
    outf("exec %d.%d\n", SysBase->LibNode.lib_Version, SysBase->LibNode.lib_Revision);
    outf("attnflags %04x\n", attn);
    outf("frames %s\n", probe_is_010 ? "format-word" : "68000");
}

int main(int argc, char **argv)
{
    unsigned i, attn = SysBase->AttnFlags;
    unsigned long baud = 0;
    int a;

    out = stdout;
    for (a = 1; a < argc; a++) {
        if (argv[a][0] == '-' && argv[a][1] == 's') {
            char *end = argv[a] + 2;

            baud = argv[a][2] ? strtoul(argv[a] + 2, &end, 10) : 9600;
            if (*end || baud < 300 || baud > 115200) {
                fprintf(stderr, "cpuprobe: bad baud rate in %s\n", argv[a]);
                return 10;
            }
        } else if (argv[a][0] == '-' || out != stdout) {
            fprintf(stderr, "usage: cpuprobe [-s[BAUD]] [FILE]\n");
            return 10;
        } else {
            out = fopen(argv[a], "w");
            if (!out) {
                fprintf(stderr, "cpuprobe: cannot write %s\n", argv[a]);
                return 10;
            }
        }
    }
    probe_scratch = (unsigned char *)(((unsigned long)probe_scratch_raw + 15) & ~15UL);
    /* AttnFlags bit 0 is the 68010, which has a format word in its frames; every later CPU
     * sets it as well. Used only to tell the two frame layouts apart. */
    probe_is_010 = (attn & AFF_68010) != 0;
    print_header(attn);
    if (baud) {
        serial_open(baud);
        to_serial = 1;
        print_header(attn);
        to_serial = 0;
    }

    /* The trap code is ours only while a test runs (in run_one), so formatting and stdio never run
     * under it. Without -s, printing waits until every test has run. */
    for (i = 0; i < COUNT; i++) {
        if (serial_on) {
            to_serial = 1;
            outf("# running %s\n", tests[i].name);
        }
        run_one(i);
        if (serial_on)
            print_one(i);
        to_serial = 0;
    }
    for (i = 0; i < COUNT; i++)
        print_one(i);
    outf("# done\n"); /* the emulator scripts wait for this, so a partly flushed file is not taken */
    if (baud) {
        to_serial = 1;
        outf("# done\n");
        serial_flush();
    }
    if (serial_failed)
        fprintf(stderr, "cpuprobe: the serial port did not accept data; serial output stopped\n");
    if (out != stdout)
        fclose(out);
    return 0;
}
