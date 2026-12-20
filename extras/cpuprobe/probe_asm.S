| The trap catcher and the tests of cpuprobe (see cpuprobe.c). GNU as, Motorola-style mnemonics
| under MIT syntax; every instruction under test is a raw word so that the assembler's idea of
| the CPU does not matter.

	.text
	.even

| void probe_run(void (*test)(void))
|   Runs `test` in user mode with D0 = D1 = 0, A0 = probe_scratch_ptr (16-byte aligned), A1 = A0 + 1.
|   Returns when the test returns or after an exception has been caught by probe_trap.
	.globl	_probe_run
_probe_run:
	movem.l	%d2-%d7/%a2-%a6,-(%sp)
	move.l	%sp,_probe_saved_sp
	move.l	48(%sp),%a2
	move.l	#-1,_probe_vector
	clr.l	_probe_bad_format
	clr.l	_probe_frame_size
	lea	_probe_frame,%a0
	moveq	#23,%d0
1:	clr.w	(%a0)+
	dbra	%d0,1b
	move.l	_probe_scratch_ptr,%a0
	lea	1(%a0),%a1
	moveq	#0,%d0
	moveq	#0,%d1
	.word	0x44FC,0x0000		| move.w #0,ccr: X is whatever the caller left otherwise
	jsr	(%a2)
	move.l	%d0,_probe_d0
	move.l	%d1,_probe_d1
_probe_done:
	move.l	_probe_saved_sp,%sp
	movem.l	(%sp)+,%d2-%d7/%a2-%a6
	rts

| tc_TrapCode: entered in supervisor mode. The stack holds the exception number (a longword)
| on top of the CPU's frame (RKRM Libraries, "Exec Tasks", Trap Handlers).
	.globl	_probe_trap
_probe_trap:
	move.l	(%sp)+,_probe_vector
	lea	_probe_frame,%a0
	move.l	%sp,%a1
	moveq	#23,%d1
1:	move.w	(%a1)+,(%a0)+
	dbra	%d1,1b
	| How much the CPU pushed, so that the supervisor stack can be put back as it was.
	tst.l	_probe_is_010
	bne.s	2f
	| 68000: six bytes, fourteen for a bus or address error (vectors 2 and 3).
	moveq	#6,%d1
	cmp.l	#2,_probe_vector
	blt.s	5f
	cmp.l	#3,_probe_vector
	bgt.s	5f
	moveq	#14,%d1
	bra.s	5f
2:	| 68010 and later: a format word at offset 6 gives the size.
	moveq	#0,%d0
	move.w	6(%sp),%d0
	lsr.w	#8,%d0
	lsr.w	#4,%d0
	cmp.w	#12,%d0
	bhs.s	4f
	lea	_probe_frame_sizes,%a0
	moveq	#0,%d1
	move.b	(%a0,%d0.w),%d1
	bne.s	5f
4:	| A format this catcher does not know: leave the stack as it is (it leaks, once) and say so.
	move.l	#1,_probe_bad_format
	moveq	#0,%d1
5:	move.l	%d1,_probe_frame_size
	adda.l	%d1,%sp
	move.w	#0,%sr
	bra	_probe_done

| Frame size by format (68010: 0 and 8; 68020/030: 0, 1, 2, 9, A, B; 68040: 0, 2, 3, 7; 68060: 0,
| 2, 4). A zero is a format that does not exist.
_probe_frame_sizes:
	.byte	8, 8, 12, 12, 16, 0, 0, 60, 58, 20, 32, 92

	.even

| The tests. Each starts with D0 = D1 = 0, A0 = probe_scratch, A1 = probe_scratch + 1.

_t_move_from_ccr:	.globl _t_move_from_ccr
	.word	0x42C0			| move.w ccr,d0
	rts
_t_move_from_sr:	.globl _t_move_from_sr
	.word	0x40C0			| move.w sr,d0
	rts
_t_movec_sfc:	.globl _t_movec_sfc
	.word	0x4E7A,0x0000		| movec sfc,d0
	rts
