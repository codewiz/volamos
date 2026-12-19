; testdev.s -- fixture for volamos: a tiny hand-authored RTF_AUTOINIT
; NT_DEVICE (vasm mot syntax), loaded by OpenDevice from DEVS: (issue #629).
; Like testlib.s, but with the device calling convention: Open takes
; D0 = unit, A1 = the IORequest, D1 = flags and answers in io_Error
; (and io_Device); Close takes A1 = the IORequest and returns 0 or, when
; the last opener has gone, the segList (the delayed expunge).
;
; Unit 0 opens; any other unit is refused with IOERR_OPENFAIL (-1) and
; io_Device NULL. InitFunc stores a marker in lib_Revision and the flags of
; the last Open in a data cell, so a client can see that Open really ran
; with the registers exec.doc gives it.
;
; Regenerating: vasmm68k_mot -Fhunkexe -nosym -o fixtures/testdev fixtures/testdev.s
; (fixtures/build_testdev.sh)

LIB_REVISION_OFFSET    equ     22
LIB_OPENCNT_OFFSET     equ     32
SEGLIST_MARKER_OFFSET  equ     36
LASTFLAGS_OFFSET       equ     40
LIB_DATA_SIZE          equ     44
IO_DEVICE_OFFSET       equ     20
IO_UNIT_OFFSET         equ     24
IO_ERROR_OFFSET        equ     31
INIT_MARKER            equ     $D00D

        section code

start:
        moveq   #0,d0
        rts

Resident:
        dc.w    $4AFC
        dc.l    Resident
        dc.l    EndCode
        dc.b    $80                     ; RTF_AUTOINIT
        dc.b    1
        dc.b    3                       ; NT_DEVICE
        dc.b    0
        dc.l    DevName
        dc.l    DevIdString
        dc.l    AutoInitTab

AutoInitTab:
        dc.l    LIB_DATA_SIZE
        dc.l    VecTable
        dc.l    0
        dc.l    InitFunc

VecTable:
        dc.l    OpenFunc
        dc.l    CloseFunc
        dc.l    ExpungeFunc
        dc.l    ReservedFunc
        dc.l    BeginIOFunc
        dc.l    AbortIOFunc
        dc.l    -1

InitFunc:
        ; D0 = base, A0 = segList; D0 comes back unchanged.
        move.l  d0,a1
        move.w  #INIT_MARKER,LIB_REVISION_OFFSET(a1)
        move.l  a0,SEGLIST_MARKER_OFFSET(a1)
        rts

OpenFunc:
        ; D0 = unit, A1 = IORequest, D1 = flags, A6 = device base
        move.l  d1,LASTFLAGS_OFFSET(a6)
        tst.l   d0
        bne.s   OpenRefuse
        addq.w  #1,LIB_OPENCNT_OFFSET(a6)
        move.l  d0,IO_UNIT_OFFSET(a1)
        move.l  a6,IO_DEVICE_OFFSET(a1)
        clr.b   IO_ERROR_OFFSET(a1)
        rts
OpenRefuse:
        move.b  #-1,IO_ERROR_OFFSET(a1)
        clr.l   IO_DEVICE_OFFSET(a1)
        rts

CloseFunc:
        ; A1 = IORequest, A6 = device base
        subq.w  #1,LIB_OPENCNT_OFFSET(a6)
        bne.s   CloseStillOpen
        move.l  SEGLIST_MARKER_OFFSET(a6),d0
        rts
CloseStillOpen:
        moveq   #0,d0
        rts

ExpungeFunc:
        moveq   #0,d0
        rts

ReservedFunc:
        moveq   #0,d0
        rts

BeginIOFunc:
        rts

AbortIOFunc:
        moveq   #0,d0
        rts

DevName:
        dc.b    "test.device",0
        even
DevIdString:
        dc.b    "test.device 1.0",0
        even
EndCode:
