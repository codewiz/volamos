; multihunk.s -- the source that fixtures/multihunk's LINE debug blocks name,
; for gdb to show. fixtures/gen_multihunk.py writes the executable, with no
; assembler: two code hunks, the first calling a routine in the second.
; The line numbers matter: they are the ones in the LINE blocks.







main:   jsr     helper          ; line 12 (hunk 0): the call, through a reloc
        moveq   #0,d0           ; line 13
        rts                     ; line 14













helper: moveq   #7,d0           ; line 28 (hunk 1)
        addq.l  #1,d0           ; line 29
        moveq   #0,d0           ; line 30: the exit code
        rts                     ; line 31