_t_movec_vbr:	.globl _t_movec_vbr
	.word	0x4E7A,0x0801		| movec vbr,d0
	rts
_t_movec_cacr:	.globl _t_movec_cacr
	.word	0x4E7A,0x0002		| movec cacr,d0
	rts
_t_movec_pcr:	.globl _t_movec_pcr
	.word	0x4E7A,0x0808		| movec pcr,d0
	rts
_t_bkpt:	.globl _t_bkpt
	.word	0x4848			| bkpt #0
	rts
_t_extb_l:	.globl _t_extb_l
	move.l	#0x12345680,%d0
	.word	0x49C0			| extb.l d0 (a no-op would leave 12345680)
	rts
_t_bfextu:	.globl _t_bfextu
	moveq	#-1,%d0
	.word	0xE9C0,0x1000		| bfextu d0{0:32},d1
	rts
_t_mulu_l:	.globl _t_mulu_l
	moveq	#-1,%d0
	moveq	#3,%d1
	.word	0x4C00,0x1000		| mulu.l d0,d1  (32 bit result)
	rts
_t_divu_l:	.globl _t_divu_l
	moveq	#3,%d0
	moveq	#9,%d1
	.word	0x4C40,0x1000		| divu.l d0,d1  (d1 / d0: quotient in d1, remainder in d0)
	rts
_t_cmp2_b:	.globl _t_cmp2_b
	.word	0x00D0,0x0000		| cmp2.b (a0),d0
	rts
_t_pack:	.globl _t_pack
	moveq	#0x35,%d0
	.word	0x8340,0x0000		| pack d0,d1,#0
	rts
_t_movep_w:	.globl _t_movep_w
	move.w	#0x1234,%d0
	.word	0x0188,0x0000		| movep.w d0,0(a0)
	move.l	(%a0),%d1
	rts
_t_illegal:	.globl _t_illegal
	.word	0x4AFC			| illegal
	rts
_t_divu_w_zero:	.globl _t_divu_w_zero
	moveq	#5,%d0
	moveq	#0,%d1
	.word	0x80C1			| divu.w d1,d0
	rts
_t_chk_w:	.globl _t_chk_w
	moveq	#5,%d0
	moveq	#-1,%d1
	.word	0x4380			| chk.w d0,d1
	rts
_t_trapv:	.globl _t_trapv
	.word	0x44FC,0x0002		| move.w #2,ccr  (V set)
	.word	0x4E76			| trapv
	rts
_t_trap0:	.globl _t_trap0
	.word	0x4E40			| trap #0
	rts
_t_odd_word_read:	.globl _t_odd_word_read
	.word	0x3011			| move.w (a1),d0
	rts
_t_odd_long_read:	.globl _t_odd_long_read
	.word	0x2011			| move.l (a1),d0
	rts
_t_fnop:	.globl _t_fnop
	.word	0xF280,0x0000		| fnop
	rts
_t_fmovecr:	.globl _t_fmovecr
	.word	0xF200,0x5C00		| fmovecr #0,fp0
	rts
_t_fsin:	.globl _t_fsin
	.word	0xF200,0x000E		| fsin fp0
	rts


| ---- exceptions and the instructions that distinguish the 68020 and later ----

_t_jmp_odd:	.globl _t_jmp_odd
	.word	0x4ED1			| jmp (a1): A1 is odd, so the fault comes before any fetch
	rts
_t_trapeq:	.globl _t_trapeq
	.word	0x44FC,0x0004		| move.w #4,ccr  (Z set)
	.word	0x57FC			| trapeq
	rts
_t_trapeq_w:	.globl _t_trapeq_w
	.word	0x44FC,0x0004
	.word	0x57FA,0x1234		| trapeq.w #$1234
	rts
_t_trapf:	.globl _t_trapf
	.word	0x51FC			| trapf
	rts
_t_rtd:	.globl _t_rtd
	.word	0x598F			| subq.l #4,sp
	.word	0x487A,0x0006		| pea 1f(pc)
	.word	0x4E74,0x0004		| rtd #4
