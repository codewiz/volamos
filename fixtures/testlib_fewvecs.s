; testlib_fewvecs.s -- issue #655 fixture for volamos (vasm mot syntax): testlib.s with a
; vector table of only two entries (Open and Close), which the runtime refuses to load
; as a library: Expunge's vector, at `base - 18`, would not be the library's.
;
; Regenerating: `vasmm68k_mot -Fhunkexe -nosym -o fixtures/testlib_fewvecs fixtures/testlib_fewvecs.s`

LIB_REVISION_OFFSET    equ     22
LIB_OPENCNT_OFFSET     equ     32
SEGLIST_MARKER_OFFSET  equ     36
ALLOCMEM_MARKER_OFFSET equ     40
LIB_DATA_SIZE          equ     44      ; >= 34 (struct Library) + 2 marker longwords
INIT_MARKER            equ     $2A2A
_LVOAllocMem           equ     -198

        section code

start:
        moveq   #0,d0
        rts

Resident:
        dc.w    $4AFC                  ; RTC_MATCHWORD
        dc.l    Resident                ; RT_MATCHTAG
        dc.l    EndCode                 ; RT_ENDSKIP (unused by execlib.rs)
        dc.b    $80                     ; RT_FLAGS = RTF_AUTOINIT
        dc.b    1                       ; RT_VERSION
        dc.b    9                       ; RT_TYPE = NT_LIBRARY
        dc.b    0                       ; RT_PRI
        dc.l    LibName                 ; RT_NAME
        dc.l    LibIdString              ; RT_IDSTRING
        dc.l    AutoInitTab              ; RT_INIT

AutoInitTab:
        dc.l    LIB_DATA_SIZE            ; dSize
        dc.l    VecTable                 ; vectors (absolute-pointer form)
        dc.l    0                        ; structure (NULL -- no InitStruct)
        dc.l    InitFunc                 ; initFunc

VecTable:
        dc.l    OpenFunc
        dc.l    CloseFunc
        dc.l    -1                       ; terminator: only two vectors

InitFunc:
        ; D0=libBase, A0=segList (BPTR), A6=ExecBase.
        movem.l d0/a0/a2/a6,-(sp)
        move.l  d0,a2                    ; a2 = libBase, kept across the call below --
                                          ; A1 is a caller-clobbered ("scratch")
                                          ; register per the RKRM calling convention
                                          ; (D0/D1/A0/A1), so it can't be trusted to
                                          ; survive the AllocMem call below on real
                                          ; hardware; A2 is callee-saved, like every
                                          ; other library-base-across-a-call fixture
                                          ; convention (see libcall.s's A3/A4/A5).
        move.w  #INIT_MARKER,LIB_REVISION_OFFSET(a2)
        move.l  a0,SEGLIST_MARKER_OFFSET(a2)
        moveq   #4,d0                    ; AllocMem(4, MEMF_ANY) -- proves the
        moveq   #0,d1                    ; trampoline supports a nested library
        jsr     _LVOAllocMem(a6)         ; call mid-initFunc (plan's L2 point)
        move.l  d0,ALLOCMEM_MARKER_OFFSET(a2)
        movem.l (sp)+,d0/a0/a2/a6        ; restore original D0 (libBase)/A0/A2/A6
        rts                              ; return libBase in D0, per MakeLibrary's contract

OpenFunc:
        addq.w  #1,LIB_OPENCNT_OFFSET(a6)
        move.l  a6,d0
        rts

CloseFunc:
        subq.w  #1,LIB_OPENCNT_OFFSET(a6)
        bne.w   CloseStillOpen           ; .w forces vasm's long (16-bit
                                          ; displacement) branch encoding --
                                          ; matches gen_testlib.py's
                                          ; CodeBuilder.branch(), which
                                          ; always emits that form (see
                                          ; amiga_asm.py's own comment on
                                          ; the word-form branch opcode
                                          ; bases); without the suffix vasm
                                          ; auto-shortens this particular
                                          ; branch to its 1-word short form
                                          ; since the displacement fits,
                                          ; which would desync the two
                                          ; builds' byte layout.
        move.l  SEGLIST_MARKER_OFFSET(a6),d0   ; last close: hand back the
        rts                                     ; segList InitFunc stored
CloseStillOpen:
        moveq   #0,d0
        rts

ExpungeFunc:
        moveq   #0,d0
        rts

ReservedFunc:
        moveq   #0,d0
        rts

UserFunc:
        moveq   #42,d0
        rts

AddFunc:
        add.l   d1,d0                    ; D0 = D0 + D1
        rts

LibName:
        dc.b    "test.library",0
        even
LibIdString:
        dc.b    "test.library 1.0",0
        even
EndCode:
