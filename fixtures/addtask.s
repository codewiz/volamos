; addtask.s -- issue #461 fixture for volamos (vasm mot syntax).
;
; End-to-end coverage, through a real hunk-loaded program run by the
; actual `volamos` CLI, for exec.library's AddTask/RemTask as amiga.lib's
; CreateTask() uses them (exectask.rs): devsoak's workers, auditor and
; invariant task are all CreateTask() tasks that Signal() a handshake back
; to the main task, which Wait()s for it.
;
; `maketask` below is amiga.lib's CreateTask() spelled out (the NDK's
; libnix reimplementation, sources/amiga/misc/CreateTask.c): one
; AllocEntry() for the struct Task (92 bytes, MEMF_PUBLIC|MEMF_CLEAR) and
; the stack (MEMF_CLEAR), ln_Type = NT_TASK, tc_SPReg = tc_SPUpper = stack
; top, tc_SPLower = stack bottom, NewList(&tc_MemEntry) + AddHead() of the
; MemList, then AddTask(task, initialPC, NULL) -- a NULL finalPC, so exec's
; default finaliser (RemTask(NULL)) ends the task when its code returns,
; and frees the MemList, i.e. the TCB and stack, as it does.
;
; What it checks:
;
;   1. AllocSignal(-1) for the handshake signal (exit 1 if none).
;   2. maketask(child1): child1 increments `counter`, Signal()s the main
;      task and returns (into the default finaliser). The main task
;      Wait()s for the signal (exit 2 if the task couldn't be made) and
;      expects counter == 1 (exit 3) -- the task really ran, on its own
;      stack, before the main task resumed.
;   3. maketask(child2): child2 increments `counter`, Signal()s, then
;      Wait(0)s forever (devsoak's watchdog park). After the handshake the
;      main task RemTask()s it -- removing a task blocked in Wait -- and
;      expects counter == 2 (exit 4).
;   4. FreeSignal, PutStr("addtask ok\n"), exit 0.
;
; Every failure path PutStrs the fixed "ERR\n" marker (the filetest.s
; convention) and exits with the distinct code above.
;
; --- Calling convention this fixture relies on ---
;
; Real startup (same as filetest.s/exectest.s): A6 = AbsExecBase from
; address 4, OpenLibrary("dos.library", 0) kept in A5 as storage, and A6
; swapped to the right base before every jsr (see exectest.s for why that
; matters on real Kickstart). The child tasks reload A6 from address 4
; themselves: "A task's initial registers are set to zero (except the
; PC)" (NDK 3.2 exec.doc, AddTask).
;
; --- Regenerating fixtures/addtask ---
;
;   vasmm68k_mot -Fhunkexe -nosym -o fixtures/addtask fixtures/addtask.s

STACKSIZE       equ     4096
NT_TASK         equ     1

        section code

start:
        move.l  4,a6                    ; A6 = AbsExecBase
        move.l  #dosname,a1
        moveq   #0,d0
        jsr     -552(a6)                ; OpenLibrary("dos.library",0)
        move.l  d0,a5                   ; A5 = dos.library base (storage)

        sub.l   a1,a1
        jsr     -294(a6)                ; FindTask(NULL)
        move.l  d0,maintask

; --- 1. the handshake signal ---
        moveq   #-1,d0
        jsr     -330(a6)                ; AllocSignal(-1)
        tst.l   d0
        bmi     fail1
        move.l  d0,signum
        moveq   #1,d1
        lsl.l   d0,d1
        move.l  d1,sigmask

; --- 2. a task that runs, signals and returns into the finaliser ---
        lea     child1,a2
        bsr     maketask
        tst.l   d0
        beq     fail2
        move.l  sigmask,d0
        jsr     -318(a6)                ; Wait(sigmask)
        cmpi.l  #1,counter
        bne     fail3

; --- 3. a task that parks in Wait(0) and is RemTask()ed from outside ---
        lea     child2,a2
        bsr     maketask
        tst.l   d0
        beq     fail2
        move.l  d0,a4                   ; A4 = child2's task
        move.l  sigmask,d0
        jsr     -318(a6)                ; Wait(sigmask)
        move.l  a4,a1
        jsr     -288(a6)                ; RemTask(child2)
        cmpi.l  #2,counter
        bne     fail4

; --- 4. done ---
        move.l  signum,d0
        jsr     -336(a6)                ; FreeSignal
        move.l  a5,a6
        move.l  #okmsg,d1
        jsr     -948(a6)                ; PutStr("addtask ok\n")
        moveq   #0,d0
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

; maketask -- amiga.lib CreateTask("addtask.child", 0, A2, STACKSIZE).
; In: A6 = ExecBase, A2 = initial PC. Out: D0 = the task, or 0.
; Clobbers A0/A1/A3.
maketask:
        move.l  a2,-(sp)
        lea     template,a0
        jsr     -222(a6)                ; AllocEntry(template)
        btst    #31,d0
        bne     .fail
        move.l  d0,a3                   ; A3 = the new MemList
        move.l  16(a3),a1               ; A1 = ml_ME[0].me_Addr = the task
        move.b  #NT_TASK,8(a1)          ; ln_Type
        move.l  #tname,10(a1)           ; ln_Name
        move.l  24(a3),d0               ; ml_ME[1].me_Addr = the stack
        move.l  d0,58(a1)               ; tc_SPLower
        add.l   #STACKSIZE,d0
        move.l  d0,54(a1)               ; tc_SPReg
        move.l  d0,62(a1)               ; tc_SPUpper
        lea     74(a1),a0               ; NewList(&tc_MemEntry):
        move.l  a0,8(a0)                ;   lh_TailPred = &lh_Head
        addq.l  #4,a0
        move.l  a0,-(a0)                ;   lh_Head = &lh_Tail (lh_Tail is 0)
        move.l  a1,-(sp)                ; the task, across AddHead (D0/D1/
                                        ; A0/A1 are exec's scratch registers)
        lea     74(a1),a0
        move.l  a3,a1
        jsr     -240(a6)                ; AddHead(&tc_MemEntry, MemList)
        move.l  (sp)+,a1                ; A1 = the task
        move.l  (sp)+,a2                ; A2 = initial PC
        sub.l   a3,a3                   ; A3 = NULL finalPC
        jsr     -282(a6)                ; AddTask(task, initialPC, NULL)
        rts
.fail:
        moveq   #0,d0
        addq.l  #4,sp
        rts

; child1 -- count, signal main, return into exec's default finaliser.
child1:
        move.l  4,a6
        addq.l  #1,counter
        move.l  maintask,a1
        move.l  sigmask,d0
        jsr     -324(a6)                ; Signal(maintask, sigmask)
        rts

; child2 -- count, signal main, park forever; main RemTask()s it.
child2:
        move.l  4,a6
        addq.l  #1,counter
        move.l  maintask,a1
        move.l  sigmask,d0
        jsr     -324(a6)                ; Signal(maintask, sigmask)
        moveq   #0,d0
        jsr     -318(a6)                ; Wait(0): never returns
        rts

        section data

dosname:
        dc.b    "dos.library",0
        even
tname:
        dc.b    "addtask.child",0
        even
okmsg:
        dc.b    "addtask ok",10,0
        even
errmsg:
        dc.b    "ERR",10,0
        even
; AllocEntry template: struct MemList { Node; UWORD ml_NumEntries;
; MemEntry ml_ME[2] } -- the task (MEMF_PUBLIC|MEMF_CLEAR, 92 bytes) and
; the stack (MEMF_CLEAR), as amiga.lib's CreateTask() builds it.
template:
        dc.l    0,0                     ; ln_Succ, ln_Pred
        dc.b    0,0                     ; ln_Type, ln_Pri
        dc.l    0                       ; ln_Name
        dc.w    2                       ; ml_NumEntries
        dc.l    $10001                  ; MEMF_PUBLIC|MEMF_CLEAR
        dc.l    92                      ; sizeof(struct Task)
        dc.l    $10000                  ; MEMF_CLEAR
        dc.l    STACKSIZE
maintask:
        dc.l    0
signum:
        dc.l    0
sigmask:
        dc.l    0
counter:
        dc.l    0
