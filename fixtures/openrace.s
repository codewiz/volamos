; openrace.s -- issue #552 fixture for volamos (vasm mot syntax).
;
; Two tasks open the same disk library while its init routine is blocked.
; `openrace.library` (openrace_lib.s) Delay()s inside its InitFunc, so the
; task opening it is switched out in the middle of the load. The main task
; makes a second task first (amiga.lib's CreateTask, as addtask.s spells it
; out), then opens the library: it blocks in the init, the second task runs and
; opens the same library, then Signal()s the main task with the base it got.
; Exit 0 and "openrace ok" if both got the same base (one load, serialised as
; ramlib does it), else exit 5 and "two copies". With openrace_failinit_lib,
; whose init refuses, exit 6 and "both refused" (the second task waited, loaded
; it itself, and was refused too). Exit 1..4 are set-up failures (see the
; code), each with the "ERR" marker of the other fixtures.
;
;   vasmm68k_mot -Fhunkexe -nosym -o fixtures/openrace fixtures/openrace.s

STACKSIZE       equ     4096
NT_TASK         equ     1

        section code

start:
        move.l  4,a6
        move.l  #dosname,a1
        moveq   #0,d0
        jsr     -552(a6)                ; OpenLibrary("dos.library",0)
        move.l  d0,a5                   ; A5 = dos.library base

        sub.l   a1,a1
        jsr     -294(a6)                ; FindTask(NULL)
        move.l  d0,maintask
        moveq   #-1,d0
        jsr     -330(a6)                ; AllocSignal(-1)
        tst.l   d0
        bmi     fail1
        moveq   #1,d1
        lsl.l   d0,d1
        move.l  d1,sigmask

        lea     child,a2
        bsr     maketask
        tst.l   d0
        beq     fail2

        ; The main task's open: blocks inside the library's init.
        move.l  #libname,a1
        moveq   #0,d0
        jsr     -552(a6)                ; OpenLibrary("openrace.library",0)
        move.l  d0,base1
        move.l  sigmask,d0
        jsr     -318(a6)                ; Wait(sigmask): the second task's open
        tst.l   base1
        bne.s   loaded
        ; The library's init refused (openrace_failinit_lib): the second task,
        ; which waited, then loaded it itself and was refused too.
        tst.l   base2
        bne     fail4
        move.l  a5,a6
        move.l  #refusedmsg,d1
        jsr     -948(a6)                ; PutStr("both refused\n")
        moveq   #6,d0
        rts
loaded:
        tst.l   base2
        beq     fail4
        move.l  base1,d0
        cmp.l   base2,d0
        bne     twocopies

        move.l  a5,a6
        move.l  #okmsg,d1
        jsr     -948(a6)                ; PutStr("openrace ok\n")
        moveq   #0,d0
        rts

twocopies:
        move.l  a5,a6
        move.l  #copiesmsg,d1
        jsr     -948(a6)                ; PutStr("two copies\n")
        moveq   #5,d0
        rts

fail1:  moveq   #1,d0
        bra     fail
fail2:  moveq   #2,d0
        bra     fail
fail3:  moveq   #3,d0
        bra     fail
fail4:  moveq   #4,d0
fail:
        move.l  d0,d7
        move.l  a5,a6
        move.l  #errmsg,d1
        jsr     -948(a6)                ; PutStr("ERR\n")
        move.l  d7,d0
        rts

; maketask -- amiga.lib CreateTask, as in addtask.s.
; In: A6 = ExecBase, A2 = initial PC. Out: D0 = the task, or 0.
maketask:
        move.l  a2,-(sp)
        lea     template,a0
        jsr     -222(a6)                ; AllocEntry(template)
        btst    #31,d0
        bne     .fail
        move.l  d0,a3
        move.l  16(a3),a1
        move.b  #NT_TASK,8(a1)
        move.l  #tname,10(a1)
        move.l  24(a3),d0
        move.l  d0,58(a1)
        add.l   #STACKSIZE,d0
        move.l  d0,54(a1)
        move.l  d0,62(a1)
        lea     74(a1),a0
        move.l  a0,8(a0)
        addq.l  #4,a0
        move.l  a0,-(a0)
        move.l  a1,-(sp)
        lea     74(a1),a0
        move.l  a3,a1
        jsr     -240(a6)                ; AddHead(&tc_MemEntry, MemList)
        move.l  (sp)+,a1
        move.l  (sp)+,a2
        sub.l   a3,a3
        jsr     -282(a6)                ; AddTask(task, initialPC, NULL)
        rts
.fail:
        moveq   #0,d0
        addq.l  #4,sp
        rts

; child -- open the library the main task is in the middle of loading, keep
; the base, tell the main task.
child:
        move.l  4,a6
        move.l  #libname,a1
        moveq   #0,d0
        jsr     -552(a6)                ; OpenLibrary("openrace.library",0)
        move.l  d0,base2
        move.l  maintask,a1
        move.l  sigmask,d0
        jsr     -324(a6)                ; Signal(maintask, sigmask)
        rts

        section data

dosname:
        dc.b    "dos.library",0
        even
libname:
        dc.b    "openrace.library",0
        even
tname:
        dc.b    "openrace.child",0
        even
okmsg:
        dc.b    "openrace ok",10,0
        even
copiesmsg:
        dc.b    "two copies",10,0
        even
refusedmsg:
        dc.b    "both refused",10,0
        even
errmsg:
        dc.b    "ERR",10,0
        even
template:
        dc.l    0,0
        dc.b    0,0
        dc.l    0
        dc.w    2
        dc.l    $10001
        dc.l    92
        dc.l    $10000
        dc.l    STACKSIZE
maintask:
        dc.l    0
sigmask:
        dc.l    0
base1:
        dc.l    0
base2:
        dc.l    0
