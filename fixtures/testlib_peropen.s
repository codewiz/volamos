; testlib_peropen.s -- fixture for a library with per-opener bases (as
; libnix4.library has): its Open returns a copy of the library base, so
; CloseLibrary gets a base other than the library's own. An RTF_AUTOINIT
; library like testlib.s:
;
;   InitFunc     -- stores the segList and the library base in the base.
;   OpenFunc     -- AllocMems lib_NegSize + lib_PosSize bytes, copies the
;                    jump table and the base into them, counts the open in
;                    the library base and returns the per-opener base.
;   CloseFunc    -- called through a per-opener base: frees it, and on the
;                    last close returns the segList to have exec unload the
;                    library. Built with FREE_BASE defined, it first unlinks
;                    and frees the library base, as libnix4.library's
;                    Expunge does.
;   UserFunc     -- the first user vector (LVO -30): returns A6 in D0.
;
; Regenerating:
;   vasmm68k_mot -Fhunkexe -nosym -o fixtures/testlib_peropen fixtures/testlib_peropen.s
;   vasmm68k_mot -Fhunkexe -nosym -DFREE_BASE -o fixtures/testlib_peropen_free fixtures/testlib_peropen.s

LIB_NEGSIZE_OFFSET     equ     16
LIB_POSSIZE_OFFSET     equ     18
LIB_OPENCNT_OFFSET     equ     32
SEGLIST_OFFSET         equ     34
LIBRARY_OFFSET         equ     38
LIB_DATA_SIZE          equ     42      ; struct Library (34) + 2 longwords
_LVOAllocMem           equ     -198
_LVOFreeMem            equ     -210
_LVORemove             equ     -252
_LVOCopyMem            equ     -624

        section code

start:
        moveq   #0,d0
        rts

Resident:
        dc.w    $4AFC                   ; RTC_MATCHWORD
        dc.l    Resident                ; RT_MATCHTAG
        dc.l    EndCode                 ; RT_ENDSKIP
        dc.b    $80                     ; RT_FLAGS = RTF_AUTOINIT
        dc.b    1                       ; RT_VERSION
        dc.b    9                       ; RT_TYPE = NT_LIBRARY
        dc.b    0                       ; RT_PRI
        dc.l    LibName                 ; RT_NAME
        dc.l    LibIdString             ; RT_IDSTRING
        dc.l    AutoInitTab             ; RT_INIT

AutoInitTab:
        dc.l    LIB_DATA_SIZE           ; dSize
        dc.l    VecTable                ; vectors (absolute-pointer form)
        dc.l    0                       ; structure
        dc.l    InitFunc                ; initFunc

VecTable:
        dc.l    OpenFunc
        dc.l    CloseFunc
        dc.l    ExpungeFunc
        dc.l    ReservedFunc
        dc.l    UserFunc
        dc.l    -1

InitFunc:
        ; D0=libBase, A0=segList (BPTR), A6=ExecBase.
        move.l  d0,a1
        move.l  a0,SEGLIST_OFFSET(a1)
        move.l  a1,LIBRARY_OFFSET(a1)
        rts

OpenFunc:
        ; A6 = the library's own base.
        movem.l d2-d3/a2/a6,-(sp)
        move.l  a6,a2
        moveq   #0,d2
        move.w  LIB_NEGSIZE_OFFSET(a2),d2
        moveq   #0,d3
        move.w  LIB_POSSIZE_OFFSET(a2),d3
        add.l   d2,d3                   ; d3 = size of jump table + base
        move.l  4.w,a6
        move.l  d3,d0
        moveq   #0,d1                   ; MEMF_ANY
        jsr     _LVOAllocMem(a6)
        tst.l   d0
        beq.s   OpenDone
        move.l  d0,a1                   ; CopyMem(base - NegSize, copy, size)
        move.l  a2,a0
        sub.l   d2,a0
        move.l  d0,-(sp)
        move.l  d3,d0
        jsr     _LVOCopyMem(a6)
        move.l  (sp)+,d0
        add.l   d2,d0                   ; the copy's base
        addq.w  #1,LIB_OPENCNT_OFFSET(a2)
OpenDone:
        movem.l (sp)+,d2-d3/a2/a6
        rts

CloseFunc:
        ; A6 = the opener's copy.
        movem.l a2/a6,-(sp)
        move.l  LIBRARY_OFFSET(a6),a2
        move.l  a6,a1                   ; FreeMem(copy - NegSize, size)
        moveq   #0,d0
        move.w  LIB_NEGSIZE_OFFSET(a6),d0
        sub.l   d0,a1
        moveq   #0,d1
        move.w  LIB_POSSIZE_OFFSET(a6),d1
        add.l   d1,d0
        move.l  4.w,a6
        jsr     _LVOFreeMem(a6)
        moveq   #0,d0
        subq.w  #1,LIB_OPENCNT_OFFSET(a2)
        bne.s   CloseDone
        move.l  SEGLIST_OFFSET(a2),d0   ; last close: unload the library
    ifd FREE_BASE
        move.l  d0,-(sp)
        move.l  a2,a1                   ; Remove(&library->lib_Node)
        jsr     _LVORemove(a6)
        move.l  a2,a1                   ; FreeMem(library - NegSize, size)
        moveq   #0,d0
        move.w  LIB_NEGSIZE_OFFSET(a2),d0
        sub.l   d0,a1
        moveq   #0,d1
        move.w  LIB_POSSIZE_OFFSET(a2),d1
        add.l   d1,d0
        jsr     _LVOFreeMem(a6)
        move.l  (sp)+,d0
    endc
CloseDone:
        movem.l (sp)+,a2/a6
        rts

ExpungeFunc:
        moveq   #0,d0
        rts

ReservedFunc:
        moveq   #0,d0
        rts

UserFunc:
        move.l  a6,d0
        rts

LibName:
        dc.b    "peropen.library",0
        even
LibIdString:
        dc.b    "peropen.library 1.0",0
        even
EndCode:
