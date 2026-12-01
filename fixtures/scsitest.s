; scsitest -- opens scsi.device with the unit named by its first argument
; character ("0".."9"), reads block 1 and checks it starts with "VOLA",
; then writes that block back to block 2. The exit code says how far it got:
;   0   everything worked
;   N   OpenDevice failed with io_Error N (32 = no such unit, 50 = no board)
;   21  the read failed
;   22  the read returned the wrong bytes
;   N   the write failed with io_Error N (28 = write protected)
; Used by crates/volamos/tests/disk_e2e.rs (issue #461).
;
; Regenerating: `vasmm68k_mot -Fhunkexe -nosym -o fixtures/scsitest fixtures/scsitest.s`

_LVOOpenDevice  equ     -444
_LVOCloseDevice equ     -450
_LVODoIO        equ     -456

        section code,code

start:
        movem.l d2-d7/a2-a6,-(sp)
        move.l  a0,a2                   ; the argument string
        move.l  4.w,a6
        lea     -560(sp),sp
        move.l  sp,a3                   ; a3 = IOStdReq (48 bytes)
        lea     48(sp),a4               ; a4 = 512-byte buffer
        move.l  a3,a0
        moveq   #11,d0
.clear: clr.l   (a0)+
        dbra    d0,.clear
        moveq   #0,d0
        move.b  (a2),d0
        sub.b   #'0',d0                 ; the unit number
        lea     devname(pc),a0
        move.l  a3,a1
        moveq   #0,d1
        jsr     _LVOOpenDevice(a6)
        tst.l   d0
        bne.s   .out

        move.w  #2,28(a3)               ; CMD_READ, block 1
        move.l  #512,36(a3)
        move.l  a4,40(a3)
        move.l  #512,44(a3)
        move.l  a3,a1
        jsr     _LVODoIO(a6)
        moveq   #21,d5
        tst.l   d0
        bne.s   .close
        moveq   #22,d5
        cmp.l   #$564F4C41,(a4)         ; "VOLA"
        bne.s   .close

        move.w  #3,28(a3)               ; CMD_WRITE the same bytes to block 2
        move.l  #1024,44(a3)
        move.l  a3,a1
        jsr     _LVODoIO(a6)
        move.l  d0,d5
.close:
        move.l  a3,a1
        jsr     _LVOCloseDevice(a6)
        move.l  d5,d0
.out:
        lea     560(sp),sp
        movem.l (sp)+,d2-d7/a2-a6
        rts

devname:        dc.b    "scsi.device",0
