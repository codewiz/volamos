; openrace_failinit_lib.s -- issue #552 fixture for volamos (vasm mot syntax): the
; testlib.s library (`openrace.library` here), whose InitFunc takes a while:
; it opens dos.library and Delay()s 5 ticks (100 ms) before it returns, so
; the task that is opening it blocks inside the init routine and another task
; runs. `fixtures/openrace.s` is the program that opens it from two tasks.
;
; This one differs from openrace_lib.s in the one thing: after its Delay the init returns NULL, refusing the
; load, for the waiting task to wake and try again.
; Regenerating: `vasmm68k_mot -Fhunkexe -nosym -o fixtures/openrace_failinit_lib fixtures/openrace_failinit_lib.s`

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
        dc.l    ExpungeFunc
        dc.l    ReservedFunc
        dc.l    UserFunc
        dc.l    AddFunc
        dc.l    -1                       ; terminator

InitFunc:
        ; D0=libBase, A0=segList (BPTR), A6=ExecBase.
        movem.l d0/a0/a2/a3/a6,-(sp)
        move.l  d0,a2                    ; a2 = libBase
        move.l  a6,a3                    ; a3 = ExecBase
        move.w  #INIT_MARKER,LIB_REVISION_OFFSET(a2)
        move.l  a0,SEGLIST_MARKER_OFFSET(a2)
        lea     DosName(pc),a1
        moveq   #0,d0
        jsr     -552(a6)                 ; OpenLibrary("dos.library", 0)
        tst.l   d0
        beq.s   NoDos
        move.l  d0,a6
        moveq   #5,d1
        jsr     -198(a6)                 ; Delay(5): this task blocks here
        move.l  a6,a1
        move.l  a3,a6
        jsr     -414(a6)                 ; CloseLibrary(dos)
NoDos:
        movem.l (sp)+,d0/a0/a2/a3/a6
        moveq   #0,d0                    ; refuse the load
        rts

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

DosName:
        dc.b    "dos.library",0
        even
LibName:
        dc.b    "openrace.library",0
        even
LibIdString:
        dc.b    "openrace.library 1.0",0
        even
EndCode:
