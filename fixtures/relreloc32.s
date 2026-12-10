; relreloc32.s -- a HUNK_RELRELOC32 in a load file, as vlink links it.
;
; _rr, at offset 8 of a data hunk, holds _target-_rr, where _target is at
; offset 4 of another data hunk: a PC-relative longword across hunks, which
; vlink writes as HUNK_RELRELOC32 in the 16-bit layout of HUNK_RELOC32SHORT,
; storing _target's offset, 4, for the loader to relocate.
;
; Exit code: 0 if the loader read the block and made _rr the distance from
; it to _target, as AmigaOS 3.2.3's LoadSeg does (Kickstart 47.115);
; 10 if it subtracted the hunk's address rather than the patched longword's
; (the longword is then 8 more); 20 for anything else.
;
; --- Regenerating fixtures/relreloc32 ---
;
;   vasmm68k_mot -quiet -Fhunk -o relreloc32.o fixtures/relreloc32.s
;   vlink -bamigahunk -s -o fixtures/relreloc32 relreloc32.o
;
; vasm's -Fhunkexe writes the same 16-bit block, with other relocations
; around it; the committed file is the vlink one that ran on AmigaOS.

	section	code,code
start:
	lea	_target,a0		; absolute: HUNK_RELOC32
	lea	_rr,a1
	move.l	a0,d1
	sub.l	a1,d1			; _target-_rr
	move.l	(a1),d0
	sub.l	d1,d0
	beq.s	.patch_site
	cmp.l	#8,d0
	beq.s	.hunk
	moveq	#20,d0
	rts
.hunk:	moveq	#10,d0
	rts
.patch_site:
	moveq	#0,d0
	rts

	section	first,data
	dc.l	$11111111,$22222222
_rr:	dc.l	_target-_rr		; HUNK_RELRELOC32

	section	second,data
	dc.l	$33333333
_target:	dc.l	$12345678
