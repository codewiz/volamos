#!/usr/bin/env python3
"""Checks the raw instruction words in probe_asm.S against what the toolchain's assembler produces
for the same mnemonics, for the tests added from the 68010 on. The probe uses raw words so that it
does not depend on what an assembler knows of the CPU; this is how the words are known to be right.

    check_encodings.py            (M68K_BIN names the toolchain's bin directory)

Add a line to the table below when adding a test. Trailing zero padding in the dump is ignored.
"""
import subprocess, sys, re, tempfile
import os
BIN=os.environ.get("M68K_BIN", "/opt/m68k-amigaos-gcc-16.2/bin")
AS=BIN+"/m68k-amigaos-as"
OD=BIN+"/m68k-amigaos-objdump"
# (mnemonic, expected words, assembler cpu flags)
T=[
("jmp (%a1)","4ED1","-m68060"),
("move.w #4,%ccr; trapeq","44FC0004 57FC","-m68060"),
("move.w #4,%ccr; trapeq.w #0x1234","44FC0004 57FA1234","-m68060"),
("trapf","51FC","-m68060"),
("rtd #4","4E740004","-m68060"),
("subq.l #4,%sp","598F","-m68060"),
("chk2.l (%a0),%d0","04D00800","-m68060"),
("divs.l %d0,%d1","4C401801","-m68060"),
("divu.l %d0,%d1","4C401001","-m68060"),
("divs.l %d0,%d2:%d1","4C401C02","-m68060"),
("mulu.l %d0,%d2:%d1","4C001402","-m68060"),
("cas.w %d0,%d1,(%a1)","0CD10040","-m68060"),
("cas2.l %d0:%d1,%d2:%d3,(%a0):(%a2)","0EFC8080 A0C1","-m68060"),
("moves.l (%a0),%d0","0E900000","-m68060"),
("pflusha","F0002400","-m68030"),
("cpusha %dc","F478","-m68040"),
("move16 (%a0)+,(%a1)+","F6209000","-m68040"),
("fmove.l %d2,%fpcr","F2029000","-m68060"),
("fmove.l %d2,%fpsr","F2028800","-m68060"),
("fmove.l %fpsr,%d0","F200A800","-m68060"),
("fmove.l %fpiar,%d1","F201A400","-m68060"),
("fmove.x (%a2),%fp0","F2124800","-m68060"),
("fmove.x (%a2),%fp1","F2124880","-m68060"),
("fmove.x %fp0,(%a0)","F2106800","-m68060"),
("fadd.x %fp1,%fp0","F2000422","-m68060"),
("fdiv.x %fp1,%fp0","F2000420","-m68060"),
("fsqrt.x %fp0","F2000004","-m68060"),
("fcmp.x %fp1,%fp0","F2000438","-m68060"),
("ftst.x %fp0","F200003A","-m68060"),
("fint.x %fp0","F2000001","-m68060"),
("fintrz.x %fp0","F2000003","-m68060"),
("fsin.x %fp0","F200000E","-m68060"),
("fetoxm1.x %fp0","F2000008","-m68060"),
("flognp1.x %fp0","F2000006","-m68060"),
("fscale.x %fp1,%fp0","F2000426","-m68060"),
("frem.x %fp1,%fp0","F2000425","-m68060"),
("fmod.x %fp1,%fp0","F2000421","-m68060"),
("fgetexp.x %fp0","F200001E","-m68060"),
("fmovecr.x #0,%fp0","F2005C00","-m68060"),
("fmovecr.x #0xc,%fp0","F2005C0C","-m68060"),
("fmovecr.x #0xf,%fp0","F2005C0F","-m68060"),
("fmovecr.x #0x32,%fp0","F2005C32","-m68060"),
("fmovecr.x #0x33,%fp0","F2005C33","-m68060"),
("lea 8(%a0),%a2","45E80008","-m68060"),
("pea 1f(%pc); rtd #4; 1:","487A0006 4E740004","-m68060"),
]
bad=0
work = tempfile.mkdtemp(prefix="cpuprobe-enc-")
for ins,exp,cpu in T:
    open(work+"/t.s","w").write(".text\n"+"\n".join(ins.split(";"))+"\n")
    r=subprocess.run([AS,cpu,"-m68881","-o",work+"/t.o",work+"/t.s"],capture_output=True,text=True)
    if r.returncode: print("ASM FAIL",ins,r.stderr.strip()[:100]); bad+=1; continue
    out=subprocess.run([OD,"-s","-j",".text",work+"/t.o"],capture_output=True,text=True).stdout
    hexs=""
    for line in out.splitlines():
        m=re.match(r"\s+[0-9a-f]+ ((?:[0-9a-f]{1,8} ?)+)",line)
        if m: hexs+=m.group(1).replace(" ","").upper()
    words=[hexs]
    got="".join(words); want=exp.replace(" ","").upper()
    got=got[:len(want)] if got[len(want):].strip("0")=="" else got
    if got!=want: print("MISMATCH",ins,"got",got,"want",want); bad+=1
print("checked",len(T),"bad",bad)
