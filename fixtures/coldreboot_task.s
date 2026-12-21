; coldreboot_task.s -- issue-free fixture for volamos (vasm mot syntax): ColdReboot called from
; a second task ends the whole run, the main task, which is waiting for ever, included.
;
; The main task makes a task (amiga.lib's CreateTask, as in addtask.s) and Wait(0)s. The
; task calls ColdReboot. The run must end with status 0; "main woke" is printed if the main
; task is ever allowed to go on.
;
;   vasmm68k_mot -Fhunkexe -nosym -o fixtures/coldreboot_task fixtures/coldreboot_task.s

STACKSIZE       equ     4096
NT_TASK         equ     1

        section code

start:
        move.l  4,a6
        move.l  #dosname,a1
        moveq   #0,d0
        jsr     -552(a6)                ; OpenLibrary("dos.library",0)
        move.l  d0,a5
        lea     child,a2
        bsr     maketask
        tst.l   d0
        beq     fail
        moveq   #0,d0
        jsr     -318(a6)                ; Wait(0): never returns
        move.l  a5,a6
        move.l  #wokemsg,d1
        jsr     -948(a6)                ; PutStr("main woke\n")
        moveq   #5,d0
        rts
fail:
        moveq   #6,d0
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

; child -- reset the machine.
child:
        move.l  4,a6
        jsr     -726(a6)                ; ColdReboot
        rts

        section data

dosname:
        dc.b    "dos.library",0
        even
tname:
        dc.b    "coldreboot.child",0
        even
wokemsg:
        dc.b    "main woke",10,0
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