1:	rts
_t_chk2_l:	.globl _t_chk2_l
	.word	0x04D0,0x0800		| chk2.l (a0),d0   (bounds 1 and 2 in scratch, d0 = 0)
	rts
_t_divs_l_overflow:	.globl _t_divs_l_overflow
	move.l	#0x80000000,%d1
	moveq	#-1,%d0
	.word	0x4C40,0x1801		| divs.l d0,d1: overflow sets V, operands stay
	.word	0x4E76			| trapv
	rts
_t_divu_l_zero:	.globl _t_divu_l_zero
	moveq	#9,%d1
	.word	0x4C40,0x1001		| divu.l d0,d1  (d0 = 0)
	rts
_t_divs_l_64:	.globl _t_divs_l_64
	moveq	#1,%d2
	moveq	#9,%d1
	moveq	#3,%d0
	.word	0x4C40,0x1C02		| divs.l d0,d2:d1  (64 / 32 bit)
	move.l	%d2,%d0			| the remainder, so it is recorded
	rts
_t_mulu_l_64:	.globl _t_mulu_l_64
	moveq	#-1,%d0
	moveq	#3,%d1
	.word	0x4C00,0x1402		| mulu.l d0,d2:d1  (64 bit result)
	move.l	%d2,%d0			| the high half of the product, so it is recorded
	rts
_t_cas_w_odd:	.globl _t_cas_w_odd
	moveq	#0,%d0
	move.w	#0x1234,%d1
	.word	0x0CD1,0x0040		| cas.w d0,d1,(a1)  (a1 odd)
	rts
_t_cas2_l:	.globl _t_cas2_l
	lea	8(%a0),%a2
	moveq	#0x11,%d2
	moveq	#0x22,%d3
	.word	0x0EFC,0x8080,0xA0C1	| cas2.l d0:d1,d2:d3,(a0):(a2)
	rts
_t_moves_l:	.globl _t_moves_l
	.word	0x0E90,0x0000		| moves.l (a0),d0
	rts
_t_pflusha:	.globl _t_pflusha
	.word	0xF000,0x2400		| pflusha (68030 and 68851 encoding)
	rts
_t_cpusha:	.globl _t_cpusha
	.word	0xF478			| cpusha dc (68040 and 68060)
	rts
_t_move16:	.globl _t_move16
	lea	16(%a0),%a1
	.word	0xF620,0x9000		| move16 (a0)+,(a1)+  (a0 is 16-byte aligned)
	rts

| ---- the FPU, with every exception disabled ----
|
| Each test clears FPCR and FPSR, loads FP0 (and FP1) from the operand table, runs the operation,
| reads FPSR into D0 and FPIAR into D1, stores FP0 as an extended number in the scratch buffer,
| and clears FPSR and FPCR again. Nothing here touches an integer register the caller uses.

	.macro	FPPROLOGUE
	moveq	#0,%d2
	.word	0xF202,0x9000		| fmove.l d2,fpcr
	.word	0xF202,0x8800		| fmove.l d2,fpsr
	.endm

	.macro	FPEPILOGUE
	.word	0xF200,0xA800		| fmove.l fpsr,d0
	.word	0xF201,0xA400		| fmove.l fpiar,d1
	.word	0xF210,0x6800		| fmove.x fp0,(a0)
	.word	0xF202,0x8800		| fmove.l d2,fpsr
	.word	0xF202,0x9000		| fmove.l d2,fpcr
	rts
	.endm

	.macro	FPLOAD0 operand
	lea	\operand(%pc),%a2
	.word	0xF212,0x4800		| fmove.x (a2),fp0
	.endm

	.macro	FPLOAD1 operand
	lea	\operand(%pc),%a2
	.word	0xF212,0x4880		| fmove.x (a2),fp1
	.endm

	.macro	FPTEST2 name, a, b, op
\name:	.globl \name
	FPPROLOGUE
	FPLOAD0 \a
	FPLOAD1 \b
	.word	0xF200,\op
	FPEPILOGUE
	.endm

	.macro	FPTEST1 name, a, op
\name:	.globl \name
	FPPROLOGUE
	FPLOAD0 \a
	.word	0xF200,\op
	FPEPILOGUE
	.endm

	.macro	FPTEST0 name, op
\name:	.globl \name
	FPPROLOGUE
	.word	0xF200,\op
	FPEPILOGUE
	.endm

	FPTEST2	_t_fadd, _op_one, _op_two, 0x0422		| fadd.x fp1,fp0
	FPTEST2	_t_fdiv_zero, _op_one, _op_zero, 0x0420		| fdiv.x fp1,fp0: 1 / 0
	FPTEST1	_t_fsqrt_neg, _op_neg_one, 0x0004		| fsqrt.x fp0: sqrt(-1)
	FPTEST2	_t_fcmp, _op_one, _op_two, 0x0438		| fcmp.x fp1,fp0: 1 vs 2
	FPTEST2	_t_fcmp_nan, _op_nan, _op_one, 0x0438		| fcmp.x fp1,fp0: NaN vs 1
	FPTEST1	_t_ftst_neg_zero, _op_neg_zero, 0x003A		| ftst.x fp0
	FPTEST1	_t_fint, _op_two_half, 0x0001			| fint.x fp0: 2.5
	FPTEST1	_t_fintrz, _op_neg_two_half, 0x0003		| fintrz.x fp0: -2.5
	FPTEST0	_t_fmovecr_pi, 0x5C00				| fmovecr.x #0,fp0
	FPTEST0	_t_fmovecr_e, 0x5C0C				| fmovecr.x #$0c,fp0
	FPTEST0	_t_fmovecr_zero, 0x5C0F				| fmovecr.x #$0f,fp0
	FPTEST0	_t_fmovecr_one, 0x5C32				| fmovecr.x #$32,fp0
	FPTEST0	_t_fmovecr_ten, 0x5C33				| fmovecr.x #$33,fp0
	FPTEST1	_t_fsin_x, _op_one, 0x000E			| fsin.x fp0: sin(1)
	FPTEST1	_t_fetoxm1, _op_one, 0x0008			| fetoxm1.x fp0: e^1 - 1
	FPTEST1	_t_flognp1, _op_one, 0x0006			| flognp1.x fp0: ln(1 + 1)
	FPTEST2	_t_fscale, _op_one, _op_two, 0x0426		| fscale.x fp1,fp0: 1 * 2^2
	FPTEST2	_t_frem, _op_two_half, _op_two, 0x0425		| frem.x fp1,fp0: 2.5 rem 2
	FPTEST2	_t_fmod, _op_two_half, _op_two, 0x0421		| fmod.x fp1,fp0: 2.5 mod 2
	FPTEST1	_t_fgetexp, _op_two_half, 0x001E		| fgetexp.x fp0: 2.5

| Extended-precision operands: a 16-bit sign and exponent, 16 zero bits, a 64-bit mantissa.
	.even
_op_one:	.long	0x3FFF0000,0x80000000,0
_op_two:	.long	0x40000000,0x80000000,0
_op_zero:	.long	0,0,0
_op_neg_zero:	.long	0x80000000,0,0
_op_neg_one:	.long	0xBFFF0000,0x80000000,0
_op_two_half:	.long	0x40000000,0xA0000000,0
_op_neg_two_half:	.long	0xC0000000,0xA0000000,0
_op_nan:	.long	0x7FFF0000,0xC0000000,0

	.bss
	.even
	.globl	_probe_vector, _probe_bad_format, _probe_frame, _probe_d0, _probe_d1
	.globl	_probe_frame_size
	.globl	_probe_is_010
_probe_vector:		.space	4
_probe_bad_format:	.space	4
_probe_frame_size:	.space	4
_probe_is_010:		.space	4
_probe_d0:		.space	4
_probe_d1:		.space	4
_probe_saved_sp:	.space	4
_probe_frame:		.space	48
