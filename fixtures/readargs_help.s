; readargs_help.s -- issue #203 fixture for volamos (vasm mot syntax).
;
; ReadArgs("NAME/A,COUNT/K/N,FLAG/S") on the command line, and prints what it got:
; "NAME=<the NAME argument>" and exits 0, or "failed" and exits with IoErr(). Run with a
; command line of `?` it shows ReadArgs' help prompt (the template and ": " on
; stdout, then a new command line read from stdin; measured on Kickstart 3.1).
;
;   vasmm68k_mot -Fhunkexe -nosym -o fixtures/readargs_help fixtures/readargs_help.s

        section code

start:
        move.l  4,a6
        move.l  #dosname,a1
        moveq   #0,d0
        jsr     -552(a6)                ; OpenLibrary("dos.library",0)
        move.l  d0,a5
        move.l  a5,a6
        move.l  #template,d1
        move.l  #args,d2
        moveq   #0,d3
        jsr     -798(a6)                ; ReadArgs(template, args, NULL)
        tst.l   d0
        beq.s   fail
        move.l  #namemsg,d1
        jsr     -948(a6)                ; PutStr("NAME=")
        move.l  args,d1
        jsr     -948(a6)                ; PutStr(NAME)
        move.l  #nl,d1
        jsr     -948(a6)                ; PutStr("\n")
        moveq   #0,d0
        rts
fail:
        jsr     -132(a6)                ; IoErr()
        move.l  d0,d7
        move.l  #failmsg,d1
        jsr     -948(a6)                ; PutStr("failed\n")
        move.l  d7,d0
        rts

        section data

dosname:
        dc.b    "dos.library",0
        even
template:
        dc.b    "NAME/A,COUNT/K/N,FLAG/S",0
        even
namemsg:
        dc.b    "NAME=",0
        even
nl:
        dc.b    10,0
        even
failmsg:
        dc.b    "failed",10,0
        even
args:
        dc.l    0,0,0
