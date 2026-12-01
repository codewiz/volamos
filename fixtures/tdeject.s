; tdeject scsi.device UNIT -- toggles the media of a removable scsi.device
; unit: ejects it if TD_CHANGESTATE says a disk is in, loads it if not.
; Only the last argument character (the unit, "0".."9") is read. Exits
; with the io_Error of the TD_EJECT (20 on a fixed unit), 5 with no
; argument, or that of a failed OpenDevice.
; The same command serves both directions, which is what devsoak's
; `-R -H "tdeject scsi.device 0"` needs.
;
; Regenerating: `vasmm68k_mot -Fhunkexe -nosym -o fixtures/tdeject fixtures/tdeject.s`

_LVOOpenDevice  equ     -444
_LVOCloseDevice equ     -450
_LVODoIO        equ     -456

        section code,code

start:
        movem.l d2-d7/a2-a6,-(sp)
        move.l  a0,a2
        add.l   d0,a2                   ; the end of the arguments
.back:  cmp.l   a0,a2
        beq.s   .usage
        move.b  -(a2),d1
        cmp.b   #' ',d1
        bls.s   .back                   ; skip trailing blanks and newlines
        moveq   #0,d2
        move.b  (a2),d2
        sub.b   #'0',d2                 ; the unit
        move.l  4.w,a6
        lea     -48(sp),sp
        move.l  sp,a3
        move.l  a3,a0
        moveq   #11,d0
.clear: clr.l   (a0)+
        dbra    d0,.clear
        move.l  d2,d0
        lea     devname(pc),a0
        move.l  a3,a1
        moveq   #0,d1
        jsr     _LVOOpenDevice(a6)
        tst.l   d0
        bne.s   .done
        move.w  #14,28(a3)              ; TD_CHANGESTATE
        move.l  a3,a1
        jsr     _LVODoIO(a6)
        moveq   #1,d3                   ; a disk in: eject it
        tst.l   32(a3)
        beq.s   .go
        moveq   #0,d3                   ; none: load it
.go:    move.w  #23,28(a3)              ; TD_EJECT
        move.l  d3,36(a3)
        move.l  a3,a1
        jsr     _LVODoIO(a6)
        move.l  d0,d5
        move.l  a3,a1
        jsr     _LVOCloseDevice(a6)
        move.l  d5,d0
.done:  lea     48(sp),sp
        bra.s   .out
.usage: moveq   #5,d0
.out:   movem.l (sp)+,d2-d7/a2-a6
        rts

devname:        dc.b    "scsi.device",0
