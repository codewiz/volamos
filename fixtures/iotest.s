; iotest.s -- issue #461 fixture for volamos (vasm mot syntax).
;
; End-to-end coverage, through a real hunk-loaded program run by the
; actual `volamos` CLI, for exec's device I/O (crates/volamos-core/src/
; execio.rs) against timer.device: what DoIO/SendIO/WaitIO/CheckIO/AbortIO
; and amiga.lib's BeginIO (a jump through io_Device-30) do with IOF_QUICK
; and the reply port, per the NDK 3.2 exec.doc and amiga_lib.doc entries.
;
; What it checks, in order (exit code = the step that failed):
;
;   1. CreateMsgPort, two CreateIORequests, OpenDevice("timer.device", 0).
;      The second request copies io_Device/io_Unit from the first, the
;      usual way to make several.
;   2-5.  SendIO(TR_GETSYSTIME) completes at once and is replied: ln_Type
;      is NT_REPLYMSG and GetMsg takes it off the port (then the port is
;      empty); a WaitIO after that GetMsg returns 0 and is harmless.
;   6. SendIO + WaitIO of TR_GETSYSTIME: WaitIO takes the reply off the
;      port.
;   7-9. DoIO(TR_GETSYSTIME): D0 = 0, io_Flags keeps IOF_QUICK, no message
;      on the port, CheckIO says done.
;   10-11. amiga.lib BeginIO with IOF_QUICK (TR_GETSYSTIME): the flag is
;      kept and no message is posted.
;   12. BeginIO with io_Flags 0: the request is replied to the port.
;   13-14. BeginIO with IOF_QUICK of a 20 ms TR_ADDREQUEST: as on real
;      timer.device the request is asynchronous -- IOF_QUICK cleared and
;      CheckIO says in progress -- so the caller WaitIOs (devsoak's
;      op_do_sync SUBMIT_QUICK idiom): io_Error 0, port empty.
;   15-18. BeginIO with io_Flags 0 of a 50 ms TR_ADDREQUEST: CheckIO says
;      in progress, WaitIO returns 0, CheckIO then says done, and the
;      port is empty.
;   19-20. AbortIO of a pending 10 s TR_ADDREQUEST, through exec and
;      through the device's own -36 vector: WaitIO returns IOERR_ABORTED
;      (-2) at once and the port is empty.
;   21-23. AbortIO of a request already completed (replied, on the port):
;      no effect -- io_Error stays 0 and the port holds it exactly once.
;   24-26. Two tasks with requests in flight at once: the main task sends
;      120 ms and 40 ms requests to its port, a CreateTask-style child
;      (fixtures/addtask.s's `maketask`) sends 90 ms and 10 ms ones to a
;      port of its own, on requests copied from the main task's. Each
;      task's replies arrive shortest first; the child reports success
;      and Signal()s the main task.
;   27. With another task parked in Wait(0), a SendIO(100 ms) + WaitIO
;      that sleeps, then dos.library Delay(10): the Delay still takes its
;      200 ms (measured with TR_GETSYSTIME; at least 150 ms). WaitIO used
;      to leave its sleep's deadline behind for the next Delay to reuse.
;   Then CloseDevice, the cleanup, PutStr("iotest ok\n"), exit 0.
;
; Every failure path PutStrs the fixed "ERR\n" marker (the filetest.s
; convention) and exits with the step's code.
;
; --- Calling convention this fixture relies on ---
;
; Real startup (same as addtask.s): A6 = AbsExecBase from address 4,
; OpenLibrary("dos.library", 0) kept in A5 as storage, and A6 swapped to
; the right base before every jsr. The child task reloads A6 from 4.
;
; --- Regenerating fixtures/iotest ---
;
;   vasmm68k_mot -Fhunkexe -nosym -o fixtures/iotest fixtures/iotest.s

STACKSIZE       equ     4096
NT_TASK         equ     1
NT_REPLYMSG     equ     7
TR_ADDREQUEST   equ     9
TR_GETSYSTIME   equ     10

; struct IORequest / timerequest offsets (exec/io.h, devices/timer.h)
LN_TYPE         equ     8
IO_DEVICE       equ     20
IO_UNIT         equ     24
IO_COMMAND      equ     28
IO_FLAGS        equ     30
IO_ERROR        equ     31
TV_SECS         equ     32
TV_MICRO        equ     36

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

; --- 1. port, requests, OpenDevice ---
        jsr     -666(a6)                ; CreateMsgPort
        move.l  d0,port
        beq     fail1
        move.l  d0,a0
        moveq   #40,d0
        jsr     -654(a6)                ; CreateIORequest(port, 40)
        move.l  d0,tr
        beq     fail1
        move.l  port,a0
        moveq   #40,d0
        jsr     -654(a6)                ; CreateIORequest(port, 40)
        move.l  d0,tr2
        beq     fail1
        move.l  #tdname,a0
        moveq   #0,d0                   ; UNIT_MICROHZ
        move.l  tr,a1
        moveq   #0,d1
        jsr     -444(a6)                ; OpenDevice
        tst.l   d0
        bne     fail1
        move.l  tr,a0
        move.l  tr2,a1
        move.l  IO_DEVICE(a0),IO_DEVICE(a1)
        move.l  IO_UNIT(a0),IO_UNIT(a1)

; --- 2-5. SendIO of a command that completes at once is replied ---
        move.l  tr,a1
        move.w  #TR_GETSYSTIME,IO_COMMAND(a1)
        jsr     -462(a6)                ; SendIO
        move.l  tr,a1
        cmpi.b  #NT_REPLYMSG,LN_TYPE(a1)
        bne     fail2
        move.l  port,a0
        jsr     -372(a6)                ; GetMsg
        cmp.l   tr,d0
        bne     fail3
        bsr     portempty
        bne     fail4
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO, after the GetMsg
        tst.l   d0
        bne     fail5

; --- 6. SendIO + WaitIO takes the reply off the port ---
        move.l  tr,a1
        jsr     -462(a6)                ; SendIO
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO
        tst.l   d0
        bne     fail6
        bsr     portempty
        bne     fail6

; --- 7-9. DoIO completes quick: no message ---
        move.l  tr,a1
        clr.b   IO_FLAGS(a1)
        jsr     -456(a6)                ; DoIO
        tst.l   d0
        bne     fail7
        move.l  tr,a1
        btst    #0,IO_FLAGS(a1)         ; IOF_QUICK kept
        beq     fail7
        bsr     portempty
        bne     fail8
        move.l  tr,a1
        jsr     -468(a6)                ; CheckIO
        cmp.l   tr,d0
        bne     fail9

; --- 10-11. amiga.lib BeginIO with IOF_QUICK: completed inline ---
        move.l  tr,a1
        move.b  #1,IO_FLAGS(a1)
        bsr     beginio
        move.l  tr,a1
        btst    #0,IO_FLAGS(a1)
        beq     fail10
        bsr     portempty
        bne     fail11

; --- 12. BeginIO with io_Flags 0: replied ---
        move.l  tr,a1
        clr.b   IO_FLAGS(a1)
        bsr     beginio
        move.l  port,a0
        jsr     -372(a6)                ; GetMsg
        cmp.l   tr,d0
        bne     fail12

; --- 13-14. BeginIO with IOF_QUICK of a 20 ms TR_ADDREQUEST ---
        move.l  tr,a1
        move.w  #TR_ADDREQUEST,IO_COMMAND(a1)
        clr.l   TV_SECS(a1)
        move.l  #20000,TV_MICRO(a1)
        move.b  #1,IO_FLAGS(a1)
        bsr     beginio
        move.l  tr,a1
        btst    #0,IO_FLAGS(a1)         ; IOF_QUICK cleared: async
        bne     fail13
        jsr     -468(a6)                ; CheckIO: in progress
        tst.l   d0
        bne     fail13
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO
        tst.l   d0
        bne     fail14
        bsr     portempty
        bne     fail14

; --- 15-18. BeginIO with io_Flags 0 of a 50 ms TR_ADDREQUEST ---
        move.l  tr,a1
        move.l  #50000,TV_MICRO(a1)
        clr.b   IO_FLAGS(a1)
        bsr     beginio
        move.l  tr,a1
        jsr     -468(a6)                ; CheckIO: still in progress
        tst.l   d0
        bne     fail15
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO
        tst.l   d0
        bne     fail16
        move.l  tr,a1
        jsr     -468(a6)                ; CheckIO: done
        cmp.l   tr,d0
        bne     fail17
        bsr     portempty
        bne     fail18

; --- 19-20. AbortIO of a pending request, exec's and the -36 vector ---
        move.l  tr,a1
        move.l  #10,TV_SECS(a1)
        clr.l   TV_MICRO(a1)
        jsr     -462(a6)                ; SendIO(10 s)
        move.l  tr,a1
        jsr     -468(a6)                ; CheckIO
        tst.l   d0
        bne     fail19
        move.l  tr,a1
        jsr     -480(a6)                ; AbortIO
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO
        cmpi.l  #-2,d0                  ; IOERR_ABORTED
        bne     fail19
        move.l  tr,a1
        jsr     -462(a6)                ; SendIO(10 s) again
        move.l  tr,a1
        bsr     abortio
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO
        cmpi.l  #-2,d0
        bne     fail20
        bsr     portempty
        bne     fail20

; --- 21-23. AbortIO of a completed request: no effect ---
        move.l  tr,a1
        move.w  #TR_GETSYSTIME,IO_COMMAND(a1)
        jsr     -462(a6)                ; SendIO: replied at once
        move.l  tr,a1
        jsr     -480(a6)                ; AbortIO
        move.l  tr,a1
        tst.b   IO_ERROR(a1)
        bne     fail21
        move.l  port,a0
        jsr     -372(a6)                ; GetMsg
        cmp.l   tr,d0
        bne     fail22
        bsr     portempty               ; replied once, not twice
        bne     fail23

; --- 24-26. requests in flight from two tasks ---
        moveq   #-1,d0
        jsr     -330(a6)                ; AllocSignal(-1)
        tst.l   d0
        bmi     fail24
        move.l  d0,signum
        moveq   #1,d1
        lsl.l   d0,d1
        move.l  d1,sigmask
        lea     child,a2
        bsr     maketask
        tst.l   d0
        beq     fail24
        move.l  tr,a1
        move.w  #TR_ADDREQUEST,IO_COMMAND(a1)
        clr.l   TV_SECS(a1)
        move.l  #120000,TV_MICRO(a1)
        jsr     -462(a6)                ; SendIO(120 ms)
        move.l  tr2,a1
        move.w  #TR_ADDREQUEST,IO_COMMAND(a1)
        clr.l   TV_SECS(a1)
        move.l  #40000,TV_MICRO(a1)
        jsr     -462(a6)                ; SendIO(40 ms)
        move.l  port,a2
        bsr     getone
        cmp.l   tr2,d0
        bne     fail25
        move.l  port,a2
        bsr     getone
        cmp.l   tr,d0
        bne     fail25
        move.l  sigmask,d0
        jsr     -318(a6)                ; Wait for the child's handshake
        cmpi.l  #1,childok
        bne     fail26

; --- 27. a Delay after a WaitIO that slept still waits its full time ---
        lea     parker,a2
        bsr     maketask
        tst.l   d0
        beq     fail27
        move.l  tr,a1
        move.w  #TR_ADDREQUEST,IO_COMMAND(a1)
        clr.l   TV_SECS(a1)
        move.l  #100000,TV_MICRO(a1)
        jsr     -462(a6)                ; SendIO(100 ms)
        move.l  tr,a1
        jsr     -474(a6)                ; WaitIO: sleeps while parker waits
        tst.l   d0
        bne     fail27
        move.l  tr,a1
        move.w  #TR_GETSYSTIME,IO_COMMAND(a1)
        jsr     -456(a6)                ; DoIO(TR_GETSYSTIME)
        move.l  tr,a1
        move.l  TV_SECS(a1),t0secs
        move.l  TV_MICRO(a1),t0micro
        move.l  a6,-(sp)
        move.l  a5,a6
        moveq   #10,d1
        jsr     -198(a6)                ; Delay(10): 200 ms
        move.l  (sp)+,a6
        move.l  tr,a1
        jsr     -456(a6)                ; DoIO(TR_GETSYSTIME)
        move.l  tr,a1
        move.l  TV_MICRO(a1),d0
        sub.l   t0micro,d0              ; D0 = elapsed microseconds
        move.l  TV_SECS(a1),d1
        sub.l   t0secs,d1
.secs:  tst.l   d1
        ble     .counted
        add.l   #1000000,d0
        subq.l  #1,d1
        bra     .secs
.counted:
        cmp.l   #150000,d0
        blt     fail27

; --- done ---
        move.l  tr,a1
        jsr     -450(a6)                ; CloseDevice
        move.l  tr,a0
        jsr     -660(a6)                ; DeleteIORequest
        move.l  tr2,a0
        jsr     -660(a6)                ; DeleteIORequest
        move.l  port,a0
        jsr     -672(a6)                ; DeleteMsgPort
        move.l  signum,d0
        jsr     -336(a6)                ; FreeSignal
        move.l  a5,a6
        move.l  #okmsg,d1
        jsr     -948(a6)                ; PutStr("iotest ok\n")
        moveq   #0,d0
        rts

fail1:  moveq   #1,d0
        bra     failout
fail2:  moveq   #2,d0
        bra     failout
fail3:  moveq   #3,d0
        bra     failout
fail4:  moveq   #4,d0
        bra     failout
fail5:  moveq   #5,d0
        bra     failout
fail6:  moveq   #6,d0
        bra     failout
fail7:  moveq   #7,d0
        bra     failout
fail8:  moveq   #8,d0
        bra     failout
fail9:  moveq   #9,d0
        bra     failout
fail10: moveq   #10,d0
        bra     failout
fail11: moveq   #11,d0
        bra     failout
fail12: moveq   #12,d0
        bra     failout
fail13: moveq   #13,d0
        bra     failout
fail14: moveq   #14,d0
        bra     failout
fail15: moveq   #15,d0
        bra     failout
fail16: moveq   #16,d0
        bra     failout
fail17: moveq   #17,d0
        bra     failout
fail18: moveq   #18,d0
        bra     failout
fail19: moveq   #19,d0
        bra     failout
fail20: moveq   #20,d0
        bra     failout
fail21: moveq   #21,d0
        bra     failout
fail22: moveq   #22,d0
        bra     failout
fail23: moveq   #23,d0
        bra     failout
fail24: moveq   #24,d0
        bra     failout
fail25: moveq   #25,d0
        bra     failout
fail26: moveq   #26,d0
        bra     failout
fail27: moveq   #27,d0
failout:
        move.l  d0,d7
        move.l  a5,a6
        move.l  #errmsg,d1
        jsr     -948(a6)                ; PutStr("ERR\n")
        move.l  d7,d0
        rts

; portempty -- GetMsg(port); Z set if the port was empty.
portempty:
        move.l  port,a0
        jsr     -372(a6)                ; GetMsg
        tst.l   d0
        rts

; beginio -- amiga.lib BeginIO(A1): jsr DEV_BEGINIO through io_Device.
beginio:
        move.l  a6,-(sp)
        move.l  IO_DEVICE(a1),a6
        jsr     -30(a6)                 ; DEV_BEGINIO
        move.l  (sp)+,a6
        rts

; abortio -- the device's own AbortIO vector, through io_Device.
abortio:
        move.l  a6,-(sp)
        move.l  IO_DEVICE(a1),a6
        jsr     -36(a6)                 ; DEV_ABORTIO
        move.l  (sp)+,a6
        rts

; getone -- the next message at port A2, waiting for one if need be.
; In: A6 = ExecBase, A2 = port. Out: D0 = the message.
getone:
        move.l  a2,a0
        jsr     -372(a6)                ; GetMsg
        tst.l   d0
        bne     .got
        move.l  a2,a0
        jsr     -384(a6)                ; WaitPort
        bra     getone
.got:
        rts

; maketask -- amiga.lib CreateTask("iotest.child", 0, A2, STACKSIZE),
; exactly as in addtask.s. In: A6 = ExecBase, A2 = initial PC. Out: D0 =
; the task, or 0. Clobbers A0/A1/A3.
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
        move.l  a1,-(sp)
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

; child -- a port and two requests of its own, copied from the main
; task's opened one; 90 ms and 10 ms in flight at once, replies taken
; shortest first. childok = 1 on success, 2 on any failure; then Signal
; the main task and return into exec's default finaliser.
child:
        move.l  4,a6
        jsr     -666(a6)                ; CreateMsgPort
        move.l  d0,cport
        beq     .fail
        move.l  d0,a0
        moveq   #40,d0
        jsr     -654(a6)                ; CreateIORequest
        move.l  d0,ctr1
        beq     .fail
        move.l  cport,a0
        moveq   #40,d0
        jsr     -654(a6)                ; CreateIORequest
        move.l  d0,ctr2
        beq     .fail
        move.l  tr,a0
        move.l  ctr1,a1
        move.l  IO_DEVICE(a0),IO_DEVICE(a1)
        move.l  IO_UNIT(a0),IO_UNIT(a1)
        move.w  #TR_ADDREQUEST,IO_COMMAND(a1)
        move.l  #90000,TV_MICRO(a1)
        move.l  ctr2,a1
        move.l  IO_DEVICE(a0),IO_DEVICE(a1)
        move.l  IO_UNIT(a0),IO_UNIT(a1)
        move.w  #TR_ADDREQUEST,IO_COMMAND(a1)
        move.l  #10000,TV_MICRO(a1)
        move.l  ctr1,a1
        jsr     -462(a6)                ; SendIO(90 ms)
        move.l  ctr2,a1
        jsr     -462(a6)                ; SendIO(10 ms)
        move.l  cport,a2
        bsr     getone
        cmp.l   ctr2,d0
        bne     .fail
        move.l  cport,a2
        bsr     getone
        cmp.l   ctr1,d0
        bne     .fail
        move.l  ctr1,a0
        jsr     -660(a6)                ; DeleteIORequest
        move.l  ctr2,a0
        jsr     -660(a6)                ; DeleteIORequest
        move.l  cport,a0
        jsr     -672(a6)                ; DeleteMsgPort
        move.l  #1,childok
        bra     .signal
.fail:
        move.l  #2,childok
.signal:
        move.l  maintask,a1
        move.l  sigmask,d0
        jsr     -324(a6)                ; Signal(maintask, sigmask)
        rts

; parker -- parks in Wait(0) forever, so another task exists while the
; main task sleeps in step 27; still parked when the program exits.
parker:
        move.l  4,a6
        moveq   #0,d0
        jsr     -318(a6)                ; Wait(0): never returns
        rts

        section data

dosname:
        dc.b    "dos.library",0
        even
tdname:
        dc.b    "timer.device",0
        even
tname:
        dc.b    "iotest.child",0
        even
okmsg:
        dc.b    "iotest ok",10,0
        even
errmsg:
        dc.b    "ERR",10,0
        even
; AllocEntry template, as addtask.s's: the task (MEMF_PUBLIC|MEMF_CLEAR,
; 92 bytes) and its stack (MEMF_CLEAR).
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
port:
        dc.l    0
tr:
        dc.l    0
tr2:
        dc.l    0
signum:
        dc.l    0
sigmask:
        dc.l    0
childok:
        dc.l    0
cport:
        dc.l    0
ctr1:
        dc.l    0
ctr2:
        dc.l    0
t0secs:
        dc.l    0
t0micro:
        dc.l    0
