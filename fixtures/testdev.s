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
; I/O: BeginIO (A1 = request, A6 = device) understands three commands, each
; answered the way exec.doc says a device must (a request with IOF_QUICK still
; set is done and gets no reply; any other is replied with ReplyMsg):
;   CMD_ECHO     io_Actual = io_Length, done at once.
;   CMD_HOLD     kept: IOF_QUICK cleared, not replied until a CMD_RELEASE or an
;                AbortIO (which replies it with IOERR_ABORTED).
;   CMD_RELEASE  replies the held request (io_Error 0), then completes itself.
;   CMD_REPLYNOW replies at once even if the caller asked for quick I/O (clearing
;                IOF_QUICK first), as a device that always queues to its own task
;                and answers before BeginIO returns.
; Anything else is IOERR_NOCMD (-3).
;
; Regenerating: vasmm68k_mot -Fhunkexe -nosym -o fixtures/testdev fixtures/testdev.s
; (fixtures/build_testdev.sh)

LIB_REVISION_OFFSET    equ     22
LIB_OPENCNT_OFFSET     equ     32
SEGLIST_MARKER_OFFSET  equ     36
LASTFLAGS_OFFSET       equ     40
HELD_OFFSET           equ     44      ; the request HOLD kept
SYSBASE_OFFSET        equ     48      ; ExecBase, for ReplyMsg
LIB_DATA_SIZE          equ     52
IO_COMMAND_OFFSET      equ     28
IO_FLAGS_OFFSET        equ     30
IO_ACTUAL_OFFSET       equ     32
IO_LENGTH_OFFSET       equ     36
_LVOReplyMsg           equ     -378
CMD_ECHO               equ     100
CMD_HOLD               equ     101
CMD_RELEASE            equ     102
CMD_REPLYNOW           equ     103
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
        move.l  a6,SYSBASE_OFFSET(a1)
        clr.l   HELD_OFFSET(a1)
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
        clr.b   IO_ERROR_OFFSET(a1)
        move.w  IO_COMMAND_OFFSET(a1),d0
        cmp.w   #CMD_ECHO,d0
        beq.s   DoEcho
        cmp.w   #CMD_HOLD,d0
        beq.s   DoHold
        cmp.w   #CMD_RELEASE,d0
        beq.s   DoRelease
        cmp.w   #CMD_REPLYNOW,d0
        beq.s   DoReplyNow
        move.b  #-3,IO_ERROR_OFFSET(a1)         ; IOERR_NOCMD
        bra.s   Complete

DoEcho:
        move.l  IO_LENGTH_OFFSET(a1),IO_ACTUAL_OFFSET(a1)
        bra.s   Complete

DoReplyNow:
        bclr    #0,IO_FLAGS_OFFSET(a1)
        bra.s   Reply

DoHold:
        bclr    #0,IO_FLAGS_OFFSET(a1)          ; kept: not quick any more
        move.l  a1,HELD_OFFSET(a6)
        rts

DoRelease:
        move.l  HELD_OFFSET(a6),d0
        beq.s   Complete
        clr.l   HELD_OFFSET(a6)
        move.l  a1,-(sp)
        move.l  d0,a1
        clr.b   IO_ERROR_OFFSET(a1)
        bsr.s   Reply
        move.l  (sp)+,a1
        ; falls into Complete for the CMD_RELEASE request itself

Complete:
        btst    #0,IO_FLAGS_OFFSET(a1)
        bne.s   CompleteQuick
        bra.s   Reply
CompleteQuick:
        rts

Reply:                                          ; ReplyMsg(a1), A6 kept
        move.l  a6,-(sp)
        move.l  SYSBASE_OFFSET(a6),a6
        jsr     _LVOReplyMsg(a6)
        move.l  (sp)+,a6
        rts

AbortIOFunc:
        move.l  HELD_OFFSET(a6),d0
        cmp.l   a1,d0
        bne.s   AbortNothing
        clr.l   HELD_OFFSET(a6)
        move.b  #-2,IO_ERROR_OFFSET(a1)         ; IOERR_ABORTED
        bsr.s   Reply
AbortNothing:
        moveq   #0,d0
        rts

DevName:
        dc.b    "test.device",0
        even
DevIdString:
        dc.b    "test.device 1.0",0
        even
EndCode:
