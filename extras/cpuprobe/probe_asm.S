| The trap catcher and the tests of cpuprobe (see cpuprobe.c). GNU as, Motorola-style mnemonics
| under MIT syntax; every instruction under test is a raw word so that the assembler's idea of
| the CPU does not matter.

	.text
	.even

| void probe_run(void (*test)(void))
|   Runs `test` in user mode with D0 = D1 = 0, A0 = probe_scratch (even), A1 = probe_scratch + 1.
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
	lea	_probe_scratch,%a0
	lea	_probe_scratch+1,%a1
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

	.bss
	.even
	.globl	_probe_vector, _probe_bad_format, _probe_frame, _probe_d0, _probe_d1
	.globl	_probe_frame_size
	.globl	_probe_is_010, _probe_scratch
_probe_vector:		.space	4
_probe_bad_format:	.space	4
_probe_frame_size:	.space	4
_probe_is_010:		.space	4
_probe_d0:		.space	4
_probe_d1:		.space	4
_probe_saved_sp:	.space	4
_probe_frame:		.space	48
_probe_scratch:		.space	32
