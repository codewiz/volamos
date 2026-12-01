; removabletest -- drives a removable scsi.device unit 0 through exec:
; leaves a change interrupt (addq.l #1,(a1); rts) with TD_ADDCHANGEINT,
; ejects, checks the interrupt ran and a read now fails with
; TDERR_DiskChanged, inserts, checks the interrupt ran again, then
; removes the interrupt with TD_REMCHANGEINT and ejects once more.
; With the argument "x" the ejects and inserts are done by running
; `TEST:tdeject scsi.device 0` with dos.library's Execute() instead (a
; nested run, which the interrupt is then noticed from at the next request
; on the unit rather than at once).
; Exit code 0 on success, else the number of the step that failed (the
; io_Error of a failed OpenDevice if it never opened).
; Used by crates/volamos/tests/disk_e2e.rs (issue #461).
;
; Regenerating: `vasmm68k_mot -Fhunkexe -nosym -o fixtures/removabletest fixtures/removabletest.s`

_LVOOpenDevice  equ     -444
_LVOCloseDevice equ     -450
_LVODoIO        equ     -456
_LVOSendIO      equ     -462
_LVOOpenLibrary equ     -552
_LVOExecute     equ     -222

        section code,code

start:
        movem.l d2-d7/a2-a6,-(sp)
        moveq   #0,d7                   ; d7 = 1 for the Execute() mode
        cmp.b   #'x',(a0)
        bne.s   .mode
        moveq   #1,d7
.mode:  move.l  4.w,a6
        lea     dosname(pc),a1
        moveq   #0,d0
        jsr     _LVOOpenLibrary(a6)
        move.l  d0,d6                   ; d6 = dos.library
        lea     -640(sp),sp
        move.l  sp,a2                   ; the interrupt's counter
        lea     4(sp),a3                ; request 1: commands
        lea     52(sp),a5               ; request 2: the held ADDCHANGEINT
        lea     124(sp),a4              ; 512-byte buffer
        move.l  sp,a0
        move.w  #159,d0
.clear: clr.l   (a0)+
        dbra    d0,.clear
        lea     devname(pc),a0
        moveq   #0,d0
        move.l  a3,a1
        moveq   #0,d1
        jsr     _LVOOpenDevice(a6)
        tst.l   d0
        bne     .out
        move.l  20(a3),20(a5)           ; request 2 shares device and unit
        move.l  24(a3),24(a5)

        lea     100(sp),a0              ; struct Interrupt
        move.b  #2,8(a0)                ; NT_INTERRUPT
        move.l  a2,14(a0)               ; is_Data = the counter
        lea     stub(pc),a1
        move.l  a1,18(a0)               ; is_Code
        move.w  #20,28(a5)              ; TD_ADDCHANGEINT, sent, not waited for
        move.l  #22,36(a5)
        move.l  a0,40(a5)
        move.l  a5,a1
        jsr     _LVOSendIO(a6)

        moveq   #2,d5                   ; eject
        moveq   #1,d1
        bsr     toggle
        tst.l   d0
        bne     .fail
        moveq   #4,d5                   ; TD_CHANGESTATE says no disk
        moveq   #14,d0
        moveq   #0,d1
        bsr     cmd
        tst.l   d0
        bne     .fail
        cmp.l   #1,32(a3)
        bne     .fail
        moveq   #3,d5                   ; the interrupt ran
        cmp.l   #1,(a2)
        bne     .fail
        moveq   #5,d5                   ; a read with no disk
        move.l  a4,40(a3)
        clr.l   44(a3)
        moveq   #2,d0
        move.l  #512,d1
        bsr     cmd
        cmp.l   #29,d0                  ; TDERR_DiskChanged
        bne     .fail
        moveq   #6,d5                   ; insert
        moveq   #0,d1
        bsr     toggle
        tst.l   d0
        bne     .fail
        moveq   #7,d5                   ; a read works
        moveq   #2,d0
        move.l  #512,d1
        bsr     cmd
        tst.l   d0
        bne     .fail
        moveq   #10,d5                  ; and the interrupt ran again
        cmp.l   #2,(a2)
        bne     .fail
        moveq   #8,d5                   ; TD_REMCHANGEINT on the held request
        exg     a3,a5
        moveq   #21,d0
        moveq   #22,d1
        bsr     cmd
        exg     a3,a5
        tst.l   d0
        bne     .fail
        moveq   #9,d5                   ; ejected again: no interrupt now
        moveq   #1,d1
        bsr     toggle
        moveq   #14,d0                  ; (a request, to notice the change)
        moveq   #0,d1
        bsr     cmd
        cmp.l   #2,(a2)
        bne     .fail
        moveq   #0,d5
.fail:
        move.l  a3,a1
        jsr     _LVOCloseDevice(a6)
        move.l  d5,d0
.out:
        lea     640(sp),sp
        movem.l (sp)+,d2-d7/a2-a6
        rts

; DoIO command d0 with io_Length d1 on request a3; returns io_Error in d0.
cmd:    move.w  d0,28(a3)
        move.l  d1,36(a3)
        move.l  a3,a1
        jsr     _LVODoIO(a6)
        rts

; Ejects (d1 = 1) or inserts (d1 = 0): TD_EJECT, or the tdeject command
; through Execute() in the "x" mode. Returns an error in d0.
toggle: tst.l   d7
        bne.s   .exec
        moveq   #23,d0
        bra.s   cmd
.exec:  move.l  a6,-(sp)
        move.l  d6,a6
        lea     tdeject(pc),a0
        move.l  a0,d1
        moveq   #0,d2
        moveq   #0,d3
        jsr     _LVOExecute(a6)
        move.l  (sp)+,a6
        moveq   #0,d0
        rts

stub:   addq.l  #1,(a1)
        rts

devname:        dc.b    "scsi.device",0
dosname:        dc.b    "dos.library",0
tdeject:        dc.b    "TEST:tdeject scsi.device 0",0
