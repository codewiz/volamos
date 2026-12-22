# Changelog

This page tracks major milestones during development, following the
version scheme in `Cargo.toml`.

## [0.28.0](https://github.com/sidick/volamos/compare/v0.27.0...v0.28.0) (2026-12-22)


### Features

* **cli:** --no-sidecars keeps no .uaem metadata sidecars ([#685](https://github.com/sidick/volamos/issues/685)) ([0198a90](https://github.com/sidick/volamos/commit/0198a90aa674b7dd150628670f176e5c6d5f9ce8))
* **cli:** the guest starts in the host's current directory ([#688](https://github.com/sidick/volamos/issues/688)) ([045cc17](https://github.com/sidick/volamos/commit/045cc17d6fdd3c84e1b4fe97d8c0b14a19b14674))
* **dos:** implement SameDevice ([#682](https://github.com/sidick/volamos/issues/682)) ([e758e9f](https://github.com/sidick/volamos/commit/e758e9f44a1cbc0cc120853a3f26be933bf37266))
* **dos:** ReadArgs answers a command line of ? with the template ([#689](https://github.com/sidick/volamos/issues/689)) ([0639037](https://github.com/sidick/volamos/commit/0639037d3dd6c3f305320e9a662254141edd6b32))
* **exec:** ColdReboot ends the run with status 0 and a note ([#694](https://github.com/sidick/volamos/issues/694)) ([41269ff](https://github.com/sidick/volamos/commit/41269ff8812f4b2557e2809f826e93315f6701b1))
* **extras:** cpuprobe -s sends each result to the serial port as it is made ([#674](https://github.com/sidick/volamos/issues/674)) ([a67f594](https://github.com/sidick/volamos/commit/a67f5940c5c39d44d700681d54ad47b95d7f7791))
* **extras:** cpuprobe output file, undefined-flag masks, emulator runs and their results ([#668](https://github.com/sidick/volamos/issues/668)) ([#672](https://github.com/sidick/volamos/issues/672)) ([b4f7f01](https://github.com/sidick/volamos/commit/b4f7f01ad039096f1aa6acd61f69d3dde9ded8cb))
* **extras:** cpuprobe tests for the 68020+ instructions, exception frames and the FPU ([#668](https://github.com/sidick/volamos/issues/668)) ([#671](https://github.com/sidick/volamos/issues/671)) ([fa029a0](https://github.com/sidick/volamos/commit/fa029a0ad1eabcc603fcdd1295bbd08ecfe518f0))
* **extras:** cpuprobe, a program that records how a 680x0 behaves, to compare real hardware with volamos ([#668](https://github.com/sidick/volamos/issues/668)) ([#669](https://github.com/sidick/volamos/issues/669)) ([8a33b9f](https://github.com/sidick/volamos/commit/8a33b9f58bbfe9f2b0b3012ae62bc94e57e0007e))
* **intuition:** implement AllocRemember and FreeRemember ([#677](https://github.com/sidick/volamos/issues/677)) ([df1c7e8](https://github.com/sidick/volamos/commit/df1c7e84bb5fe82d5e2534a885b05dc66305eb97))


### Bug Fixes

* **dos:** MatchFirst/MatchNext follow Kickstart 3.1's chain ([#76](https://github.com/sidick/volamos/issues/76)) ([#695](https://github.com/sidick/volamos/issues/695)) ([c30602a](https://github.com/sidick/volamos/commit/c30602a69d43ba835f4e241a2cf7fdaf4651ea81))
* **dos:** ReadLink gives Amiga names, ExAll clamps sizes, a sidecar read is bounded, non-text host names are left out of listings ([#692](https://github.com/sidick/volamos/issues/692)) ([f0b71fc](https://github.com/sidick/volamos/commit/f0b71fc79fea0344f88fb8431966aa1796d97c11))
* **dos:** the console handler answers ACTION_DISK_INFO as a console ([#696](https://github.com/sidick/volamos/issues/696)) ([e22bd52](https://github.com/sidick/volamos/commit/e22bd527e402a50f3abcf8f339f379f0e2d0c301))
* **exec:** a library loaded from disk is one copy however OpenLibrary spells it ([#686](https://github.com/sidick/volamos/issues/686)) ([c74627c](https://github.com/sidick/volamos/commit/c74627cd06ebf289d86765647c414a7056e17a55))
* **exec:** a second task opening a library mid-load waits for the load and gets its base ([#687](https://github.com/sidick/volamos/issues/687)) ([cbba98a](https://github.com/sidick/volamos/commit/cbba98aa106d33d307cd26e01287d97ea9363794))
* **exec:** cli_CommandName has room for startup code to NUL-terminate it ([#676](https://github.com/sidick/volamos/issues/676)) ([b06f19c](https://github.com/sidick/volamos/commit/b06f19c99152104ff983435f9e52d696a6369ec1))
* **exec:** free calls drop a pending timer request, RemTask(other) ends what waited on it, and four smaller dispatch fixes ([#691](https://github.com/sidick/volamos/issues/691)) ([e6754d4](https://github.com/sidick/volamos/commit/e6754d43d5667f086251c34004fb5f2d9684f45f))
* **exec:** RawDoFmt with a NULL PutChProc uses the default stuffChar ([#681](https://github.com/sidick/volamos/issues/681)) ([92f8ea7](https://github.com/sidick/volamos/commit/92f8ea7330ba1c2df9a358b2e4d89a5ec8b2520c))
* **exec:** TypeOfMem honours mh_Lower, AllocPooled checks its pool, and four smaller core fixes ([#690](https://github.com/sidick/volamos/issues/690)) ([54c1028](https://github.com/sidick/volamos/commit/54c10283bb52a1c9991e01ba60c582c3f0c56545))
* **extras:** cpuprobe emulator scripts wait for a complete result ([#675](https://github.com/sidick/volamos/issues/675)) ([8f8494a](https://github.com/sidick/volamos/commit/8f8494ab0e632c1748a334cee8e346968d5db121))
* **loader:** a library with fewer than three vectors does not load, and an overlay node cannot be numbered over a root hunk ([#693](https://github.com/sidick/volamos/issues/693)) ([9bba65f](https://github.com/sidick/volamos/commit/9bba65f24a592fdab54cdc4e435f9ef6f4d559aa))
* **loader:** load the program as LoadSeg does, as a seglist ([#683](https://github.com/sidick/volamos/issues/683)) ([c69fd8e](https://github.com/sidick/volamos/commit/c69fd8e6e319badea6cf2949135abd20666f84b8))

## [0.27.0](https://github.com/sidick/volamos/compare/v0.26.0...v0.27.0) (2026-12-20)


### Features

* **audio:** --audio plays through the host's audio device (host-audio feature) ([#638](https://github.com/sidick/volamos/issues/638)) ([5f20567](https://github.com/sidick/volamos/commit/5f20567107cd3cdd766eba41f533da298a9f2772))
* **audio:** --audio-stems writes master.wav and one stem per driver start ([#629](https://github.com/sidick/volamos/issues/629)) ([#641](https://github.com/sidick/volamos/issues/641)) ([21b0d81](https://github.com/sidick/volamos/commit/21b0d81ac4f0cd635630eb6d9d851f8d69813de6))
* **audio:** a built-in volamos.audio AHI driver, and --audio-wav to play into a WAV file ([#635](https://github.com/sidick/volamos/issues/635)) ([cdecc62](https://github.com/sidick/volamos/commit/cdecc62328d38d56633e5f7c7f05d826fbc284d3))
* **cli:** --fpsp=data, the 68040/68060 package's work on operands alone ([#578](https://github.com/sidick/volamos/issues/578)) ([a80c6bc](https://github.com/sidick/volamos/commit/a80c6bcc2fad4b917c9f1eae5f6bc0f709080378))
* **exec:** AddPort, RemPort and FindPort keep a public port list ([#630](https://github.com/sidick/volamos/issues/630)) ([c98ae48](https://github.com/sidick/volamos/commit/c98ae482086c9568d7b5fcbb87824cace1f51612))
* **exec:** DoIO/SendIO/AbortIO call a loaded device's own vectors ([#629](https://github.com/sidick/volamos/issues/629)) ([#640](https://github.com/sidick/volamos/issues/640)) ([70c6a2e](https://github.com/sidick/volamos/commit/70c6a2e3c81e583b7856b91aa1ed75edac86177c))
* **exec:** OpenDevice loads a device from DEVS: ([#629](https://github.com/sidick/volamos/issues/629)) ([#639](https://github.com/sidick/volamos/issues/639)) ([5b35356](https://github.com/sidick/volamos/commit/5b353562f69dc5a7991a0bef88dbc9fc1f53ce3f))
* **runtime:** guest-visible waiting follows emulated time under --clock-mhz ([#633](https://github.com/sidick/volamos/issues/633)) ([5181940](https://github.com/sidick/volamos/commit/5181940f3efee2601ca52f766131a959e7b70f36))
* **sanitize:** name the image of a PC in a LoadSeg'd program, library or device ([#648](https://github.com/sidick/volamos/issues/648)) ([#649](https://github.com/sidick/volamos/issues/649)) ([a2d7344](https://github.com/sidick/volamos/commit/a2d7344f40ad5db0a0dfd9dcafbeef42920ef967))
* **vfs:** directory listings add the runtime's own entries, so a real DEVS:AudioModes shows VOLAMOS ([#629](https://github.com/sidick/volamos/issues/629)) ([#643](https://github.com/sidick/volamos/issues/643)) ([d069970](https://github.com/sidick/volamos/commit/d069970fffdd342728720d2a3654f17b5dc566aa))
* **vfs:** virtual files, generated by the runtime, found where the host has none ([#634](https://github.com/sidick/volamos/issues/634)) ([d25a5ad](https://github.com/sidick/volamos/commit/d25a5ad252d2197727fc8397d884bbf18d9ecc6a))


### Bug Fixes

* **audio:** accept a 16-bit mono mixing buffer, as stock ahi.device 4.18 asks for ([#629](https://github.com/sidick/volamos/issues/629)) ([#646](https://github.com/sidick/volamos/issues/646)) ([3733099](https://github.com/sidick/volamos/commit/3733099d066e4c33d3528ada73a930be59c863c0))
* **audio:** live ring drops the oldest frames on overrun, restarts afresh, and finish lets the device tail play ([#642](https://github.com/sidick/volamos/issues/642)) ([588dada](https://github.com/sidick/volamos/commit/588dada8be7489fe92bfed43513a335346b63ba8))
* **backend:** --clock-mhz loses no cycles when a batch runs out of its budget ([#621](https://github.com/sidick/volamos/issues/621)) ([#650](https://github.com/sidick/volamos/issues/650)) ([fdc1e3f](https://github.com/sidick/volamos/commit/fdc1e3fdc755b90eff5abdcb7e3d128ed5aed159))
* **backend:** a wild jump under --jit stops within one limit-check batch, not after a billion instructions ([#655](https://github.com/sidick/volamos/issues/655)) ([#659](https://github.com/sidick/volamos/issues/659)) ([a461841](https://github.com/sidick/volamos/commit/a4618410105ef109a4cc80a380fcf19acec8e515))
* **bsdsocket:** WaitSelect parks its task so the other tasks run ([#651](https://github.com/sidick/volamos/issues/651)) ([#652](https://github.com/sidick/volamos/issues/652)) ([a591bfe](https://github.com/sidick/volamos/commit/a591bfe0ec841da53352973afb24c1c8ef4cee5a))
* **dos:** a .uaem sidecar link, a dangling link into a read-only volume and a volume root can no longer be abused ([#655](https://github.com/sidick/volamos/issues/655)) ([#657](https://github.com/sidick/volamos/issues/657)) ([04f8d71](https://github.com/sidick/volamos/commit/04f8d7105d6a3eff1cfa7044ca817c0de2e3826f))
* **dos:** buffer calls with no room for the NUL write nothing, CreateIORequest checks its arguments, Seek stays within 32 bits ([#655](https://github.com/sidick/volamos/issues/655)) ([#662](https://github.com/sidick/volamos/issues/662)) ([637de61](https://github.com/sidick/volamos/commit/637de6150f15ad7b5738cf803da6e94bc12e083b))
* **dos:** NameFromLock names a lock through an assign from its volume ([#654](https://github.com/sidick/volamos/issues/654)) ([f3e9103](https://github.com/sidick/volamos/commit/f3e91039b9666da83fedac31e92f4568362e526c))
* **dos:** System() and Execute() take redirections off the command line ([#637](https://github.com/sidick/volamos/issues/637)) ([#644](https://github.com/sidick/volamos/issues/644)) ([02a5bed](https://github.com/sidick/volamos/commit/02a5bedebde97e4948395e40be754dec3840cf7d))
* **exec:** a hostile guest can no longer leak the heap, hang the host or panic it through library and task fields ([#658](https://github.com/sidick/volamos/issues/658)) ([3d0496b](https://github.com/sidick/volamos/commit/3d0496bae1b7d815e4490733ee558a3ecadfdd5a))
* **exec:** a refused library open unlinks a base its init added to the list ([#655](https://github.com/sidick/volamos/issues/655)) ([#663](https://github.com/sidick/volamos/issues/663)) ([bab8745](https://github.com/sidick/volamos/commit/bab87453c40bbcf151ce1fbaa296eb7d7990ee05))
* **exec:** tasks are on ExecBase.TaskReady and TaskWait, and FindTask(name) finds them ([#636](https://github.com/sidick/volamos/issues/636)) ([be51d71](https://github.com/sidick/volamos/commit/be51d7174a07f9c0a9664f1a75a7acc4e461dbd4))
* **sanitize:** CopyMem into a redzone, freed block or below SP is reported, and keeps its poison ([#655](https://github.com/sidick/volamos/issues/655)) ([#656](https://github.com/sidick/volamos/issues/656)) ([b81738f](https://github.com/sidick/volamos/commit/b81738f8fd1a3d72c54f33b9f4a4eaa380fcf6c6))
* **utility:** implement PackBoolTags and move utility.library's base off exec's vectors ([#629](https://github.com/sidick/volamos/issues/629)) ([#647](https://github.com/sidick/volamos/issues/647)) ([f690e6d](https://github.com/sidick/volamos/commit/f690e6d4178eafeffadaae65299f102ecf781484))

## [0.26.0](https://github.com/sidick/volamos/compare/v0.25.0...v0.26.0) (2026-12-18)


### Features

* **bsdsocket:** gethostbyname_r and gethostbyaddr_r ([#607](https://github.com/sidick/volamos/issues/607)) ([7581cf3](https://github.com/sidick/volamos/commit/7581cf390413d06ab0635b64be919685be0457e5))
* **bsdsocket:** In_LocalAddr and In_CanForward, and the address conversion API probe ([#612](https://github.com/sidick/volamos/issues/612)) ([746183d](https://github.com/sidick/volamos/commit/746183d0094e7bf1e3893ae5bbff63a6d3ad52b0))
* **bsdsocket:** ObtainInterfaceList, ReleaseInterfaceList and QueryInterfaceTagList ([#613](https://github.com/sidick/volamos/issues/613)) ([ec612e6](https://github.com/sidick/volamos/commit/ec612e6e4671f9f4b34374509e46189e6eb5bef3))
* **bsdsocket:** the local database iterators, and the SBTC_HAVE_* probe tags ([#608](https://github.com/sidick/volamos/issues/608)) ([c331ef2](https://github.com/sidick/volamos/commit/c331ef29dc07fe29ac8432d6ec82fdc2bf961258))
* **cli:** add --profile and --coverage ([#548](https://github.com/sidick/volamos/issues/548)) ([93aaa5e](https://github.com/sidick/volamos/commit/93aaa5ee731fa417851f229f456dc8b48d213295))
* **cli:** cost chip, slow and fast RAM separately under --mem-wait ([#583](https://github.com/sidick/volamos/issues/583)) ([dfd689a](https://github.com/sidick/volamos/commit/dfd689a083f7100a37df4df9283ccfea45aeb234))
* **cli:** per-access chip presets, nanosecond costs and a memory probe ([#585](https://github.com/sidick/volamos/issues/585)) ([47fabdc](https://github.com/sidick/volamos/commit/47fabdcb03f904dc6f09e6c2f9ff0cc1fd07d2e6))
* **cli:** report a resized host terminal to the guest (aSRE class 12) ([#577](https://github.com/sidick/volamos/issues/577)) ([774c0cf](https://github.com/sidick/volamos/commit/774c0cf7b3f40a3e9e93750e4e5593683a1fe1ea))
* **cli:** reproducible wall clock with --date and SOURCE_DATE_EPOCH ([#533](https://github.com/sidick/volamos/issues/533)) ([dc22fae](https://github.com/sidick/volamos/commit/dc22fae082e4ab8af9080409fe28694d2ca81cfc))
* **cli:** stop in gdb at a sanitizer violation ([#537](https://github.com/sidick/volamos/issues/537)) ([6dd185a](https://github.com/sidick/volamos/commit/6dd185acc5b07f6259d651f70dc50758535648f1))
* **cli:** write a machine-readable report of the run with --report-json ([#546](https://github.com/sidick/volamos/issues/546)) ([71e3ae1](https://github.com/sidick/volamos/commit/71e3ae1469802c0e6391f7684e580a446bfbcf78))
* **cli:** write the run's samples as a Geiger profile ([#588](https://github.com/sidick/volamos/issues/588)) ([c199ef9](https://github.com/sidick/volamos/commit/c199ef92f1b2442de10244ecbdb31d2cefe509ec))
* **dos:** call the guest hook in ExAll's eac_MatchFunc ([#535](https://github.com/sidick/volamos/issues/535)) ([2acc571](https://github.com/sidick/volamos/commit/2acc571d6224e7e32787c8f79736e62483c419e9))
* **dos:** guest-handled FileHandles get packets, and a synchronous System() runs in-process with them ([#620](https://github.com/sidick/volamos/issues/620)) ([1a4e219](https://github.com/sidick/volamos/commit/1a4e2192468533efd9a20160f248afab75f01195))
* **dos:** the Shell's built-in Run, for System(), SystemTagList() and Execute() ([#598](https://github.com/sidick/volamos/issues/598)) ([c546854](https://github.com/sidick/volamos/commit/c546854f3ea15205f54e6f3f8f009c64fb61f0fc))
* **exec:** call tc_Launch the way exec's dispatcher does ([#617](https://github.com/sidick/volamos/issues/617)) ([bde8f62](https://github.com/sidick/volamos/commit/bde8f620a7c9d7396eeba21c19030c3388cee43b))
* **exec:** deliver CPU exceptions to the task's tc_TrapCode ([#563](https://github.com/sidick/volamos/issues/563)) ([40603ac](https://github.com/sidick/volamos/commit/40603ac650a5f1e22750a84c9bf24a53a2cab5a0))
* **exec:** run tasks in user mode, with a supervisor stack ([#619](https://github.com/sidick/volamos/issues/619)) ([ddb46c4](https://github.com/sidick/volamos/commit/ddb46c4065c90807845c14dd6befdc7185285d2e))
* **graphics:** LoadRGB4, GetRGB4 and VBeamPos, and a ColorMap for the screen ([#597](https://github.com/sidick/volamos/issues/597)) ([59f47e3](https://github.com/sidick/volamos/commit/59f47e3b236ff38a81ba03799aad33940888cab0))
* **intuition:** GetPrefs, CloseWorkBench and OpenWorkBench ([#595](https://github.com/sidick/volamos/issues/595)) ([dd0aa76](https://github.com/sidick/volamos/commit/dd0aa769f645d6ecca767454d1545bfdf6853312))
* **net:** --net=loopback, bsdsocket.library on the host's loopback only ([#600](https://github.com/sidick/volamos/issues/600)) ([659a72c](https://github.com/sidick/volamos/commit/659a72c365d9e6555d2fa37b0d5fd0b41f41d297))
* **net:** inet_aton, inet_pton, inet_ntop, getaddrinfo, getnameinfo, freeaddrinfo, gai_strerror ([#601](https://github.com/sidick/volamos/issues/601)) ([2924c85](https://github.com/sidick/volamos/commit/2924c8558b10d9d1e3031fa2bd85aea5bcb0e484))


### Bug Fixes

* **backend:** charge --clock-mhz for misaligned accesses ([#544](https://github.com/sidick/volamos/issues/544)) ([e321919](https://github.com/sidick/volamos/commit/e321919dc0635568ad19f4de1cac099e52ecaaf7))
* **backend:** charge a 68060 only for accesses that cross a longword ([#564](https://github.com/sidick/volamos/issues/564)) ([dc2106c](https://github.com/sidick/volamos/commit/dc2106cf65d3e79c89e5f2084361136e3fc890fd))
* **backend:** replace cache lines at random, like the 68040 ([#547](https://github.com/sidick/volamos/issues/547)) ([ccecf3b](https://github.com/sidick/volamos/commit/ccecf3b3f8105228d6da4800000ec50c95d1c305))
* **bsdsocket:** descriptors are numbered from 0, and a WaitSelect cut short by a signal empties its sets ([#609](https://github.com/sidick/volamos/issues/609)) ([c31ed77](https://github.com/sidick/volamos/commit/c31ed77e48a9da665056028d38479419badef56e))
* **bsdsocket:** inet_addr and inet_network take the 4.3BSD forms, and the docs list the library's calls ([#606](https://github.com/sidick/volamos/issues/606)) ([c751655](https://github.com/sidick/volamos/commit/c7516553f083efca86c51bdc6008f93f278c8aed))
* **bsdsocket:** the host's loopback interface is lo0 to the guest ([#614](https://github.com/sidick/volamos/issues/614)) ([ad1318d](https://github.com/sidick/volamos/commit/ad1318dd42794d8b18f062a3e1addadb0fb26a8e))
* **cli:** leave AFF_68881/AFF_68882 to the --cpu-library library ([#557](https://github.com/sidick/volamos/issues/557)) ([05d5aac](https://github.com/sidick/volamos/commit/05d5aac6f10cc8c6f2c7ad6a04683ec0c3d5b92b))
* **cli:** make --mem-wait presets times, converted at --clock-mhz ([#582](https://github.com/sidick/volamos/issues/582)) ([77dcbb8](https://github.com/sidick/volamos/commit/77dcbb85ccb29802642048263e5160c5b3958b8a))
* **cli:** stop with a named report on an enabled FPU exception ([#562](https://github.com/sidick/volamos/issues/562)) ([fef8db4](https://github.com/sidick/volamos/commit/fef8db4598edc389b762fd1b8f5ebf8fb86d66ce))
* **cli:** stop with a named report on an FPU overflow or underflow ([#561](https://github.com/sidick/volamos/issues/561)) ([7b2ae60](https://github.com/sidick/volamos/commit/7b2ae60363d042bfc2d526d3b7fc82af0c2ed43c))
* **deps:** update rust crate m68k to v0.19.0, and the stall test that 0.19 changed ([#624](https://github.com/sidick/volamos/issues/624)) ([c0db804](https://github.com/sidick/volamos/commit/c0db80430b9ee573cb235061d18cf1390302ed5b))
* **dispatch:** name the function in an unhandled-call error ([#540](https://github.com/sidick/volamos/issues/540)) ([62ea63a](https://github.com/sidick/volamos/commit/62ea63a39dca2c553f053b54a59cfb5638a6e5c7))
* **dos:** a console handle's fh_Port is DOSTRUE ([#590](https://github.com/sidick/volamos/issues/590)) ([787641a](https://github.com/sidick/volamos/commit/787641a4bb9fc299ed4355747cff67acc5e1e288))
* **dos:** a copied FileHandle is the file it copies ([#574](https://github.com/sidick/volamos/issues/574)) ([966a8fb](https://github.com/sidick/volamos/commit/966a8fb3ff0807f5b932f8ac9dc2ad6362c8f443))
* **dos:** a FileHandle is an AllocVec block with its size before it ([#610](https://github.com/sidick/volamos/issues/610)) ([a9b91b8](https://github.com/sidick/volamos/commit/a9b91b8f7440e0d07383d90cdd6c99440836ba13))
* **dos:** add AttemptLockDosList ([#539](https://github.com/sidick/volamos/issues/539)) ([0d60cf3](https://github.com/sidick/volamos/commit/0d60cf394fcb52ec8f092b55b920c3d916589ea4))
* **dos:** add GetConsoleTask and SetConsoleTask ([#536](https://github.com/sidick/volamos/issues/536)) ([d9ea2de](https://github.com/sidick/volamos/commit/d9ea2debdb51603ffad7782972106c4be84c6b89))
* **dos:** deny a lock on a file open with MODE_NEWFILE ([#541](https://github.com/sidick/volamos/issues/541)) ([267094f](https://github.com/sidick/volamos/commit/267094f2b07ecdf129d488a9b08d7388c7e0d1fc))
* **dos:** give a CreateNewProc process a CLI for NP_Cli ([#570](https://github.com/sidick/volamos/issues/570)) ([e684c5c](https://github.com/sidick/volamos/commit/e684c5cf1b6c75a745ceb249a4c61d0c91b86f5e))
* **dos:** give each host file its own fib_DiskKey ([#572](https://github.com/sidick/volamos/issues/572)) ([46af818](https://github.com/sidick/volamos/commit/46af81848474ed731134017fd75097e30592824d))
* **dos:** handle quotes in System() and Execute() command lines ([#542](https://github.com/sidick/volamos/issues/542)) ([42733b2](https://github.com/sidick/volamos/commit/42733b272b3e6f8a5f31434a3efd50208e88de1e))
* **dos:** keep a device name's colon in PathPart ([#555](https://github.com/sidick/volamos/issues/555)) ([0e830b1](https://github.com/sidick/volamos/commit/0e830b11b27905c3416fa265e3adb2c1bc9f513c))
* **dos:** RunCommand keeps the caller's D2-D7 and A2-A5 ([#576](https://github.com/sidick/volamos/issues/576)) ([3267a08](https://github.com/sidick/volamos/commit/3267a08fcf5d22766fd434b679e88d347cef1ac3))
* **exec:** a stack of the program's own is not a stack overflow ([#596](https://github.com/sidick/volamos/issues/596)) ([f3f0dba](https://github.com/sidick/volamos/commit/f3f0dba4436d779e9d0302fd14921113ac3d759b))
* **exec:** lib_NegSize of the built-in libraries covers their vectors ([#602](https://github.com/sidick/volamos/issues/602)) ([83daa31](https://github.com/sidick/volamos/commit/83daa31abe06c7812f5e36cd7d0f01549174428a))
* **exec:** open a library loaded with --libs-dir again ([#551](https://github.com/sidick/volamos/issues/551)) ([44d7e6d](https://github.com/sidick/volamos/commit/44d7e6d0cc169e85258c19d043865fc0cc157865))
* **exec:** OpenLibrary looks in the current directory and under SYS: ([#591](https://github.com/sidick/volamos/issues/591)) ([e5476dc](https://github.com/sidick/volamos/commit/e5476dc78a02723efc3c58bcdd8b0b317a1495f6))
* **exec:** RawDoFmt gives the caller's A3 back ([#627](https://github.com/sidick/volamos/issues/627)) ([baec1cc](https://github.com/sidick/volamos/commit/baec1cc36391c1241f85dd6c136158219ac33d53))
* **intuition:** GetScreenData takes its size from the low word of D0 ([#589](https://github.com/sidick/volamos/issues/589)) ([1cc48a1](https://github.com/sidick/volamos/commit/1cc48a165832629064c405648563dae4fa16e215))
* **loader:** read HUNK_RELRELOC32 in a load file as 16-bit words ([#558](https://github.com/sidick/volamos/issues/558)) ([a477208](https://github.com/sidick/volamos/commit/a477208bc3546eac791108bc373125aea6f1be9c))
* **net:** WaitSelect writes only the fd_set words below nfds ([#605](https://github.com/sidick/volamos/issues/605)) ([82cb18a](https://github.com/sidick/volamos/commit/82cb18a8816cc894b5ac7062dd8deac56d8fc3dc))

## [0.25.0](https://github.com/sidick/volamos/compare/v0.24.0...v0.25.0) (2026-12-02)


### Features

* **cli:** --config/--no-config, shell completions and a man page ([#481](https://github.com/sidick/volamos/issues/481)) ([f18c95e](https://github.com/sidick/volamos/commit/f18c95e8f2bdfa8d89a7a95568e8f852f0dbbf53))
* **cli:** add --gdbserver to debug the program with gdb ([#468](https://github.com/sidick/volamos/issues/468)) ([2997d6e](https://github.com/sidick/volamos/commit/2997d6e502d24becf9495d103e04dceeede5fdb7))
* **cli:** add --gdbserver-nowait to attach gdb to a running program ([#469](https://github.com/sidick/volamos/issues/469)) ([0c3f69a](https://github.com/sidick/volamos/commit/0c3f69a913dddefc2d32c8616f722f7a06fc5e05))
* **cli:** debug every code hunk of a program in gdb, not only the first ([#501](https://github.com/sidick/volamos/issues/501)) ([6b76f69](https://github.com/sidick/volamos/commit/6b76f69f7f4e3061722b9f23cacbd7d0cfa0b954))
* **cli:** more SAS/C data types in gdb: unions, bit-fields, enums, blocks ([#500](https://github.com/sidick/volamos/issues/500)) ([35f2fe6](https://github.com/sidick/volamos/commit/35f2fe64738f03dc5fbdb92da6ba00858587b5d8))
* **cli:** mount every partition of an RDB disk with -D mountall ([#512](https://github.com/sidick/volamos/issues/512)) ([facf9a5](https://github.com/sidick/volamos/commit/facf9a5daa8f82aec2e5b05281bc575abb6662de))
* **cli:** serve file-scope variables of SAS/C programs to gdb ([#499](https://github.com/sidick/volamos/issues/499)) ([88ecbe5](https://github.com/sidick/volamos/commit/88ecbe57bc7caa410715254abac72fb111a78ad7))
* **cli:** serve functions, variables and types for SAS/C programs to gdb ([#497](https://github.com/sidick/volamos/issues/497)) ([0f2133c](https://github.com/sidick/volamos/commit/0f2133c1cc39c6858665e51d859f1b84914a1311))
* **cli:** serve line-number symbols to gdb over --gdbserver ([#496](https://github.com/sidick/volamos/issues/496)) ([e87f83c](https://github.com/sidick/volamos/commit/e87f83c64862f89b61c57d6ba3efe4ec12f89f56))
* **dos:** a command search path from PATH/--path and the CLI's Path list ([#524](https://github.com/sidick/volamos/issues/524)) ([e9b5c95](https://github.com/sidick/volamos/commit/e9b5c95968efd3539927d5dd8146cbeddf7e4d9a))
* **dos:** assigns onto volumes held in disk images ([#516](https://github.com/sidick/volamos/issues/516)) ([a90f28d](https://github.com/sidick/volamos/commit/a90f28d7af71c16b6287127ebd440a25ff013264))
* **dos:** Inhibit, Format and Relabel on disk-image volumes ([#515](https://github.com/sidick/volamos/issues/515)) ([72f6697](https://github.com/sidick/volamos/commit/72f66979fc1cb082389b4ef435439faa22e0c5fb))
* **dos:** links on disk-image volumes ([#517](https://github.com/sidick/volamos/issues/517)) ([62e48f0](https://github.com/sidick/volamos/commit/62e48f011a1d1f38a7c98092db9c1b3a4621a191))
* **dos:** local variables in pr_LocalVars ([#505](https://github.com/sidick/volamos/issues/505)) ([f11e09b](https://github.com/sidick/volamos/commit/f11e09b8cc2077cf2161b5c903d8545b843106d6))
* **dos:** MatchFirst, ExAll and file-handle calls on disk-image volumes ([#511](https://github.com/sidick/volamos/issues/511)) ([9762bb1](https://github.com/sidick/volamos/commit/9762bb15876ee4a28ddcea2b83e8410bed613272))
* **dos:** mount a disk image's filesystem as a DOS volume with -D mount=NAME ([#506](https://github.com/sidick/volamos/issues/506)) ([d66a2f2](https://github.com/sidick/volamos/commit/d66a2f2cdba4879a9b91da52838c337175eea86c))
* **dos:** overlay executables on disk-image volumes ([#519](https://github.com/sidick/volamos/issues/519)) ([6046a6a](https://github.com/sidick/volamos/commit/6046a6a5ebae4837ef4a12fa1bbd6191dbe884f0))
* **dos:** reach a disk-image volume by its label ([#520](https://github.com/sidick/volamos/issues/520)) ([883398f](https://github.com/sidick/volamos/commit/883398f4adc906fc1641fdcb119339757a90f8a3))
* **dos:** run programs stored on disk-image volumes with System() and Execute() ([#513](https://github.com/sidick/volamos/issues/513)) ([ca6de9d](https://github.com/sidick/volamos/commit/ca6de9d426d66e4b06cbd76d391ea56588da26b0))
* **dos:** search a multi-assign C: across the host and a disk image ([#521](https://github.com/sidick/volamos/issues/521)) ([1f63eee](https://github.com/sidick/volamos/commit/1f63eeec87aa8c932066c97d9be93aaf4b544a45))
* **exec:** AllocTrap and FreeTrap keep tc_TrapAlloc ([#504](https://github.com/sidick/volamos/issues/504)) ([7d8fda0](https://github.com/sidick/volamos/commit/7d8fda00a145f032cb0df7fba2022ddd951a2cb3))
* **exec:** generic device I/O with real BeginIO/AbortIO vectors ([#486](https://github.com/sidick/volamos/issues/486)) ([23e0100](https://github.com/sidick/volamos/commit/23e0100d97e03857dc0e15aaef07f124be5890a8))
* **exec:** read a disk's RDB and gzip images for scsi.device ([#502](https://github.com/sidick/volamos/issues/502)) ([f3a1622](https://github.com/sidick/volamos/commit/f3a16225e9af3cce3c40e2d2e2618ca04ae070ff))
* **exec:** removable media for scsi.device (,removable) ([#492](https://github.com/sidick/volamos/issues/492)) ([44f1774](https://github.com/sidick/volamos/commit/44f17741e543b5da47611e782e05213e8a6689c5))
* **exec:** schedule AddTask tasks and end them with RemTask ([#484](https://github.com/sidick/volamos/issues/484)) ([fcfbe2c](https://github.com/sidick/volamos/commit/fcfbe2c530696d52e507408866aaff25c7af7812))
* **exec:** scsi.device over raw disk images (-D/--disk) ([#487](https://github.com/sidick/volamos/issues/487)) ([ecea38e](https://github.com/sidick/volamos/commit/ecea38e0d9bb05ee2957b1916e9947c6c16fd208))
* **gdbserver:** place SAS/C statics from the linker's map file ([#526](https://github.com/sidick/volamos/issues/526)) ([0168801](https://github.com/sidick/volamos/commit/01688017fa5fc8e77571cabc0c8309bc7a74114e))


### Bug Fixes

* **ci:** make the code-review hook follow a leading cd to the PR's directory ([#510](https://github.com/sidick/volamos/issues/510)) ([576d4b9](https://github.com/sidick/volamos/commit/576d4b9f9de88f7384be841b1d0226dc9959a71d))
* **cli:** decide a blocked guest by lack of progress, not elapsed time ([#482](https://github.com/sidick/volamos/issues/482)) ([8929745](https://github.com/sidick/volamos/commit/8929745dbe58d4cd8d977fb672191cecd6d97559))
* **cli:** let a command started by System() start commands of its own ([#525](https://github.com/sidick/volamos/issues/525)) ([3885e77](https://github.com/sidick/volamos/commit/3885e7762dba8e7da65b35151bf6b1fbdfa4ef45))
* **deps:** update rust crate amiga-ffs to 0.5 ([#507](https://github.com/sidick/volamos/issues/507)) ([a859ce0](https://github.com/sidick/volamos/commit/a859ce0083d3df488743c266a6e52c60f8069e40))
* **deps:** update rust crate amiga-rdb to 0.5 ([#508](https://github.com/sidick/volamos/issues/508)) ([3578235](https://github.com/sidick/volamos/commit/35782357e42e216f84f3abcd56175ec55647ffc5))
* **deps:** update rust crate m68k to v0.18.4 ([#475](https://github.com/sidick/volamos/issues/475)) ([be16d86](https://github.com/sidick/volamos/commit/be16d86ca0f01998f4282ab687ea17bf8987bcff))
* **dos:** address code-review findings on disk-image volumes ([#461](https://github.com/sidick/volamos/issues/461)) ([#509](https://github.com/sidick/volamos/issues/509)) ([e36061a](https://github.com/sidick/volamos/commit/e36061a4ca159bdac38307692818bee54bcc7509))
* **dos:** read a guest's file name as Latin-1 when it isn't UTF-8 ([#514](https://github.com/sidick/volamos/issues/514)) ([a3ed2f9](https://github.com/sidick/volamos/commit/a3ed2f9ba02541b9211570fef8a72d0812dffc49))
* **dos:** write a decomposed accented name to a disk image as its Latin-1 letter ([#530](https://github.com/sidick/volamos/issues/530)) ([bbc46c5](https://github.com/sidick/volamos/commit/bbc46c5fb79f0b8a5913967fcd96d7c37311a26b))
* **exec:** CloseLibrary of a per-opener library base calls its Close ([#478](https://github.com/sidick/volamos/issues/478)) ([9f4e5f8](https://github.com/sidick/volamos/commit/9f4e5f83d75630bf217749cd19b539cb358b0fa7))
* **gdbserver:** read SAS/C pointers to a struct or union that is only declared ([#528](https://github.com/sidick/volamos/issues/528)) ([845f313](https://github.com/sidick/volamos/commit/845f3130653d39e2d3c37212252ef8e7890acf1c))
* **gdbserver:** read SAS/C structures and unions with no tag inside others ([#527](https://github.com/sidick/volamos/issues/527)) ([765e1bc](https://github.com/sidick/volamos/commit/765e1bc373345678e52fab359bb20d9a6ae60db9))
* **loader:** ignore the dummy top byte of a LINE entry's line and offset ([#495](https://github.com/sidick/volamos/issues/495)) ([6c16f82](https://github.com/sidick/volamos/commit/6c16f824d389875dd93cf62956613dc33c043114))


### Performance Improvements

* **backend:** no allocation in fast_mem_regions ([#477](https://github.com/sidick/volamos/issues/477)) ([9021ace](https://github.com/sidick/volamos/commit/9021ace97e59fd933009d9f285ce30a450d0e941))

## [0.24.0](https://github.com/sidick/volamos/compare/v0.23.0...v0.24.0) (2026-11-29)


### Features

* **cli:** --timeout and --max-instructions run limits ([#464](https://github.com/sidick/volamos/issues/464)) ([fda2b26](https://github.com/sidick/volamos/commit/fda2b26f48146b7d1060fe63ea9803516b29f67a))
* **cli:** preset local shell variables with --var and VAR ([#446](https://github.com/sidick/volamos/issues/446)) ([5e9ba91](https://github.com/sidick/volamos/commit/5e9ba91bd2b798ae327c85b6c922038dcebd6ebc))
* **cli:** rename --fpsp-emulate to --fpsp ([#447](https://github.com/sidick/volamos/issues/447)) ([030f659](https://github.com/sidick/volamos/commit/030f6592480e53a45461e9eca75d3f6f23f3e535))
* **cli:** translate Amiga console output for a host terminal ([#450](https://github.com/sidick/volamos/issues/450)) ([880fea7](https://github.com/sidick/volamos/commit/880fea73448bcfae6af6c5c4fa80a086a7a43fbe))
* **cli:** translate host terminal input for the guest ([#451](https://github.com/sidick/volamos/issues/451)) ([31cd25e](https://github.com/sidick/volamos/commit/31cd25e6895df47521d66b622b5d765a34fb1805))
* **dos:** read-only volumes with --read-only and READ_ONLY ([#460](https://github.com/sidick/volamos/issues/460)) ([1ed2986](https://github.com/sidick/volamos/commit/1ed298682577540d8a1301d169f38ff4e587c556))
* **exec:** console.device unit -1 with RawKeyConvert ([#448](https://github.com/sidick/volamos/issues/448)) ([0d2318b](https://github.com/sidick/volamos/commit/0d2318b5bb21465df9f134f24fad4f70538cc6dc))
* **keymap:** implement keymap.library over real struct KeyMaps ([#466](https://github.com/sidick/volamos/issues/466)) ([419cbc3](https://github.com/sidick/volamos/commit/419cbc328ba4d3257b5d83c7f8c9b2d167d7a851))


### Bug Fixes

* **backend:** check the run limits every 65536 instructions ([#470](https://github.com/sidick/volamos/issues/470)) ([588d96d](https://github.com/sidick/volamos/commit/588d96d4b6a39e0ede4b13b75d8a644992710975))
* **deps:** update rust crate m68k to v0.17.3 ([#434](https://github.com/sidick/volamos/issues/434)) ([bc16397](https://github.com/sidick/volamos/commit/bc1639791ef22993931a28168c28bc03ab901b56))
* **deps:** update rust crate m68k to v0.18.0 ([#438](https://github.com/sidick/volamos/issues/438)) ([d63e47d](https://github.com/sidick/volamos/commit/d63e47da114e2c66934a24bfafda2563058e8a78))
* **deps:** update rust crate m68k to v0.18.1 ([#440](https://github.com/sidick/volamos/issues/440)) ([bf4e3c8](https://github.com/sidick/volamos/commit/bf4e3c84a15847bb3c463f86038f7ae235ff6e03))
* **deps:** update rust crate m68k to v0.18.2 ([#441](https://github.com/sidick/volamos/issues/441)) ([bce329f](https://github.com/sidick/volamos/commit/bce329f8044f5c47de9e4019207fa55cf1a61ba9))
* **deps:** update rust crate m68k to v0.18.3 ([#442](https://github.com/sidick/volamos/issues/442)) ([d1b689f](https://github.com/sidick/volamos/commit/d1b689f01b7e58f6f934cb09cd5024e04a8b1504))
* **exec:** Cause() the interrupt of a PA_SOFTINT port a message reaches ([#465](https://github.com/sidick/volamos/issues/465)) ([b152edf](https://github.com/sidick/volamos/commit/b152edf0f67da3a82fbb26477e10bc1492fb161b))

## [0.23.0](https://github.com/sidick/volamos/compare/v0.22.0...v0.23.0) (2026-11-22)


### Features

* **build:** add a Homebrew formula; the repository is its own tap ([#424](https://github.com/sidick/volamos/issues/424)) ([5e33df1](https://github.com/sidick/volamos/commit/5e33df138f4864cdefe0464881026e3588242929))
* **cli:** add --cpu-library to run a real 68040/68060 library's FPSP ([#418](https://github.com/sidick/volamos/issues/418)) ([ba13142](https://github.com/sidick/volamos/commit/ba13142eb05ac41db7af24ed2b3227a3eca42228))
* **cli:** run a real AmigaDOS Shell interactively with --shell ([#407](https://github.com/sidick/volamos/issues/407)) ([1f4089c](https://github.com/sidick/volamos/commit/1f4089cdb5ad84d28c766f1fb412bc8ca4a39100))
* **dos:** CreateNewProc accepts NP_Seglist and NP_FreeSeglist ([#401](https://github.com/sidick/volamos/issues/401)) ([450f8d3](https://github.com/sidick/volamos/commit/450f8d314987f805058e5cd243f17a6aae900917)), closes [#346](https://github.com/sidick/volamos/issues/346)
* **dos:** Ctrl-D/E/F as breaks in raw mode, and console packets ([#406](https://github.com/sidick/volamos/issues/406)) ([daae23e](https://github.com/sidick/volamos/commit/daae23efc90aa8fa18e9afc815d171ff098393e7))
* **dos:** SetMode raw mode and WaitForChar on a terminal ([#405](https://github.com/sidick/volamos/issues/405)) ([77b069e](https://github.com/sidick/volamos/commit/77b069e149ecbedd2c9ec70ca7a750c6ad648ba7)), closes [#315](https://github.com/sidick/volamos/issues/315)
* **exec:** add AllocAbs ([#412](https://github.com/sidick/volamos/issues/412)) ([1fe5ca4](https://github.com/sidick/volamos/commit/1fe5ca42ee7316e0fe94001713a84cb0cbdd2689))
* **exec:** add the SetPatch marker semaphore and FindResident ([#410](https://github.com/sidick/volamos/issues/410)) ([3b5c830](https://github.com/sidick/volamos/commit/3b5c8303ada94835c38ac7ce104599dba8507112))


### Bug Fixes

* **backend:** look up a guest exception handler through VBR ([#416](https://github.com/sidick/volamos/issues/416)) ([5f1b4d5](https://github.com/sidick/volamos/commit/5f1b4d57a1ecc4f2b2f6e09209820fe7c51b7a89))
* **cli:** give --cpu-library the ROM modules mmu.library looks for ([#419](https://github.com/sidick/volamos/issues/419)) ([5da9d1d](https://github.com/sidick/volamos/commit/5da9d1d43a71569af4b4760faec46e7181a8bd3b))
* **deps:** update rust crate m68k to v0.17.2 ([#429](https://github.com/sidick/volamos/issues/429)) ([fcf7df7](https://github.com/sidick/volamos/commit/fcf7df73971bf88adf9c93f85b11a3fa0ff6693c))
* **dos:** give a new process valid default pr_HomeDir and pr_CurrentDir locks ([#430](https://github.com/sidick/volamos/issues/430)) ([4ad8e4e](https://github.com/sidick/volamos/commit/4ad8e4eec1b909994c1b3e2e6d8439e46db5c0e1))
* **dos:** keep CliInitRun/SetPrompt inside the CLI's real buffers ([#411](https://github.com/sidick/volamos/issues/411)) ([cd238c2](https://github.com/sidick/volamos/commit/cd238c2f91cb1a18a34377ae9d8fb6bb41939799))
* **exec:** allocate MakeLibrary blocks the way AllocMem does ([#415](https://github.com/sidick/volamos/issues/415)) ([3e11cd4](https://github.com/sidick/volamos/commit/3e11cd4d84b4c3f74b67c8bc3ee6f508952b9440))
* **exec:** keep the runtime's cells out of the exception vector table ([#413](https://github.com/sidick/volamos/issues/413)) ([99a4d18](https://github.com/sidick/volamos/commit/99a4d18c99e6e3e679f3810e006b57c598932de9))
* **exec:** let AllocAbs claim memory the free quarantine is holding ([#420](https://github.com/sidick/volamos/issues/420)) ([d924c3b](https://github.com/sidick/volamos/commit/d924c3b5635e4fdb93d9c2451e19229ff8eae352))
* **exec:** make timer.device TR_ADDREQUEST follow its unit ([#403](https://github.com/sidick/volamos/issues/403)) ([17d5508](https://github.com/sidick/volamos/commit/17d550861f883294a97c4039d79073aa431a69aa)), closes [#296](https://github.com/sidick/volamos/issues/296)
* **exec:** make WaitIO wait for a pending timer request and AbortIO reply it ([#404](https://github.com/sidick/volamos/issues/404)) ([d118c4e](https://github.com/sidick/volamos/commit/d118c4eb19d451e840ae1b0e9fc43a12994a9705)), closes [#295](https://github.com/sidick/volamos/issues/295)
* **exec:** SetFunction takes funcOffset in A0.W and the new function in D0 ([#417](https://github.com/sidick/volamos/issues/417)) ([1d01264](https://github.com/sidick/volamos/commit/1d012641d0cbc25ea1bd3b9f3a5b9cba297600ee))
* **sanitize:** do not report the --cpu-library's own code ([#421](https://github.com/sidick/volamos/issues/421)) ([bcf4265](https://github.com/sidick/volamos/commit/bcf42651ab47c892dfce179dab8fc577319df19b))

## [0.22.0](https://github.com/sidick/volamos/compare/v0.21.0...v0.22.0) (2026-11-20)


### Features

* **cli:** give a program's own directory a volume when none covers it ([#400](https://github.com/sidick/volamos/issues/400)) ([7956999](https://github.com/sidick/volamos/commit/7956999110468b45ff92de26e6993f99f45b6e8e))
* **cli:** start a program as Workbench does with --workbench ([#391](https://github.com/sidick/volamos/issues/391)) ([653d5c3](https://github.com/sidick/volamos/commit/653d5c327591392e69b8e23621bc25a4901bcc78))
* **icon:** add BumpRevisionLength and cover ColorIcon/NewIcons reads ([#397](https://github.com/sidick/volamos/issues/397)) ([3d79e87](https://github.com/sidick/volamos/commit/3d79e879cac2897a3f16fdc600b76b59fd337d2c))
* **icon:** parse and write the classic .info file format ([#393](https://github.com/sidick/volamos/issues/393)) ([e680345](https://github.com/sidick/volamos/commit/e68034546071be9514ba8b62d9b5fe8115d59382))
* **icon:** read .info files into guest DiskObjects ([#394](https://github.com/sidick/volamos/issues/394)) ([80e5925](https://github.com/sidick/volamos/commit/80e592577557722fa1c8fb140dcb01b800fc8683))
* **icon:** write .info files with PutDiskObject and PutDefDiskObject ([#396](https://github.com/sidick/volamos/issues/396)) ([abcd45c](https://github.com/sidick/volamos/commit/abcd45c5fefd8b58e70e6f9651d4f01df84b93b5))


### Bug Fixes

* **dos:** don't name the deprecated libc::time_t alias on musl ([#376](https://github.com/sidick/volamos/issues/376)) ([19f3290](https://github.com/sidick/volamos/commit/19f3290c5e0bcafee853564d734d618c6eed1844))
* **dos:** findings from the in-depth read of the pipe, device-list and printf code ([#378](https://github.com/sidick/volamos/issues/378)) ([c7cdd43](https://github.com/sidick/volamos/commit/c7cdd43bb4e9583bc3878b25b76a1b073f5773ef))
* **dos:** give each process its own current directory ([#385](https://github.com/sidick/volamos/issues/385)) ([668e39f](https://github.com/sidick/volamos/commit/668e39ff1dbe893c0039feeb89af4c168ac455ac))
* **dos:** give each process its own home directory ([#386](https://github.com/sidick/volamos/issues/386)) ([c7b0d21](https://github.com/sidick/volamos/commit/c7b0d21a57e3bccc72c544dfa0188fc851d542b5))
* **dos:** give each process its own IoErr ([#382](https://github.com/sidick/volamos/issues/382)) ([3a12afb](https://github.com/sidick/volamos/commit/3a12afbdbd2f60ef4ba07af409dc04f3b3a51362))
* **dos:** give each process its own local variables ([#387](https://github.com/sidick/volamos/issues/387)) ([85dd87c](https://github.com/sidick/volamos/commit/85dd87c1cbfb95a1da3b26e3bd09e291f0594ecc))
* **dos:** give each process its own stdin buffer and file system task ([#388](https://github.com/sidick/volamos/issues/388)) ([11bac7b](https://github.com/sidick/volamos/commit/11bac7bafce189dc5af81b04004b9b9d245f2468))
* **dos:** implement FindVar for local variables ([#381](https://github.com/sidick/volamos/issues/381)) ([3636577](https://github.com/sidick/volamos/commit/36365773ceb9ae9c9f5b8398b36388ce07cc6f2e))
* **dos:** SelectInput/SelectOutput in a child change only its own streams ([#383](https://github.com/sidick/volamos/issues/383)) ([601eb25](https://github.com/sidick/volamos/commit/601eb253af36689fcb297cd8db468f45d0bec7d1))
* **dos:** UnLoadSeg of overlay nodes and roots ([#380](https://github.com/sidick/volamos/issues/380)) ([fa758e4](https://github.com/sidick/volamos/commit/fa758e4d347fd094c010a729a0898dc4ab85e368))
* **icon:** match real Kickstart 3.1 where volamos had guessed ([#399](https://github.com/sidick/volamos/issues/399)) ([ec0fa07](https://github.com/sidick/volamos/commit/ec0fa07b1cc9a4b1bafecccdff7aa2cfed00aebe))

## [0.21.0](https://github.com/sidick/volamos/compare/v0.20.0...v0.21.0) (2026-11-18)


### Features

* **backend:** bill 68040 instruction-fetch misses under --cache --mem-wait ([#309](https://github.com/sidick/volamos/issues/309)) ([0ef819d](https://github.com/sidick/volamos/commit/0ef819dbca1ac688e5e36e522c83a325b256abed))
* **cli:** CPU-dependent memory map and --chip/--fast/--slow/--accel/--z3 ([#337](https://github.com/sidick/volamos/issues/337)) ([b1f4f79](https://github.com/sidick/volamos/commit/b1f4f794bcea7673548c0542dcd90e7d51e9f340))
* **cli:** exit 98 when volamos itself fails, not 1 ([#300](https://github.com/sidick/volamos/issues/300)) ([7925bde](https://github.com/sidick/volamos/commit/7925bde21fddcfa7cf2893804b9440c0318e19c5))
* **exec:** expansion.library, answering that nothing is plugged in ([#293](https://github.com/sidick/volamos/issues/293)) ([032caf8](https://github.com/sidick/volamos/commit/032caf8d460b1bd07b8a8e198bc79a3da774d885))
* **exec:** honour MEMF_CHIP/MEMF_FAST with per-region placement ([#336](https://github.com/sidick/volamos/issues/336)) ([f47058a](https://github.com/sidick/volamos/commit/f47058a375d66ae8d5413226d5e34edfe3c0211b))
* **exec:** publish a real MemHeader per RAM region in ExecBase.MemList ([#339](https://github.com/sidick/volamos/issues/339)) ([58d874f](https://github.com/sidick/volamos/commit/58d874f4ea23c92228cbac1360d8d8f420198e97))
* **loader:** honour HUNKF_CHIP/HUNKF_FAST when LoadSeg allocates hunks ([#344](https://github.com/sidick/volamos/issues/344)) ([170f3a6](https://github.com/sidick/volamos/commit/170f3a6bc71eea887ab24ab686cec2ad347ff9ce))
* **sanitize:** report NULL/low-memory and wild-pointer guest accesses ([#349](https://github.com/sidick/volamos/issues/349)) ([9fdc90d](https://github.com/sidick/volamos/commit/9fdc90d8d04ba917543f7e06b26445f7f376090b))
* **sanitize:** shadow every RAM segment, not just the primary one ([#343](https://github.com/sidick/volamos/issues/343)) ([b8511c0](https://github.com/sidick/volamos/commit/b8511c06b0c5c6d6a009931803194abcdae2dc57))


### Bug Fixes

* **backend:** mask guest addresses to 24 bits in native handlers on a 68000/68010 ([#342](https://github.com/sidick/volamos/issues/342)) ([2256dd5](https://github.com/sidick/volamos/commit/2256dd5cae381aa7edf5d291e8f358ca06a65e55))
* **backend:** start --cpu 68060 superscalar, as a booted machine is ([#308](https://github.com/sidick/volamos/issues/308)) ([685e848](https://github.com/sidick/volamos/commit/685e84883b3f8cab972a47a20651f9fdecc8a463))
* **backend:** start --cpu 68060 with the CACR bits 68060.library sets ([#350](https://github.com/sidick/volamos/issues/350)) ([013cae9](https://github.com/sidick/volamos/commit/013cae93f597b124ef34416b48a3157cf2cbb80b))
* **cli,bsdsocket:** honour -V for the default cwd, keep the program after grouped flags, bound WaitSelect, reuse fds ([#370](https://github.com/sidick/volamos/issues/370)) ([26ede2e](https://github.com/sidick/volamos/commit/26ede2ee527126a0bbf0a41501a1714337460de4))
* **deps:** update rust crate m68k to v0.16.1 ([#304](https://github.com/sidick/volamos/issues/304)) ([80ab425](https://github.com/sidick/volamos/commit/80ab425e61167b5050f90fb87fd5a5c48d7fd6e2))
* **deps:** update rust crate m68k to v0.17.0 ([#328](https://github.com/sidick/volamos/issues/328)) ([55d493c](https://github.com/sidick/volamos/commit/55d493c5dee3828af62e4653080c740c1ba775c9))
* **deps:** update rust crate m68k to v0.17.1 ([#357](https://github.com/sidick/volamos/issues/357)) ([da4c22d](https://github.com/sidick/volamos/commit/da4c22db06112aa376a2f0923b9baf354ab34139))
* **dispatch:** name the instruction when a 68040/68060 traps on an unimplemented one ([#334](https://github.com/sidick/volamos/issues/334)) ([a58dc21](https://github.com/sidick/volamos/commit/a58dc21a4e4d97b34d03914a7a4ff5772b4e384e))
* **dos,exec:** match real Kickstart for ReadArgs positional fill and the AllocVec header ([#373](https://github.com/sidick/volamos/issues/373)) ([6e5f749](https://github.com/sidick/volamos/commit/6e5f749cd10aa0c6602ed581713579e89f40c338))
* **dos:** AmigaDOS semantics deviations (Open on dir, assign parent, comment length, Rename case, MatchFirst leaks) ([#371](https://github.com/sidick/volamos/issues/371)) ([fa96659](https://github.com/sidick/volamos/commit/fa966590937d4e7f28d5089a84d1954468172e2d))
* **dos:** let CurrentDir accept an unknown or already-released lock ([#324](https://github.com/sidick/volamos/issues/324)) ([82f9db5](https://github.com/sidick/volamos/commit/82f9db5daf69ef158f43185e303d11689b2260a1))
* **dos:** report host filesystem capacity from Info and ACTION_DISK_INFO ([#325](https://github.com/sidick/volamos/issues/325)) ([c28820f](https://github.com/sidick/volamos/commit/c28820f71581e9e03e81023021d1de9e585b0206))
* **dos:** seed pr_CurrentDir with the starting directory's lock ([#312](https://github.com/sidick/volamos/issues/312)) ([98c9def](https://github.com/sidick/volamos/commit/98c9def9163968bb88f1995d0e225b3c380839a9))
* **dos:** stop guests escaping a volume via soft links and auto-assign names; fix world-writable SetProtection ([#365](https://github.com/sidick/volamos/issues/365)) ([f2a118b](https://github.com/sidick/volamos/commit/f2a118b8a42e911b6bac97045694acf234ae5d07))
* **dos:** write CurrentDir's lock into pr_CurrentDir ([#311](https://github.com/sidick/volamos/issues/311)) ([0baee59](https://github.com/sidick/volamos/commit/0baee593c21c868bc6d1ef4a17e9c7c7a4c36c6d))
* **exec:** give AllocMem exec's 8-byte alignment and AllocVec a 4-byte header ([#356](https://github.com/sidick/volamos/issues/356)) ([5e1b8eb](https://github.com/sidick/volamos/commit/5e1b8eb10074f69c5340d10ab3f849778d6e53fa))
* **exec:** initialise ExecBase frequency fields and stop LibList names overlapping ExecBase ([#323](https://github.com/sidick/volamos/issues/323)) ([1aab34b](https://github.com/sidick/volamos/commit/1aab34b32cc33c591a7ad34f8215227fd8ac1743))
* **exec:** name the instruction when an unimplemented FPU trap has no handler ([#348](https://github.com/sidick/volamos/issues/348)) ([a8175a1](https://github.com/sidick/volamos/commit/a8175a160a2ab0c3c958018cb1c45cb1c3abe266))
* **exec:** per-task continuations, FPU save across switches, exit-time tc_Switch, Ctrl-C to the main task ([#367](https://github.com/sidick/volamos/issues/367)) ([3e6fd29](https://github.com/sidick/volamos/commit/3e6fd29820607cbe4cca71445b31941164b8ba5b))
* **exec:** signal and block on message ports so tasks can pass messages ([#366](https://github.com/sidick/volamos/issues/366)) ([95725f6](https://github.com/sidick/volamos/commit/95725f6439d23607f7a21dc753d3df31a0857a9e))
* **hardening:** bound guest-controlled sizes, list walks and pattern matching ([#369](https://github.com/sidick/volamos/issues/369)) ([733515e](https://github.com/sidick/volamos/commit/733515ec3e856c510e5a9d6e46ed6ea282da4aa7))
* **icon:** answer a missing icon with NULL instead of aborting the run ([#314](https://github.com/sidick/volamos/issues/314)) ([0a9bf03](https://github.com/sidick/volamos/commit/0a9bf03c2189239b0358c362f2e7d3d051e6c412))
* **loader:** honour HUNKF_ADVISORY instead of failing the load ([#303](https://github.com/sidick/volamos/issues/303)) ([bb8caa7](https://github.com/sidick/volamos/commit/bb8caa786a8e3637a8acd7011526b75d48fee45e))
* **loader:** refuse oversized hunks, honour HUNK_RELRELOC32 in LoadSeg, harden overlay roots ([#368](https://github.com/sidick/volamos/issues/368)) ([2363b16](https://github.com/sidick/volamos/commit/2363b166bc13f75cc5ecd487443fb4a9aa1e1a7d))
* **locale:** populate OpenLocale with the built-in default locale ([#330](https://github.com/sidick/volamos/issues/330)) ([bfbf116](https://github.com/sidick/volamos/commit/bfbf11652bce3022584b6dc909e34ca2ec178bd1))
* **locale:** report the host's UTC offset in loc_GMTOffset ([#331](https://github.com/sidick/volamos/issues/331)) ([98b7a29](https://github.com/sidick/volamos/commit/98b7a29697d870f6f4384bf9c0cc7e2ef08fb36d))


### Performance Improvements

* **backend:** keep FlatMemory's extra-segment fallbacks out of the hot path ([#347](https://github.com/sidick/volamos/issues/347)) ([96a8e4f](https://github.com/sidick/volamos/commit/96a8e4f80b85fca286997ee0c5ea813b83cfa250))

## [0.20.0](https://github.com/sidick/volamos/compare/v0.19.0...v0.20.0) (2026-11-12)


### Features

* **cli:** --mem-wait models a data cache and memory latency ([#286](https://github.com/sidick/volamos/issues/286)) ([5f1f481](https://github.com/sidick/volamos/commit/5f1f4813015c04f47bb676366114bda7e4e74429))


### Bug Fixes

* **dos:** DoPkt services every handler action, and add ErrorReport ([#290](https://github.com/sidick/volamos/issues/290)) ([445f37b](https://github.com/sidick/volamos/commit/445f37b361e5e73233c07310f6c3e307fc3d4200))
* **dos:** fib_Date from the host mtime, local time, and CompareDates' sign ([#289](https://github.com/sidick/volamos/issues/289)) ([fbe528f](https://github.com/sidick/volamos/commit/fbe528f016ab726a051d0bfc5c887e72c6ac3614))
* **exec:** DoIO(TR_ADDREQUEST) lets the other tasks run ([#284](https://github.com/sidick/volamos/issues/284)) ([c437056](https://github.com/sidick/volamos/commit/c4370561288e9edcb4e4198712130ea30acf61ca))

## [0.19.0](https://github.com/sidick/volamos/compare/v0.18.0...v0.19.0) (2026-11-11)


### Features

* **exec:** provide battclock.resource, backed by the host clock ([#283](https://github.com/sidick/volamos/issues/283)) ([dc3298b](https://github.com/sidick/volamos/commit/dc3298b9e5de8f0965e85e441e02513710d39d6c))


### Bug Fixes

* **dos:** build pr_ReturnAddr's entry frame in AmigaOS's order ([#280](https://github.com/sidick/volamos/issues/280)) ([a81f431](https://github.com/sidick/volamos/commit/a81f431e05e235e6433d5aafc658c3d91f72abe9))

## 0.18

- **`PIPE:` channels implemented** — named pipe channels with blocking
  reads and writes, supporting libnix's `pipe()` and `popen()`. The
  buffered stdio calls (`FGets`, `FRead`, `FPuts`, and friends) now
  block on a full or empty pipe instead of failing.

- **`SystemTagList(SYS_Asynch)` runs commands as real in-process
  processes** — the launched command gets its own CLI structure,
  `SYS_Input`/`SYS_Output` redirection, and exit-code delivery, which
  together with `PIPE:` makes `popen()` work end to end.

- **Semaphore waiters now queue on `ss_WaitQueue`** — contended
  `ObtainSemaphore` callers are linked onto the real wait queue and
  handed the semaphore over in FIFO order, so `ss_QueueCount` and the
  queue contents are visible to guest code.

- **`Forbid()` defers voluntary task switches** — switch requests made
  inside a Forbid section are held until the outermost `Permit()`,
  matching real exec nesting semantics.

- **Two scheduling fixes** — a `Delay()` no longer restarts its wait
  when another task polls `Delay(1)`, and three or more equal-priority
  yielding tasks now round-robin instead of starving one of them.

- **New `--stack-report` flag** — tracks and prints per-stack
  high-water-mark usage at exit, for sizing `--stack`.

## 0.17

- **`exec.library` semaphores now block on real contention** —
  `ObtainSemaphore` and `ObtainSemaphoreShared` suspend the current task
  until a held semaphore is released, then retry the acquisition. This
  supports the lock contention used by libpthread and other multi-task
  programs.

- **Task scheduling and cleanup now match AmigaOS more closely** —
  `SetTaskPri` reschedules only when the priority change lets a ready
  task outrank the caller, and a `CreateNewProc` child releases its
  process resources when it exits.

- **`Delay` now cooperates with tasks and timers** — waiting tasks can
  run while another task is delayed, and pending `timer.device`
  requests complete against their deadlines instead of being held up
  by a host sleep.

- **`StackSwap` validates its stack structure before switching** —
  invalid bounds or pointers now fail at the call site with a clear
  error.

- **`AddTime` and `SubTime` handle multi-second carry and borrow** —
  microsecond normalization now works when the adjustment spans more
  than one second.

- Updated the CLI and supported-library documentation, and refreshed
  the documentation dependency lock.

## 0.16

- **`dos.library`'s `CreateNewProc` implemented, with cooperative
  task switching** (issue #121) — a second real guest task can now
  exist and actually run, not just the one fake "current task" every
  earlier release assumed. `Wait`/`Signal`/`Permit`/`SetTaskPri` all
  gained real multi-task semantics (blocking, waking, voluntary
  yielding), still entirely non-preemptive: a switch only happens at
  one of those explicit points, never behind a task's back. This
  unblocks both libpthread-based and native-toolchain thread models
  under `m68k-amigaos-gcc`.

- **`tc_Switch`/`tc_Launch` are called on every task switch** (issue
  #237) — real `exec.library` calls the outgoing task's `tc_Switch`
  and the incoming task's `tc_Launch`, which real thread-local storage
  and newlib's per-task `errno` rely on; without them, a resumed task
  saw another task's values. Both run as real guest subroutines
  through the same trampoline primitive library calls already use for
  multi-phase operations.

- **`timer.device`'s `SendIO`/`WaitIO`/`CheckIO`/`AbortIO` are real
  and asynchronous** (issue #237) — `SendIO` used to block the whole
  (single-threaded) runtime in a host sleep before returning, which
  defeated the entire point of racing a timer against some other
  signal in a later `Wait`. A pending request now returns immediately
  and completes lazily — fired for real, via a real reply-port signal,
  once its deadline passes or (the last-resort case) once every other
  task is blocked and nothing else could possibly make progress first.

- **`CreateNewProc`'s `NP_Input`/`NP_Output`/`NP_Error`/
  `NP_CloseInput`/`NP_CloseOutput`/`NP_CloseError`/`NP_ConsoleTask`/
  `NP_WindowPtr`/`NP_Arguments` tags implemented** (issue #237) — all
  silently ignored before. The AmigaPorts libpthread thread model
  passes the new thread's slot number through `NP_Input`, of all
  things, and reads it straight back out of `pr_CIS`; ignoring the tag
  left a new thread reading slot 0 instead, jumping to a NULL start
  function and crash-landing on an unrelated internal address by sheer
  coincidence. Each child's `Input()`/`Output()` now returns its own
  `pr_CIS`/`pr_COS`, not always the main task's.

- **`--cpu 68040` traps the FPU instructions real 68040 silicon lacks**
  (issue #217) — `FSIN`/`FCOS`/`FETOX`/`FLOGN`/the other transcendentals,
  plus `FINT`/`FINTRZ`/`FSCALE`, used to execute natively as if on a
  68881, the same gap `--cpu 68060` already closed for its own
  (differently composed) unimplemented set. `--fpsp-emulate` now covers
  both models. Needed an `m68k` crate upgrade (to 0.16.0) that added the
  analogous trap gate for `CpuType::M68040`.

- **A full-codebase review turned up and fixed 11 real bugs**,
  spanning memory-safety/host-DoS issues and scheduler/correctness
  gaps: a hunk's declared size could overflow the allocation-size
  computation in `LoadSeg` (tiny real allocation, but a zero-fill loop
  that still walked the full, un-wrapped size — corrupting adjacent
  heap memory); `Send`/`Recv`/`SendTo`/`RecvFrom`/`SendMsg`/`RecvMsg`
  allocated a buffer sized directly from an unbounded guest length
  (up to ~4 GiB on a single call); a `tc_Switch`/`tc_Launch` hook that
  itself blocked or yielded could re-enter its own hook mid-flight;
  unvalidated `HUNK_HEADER` fields could reserve tens of gigabytes
  before a single byte of the real file was read; `ParsePattern`'s
  recursion depth was unbounded on the pattern string's own length;
  a pending `timer.device` request could outlive the memory it
  pointed at; and a few smaller gaps (`Dup2Socket` bypassing the
  socket-table cap, a file ≥4 GiB silently reporting the wrong size
  instead of saturating, `OpenWindow` trusting an unvalidated
  `Screen*`). None of these had been reported — found by reviewing the
  codebase directly, each with a dedicated regression test.

- **`CopyMem`/`CopyMemQuick` propagate `--sanitize-uninit` state
  instead of reporting it** (issue #232) — a `realloc()`-style copy of
  a half-filled buffer (how newlib/clib2's `memcpy`/`memmove` and
  libnix's `CopyMem`-based `realloc` all work) used to report every
  uninitialized source byte as a genuine violation and heal every
  destination byte to valid regardless, burying real reports under as
  many as ~26,000 benign hits in one benchmark run. The destination
  now gets exactly the source's shadow state, `Uninit` included,
  reported once per contiguous bad run rather than per byte.

- **`IEEEDPFix`/`IEEESPFix` saturate a `NaN` by its sign, not to `0`**
  — matching AROS's `mathieeedoubbas.library`/`mathieeesingbas.library`,
  which look only at the exponent and sign and treat `NaN` the same as
  any other out-of-range value. Found via a real Kickstart 3.1 report
  (AmigaPorts/newlib-cygwin#43): soft-float `lround(NAN)` should be
  `LONG_MAX`, not `0`.

- **`--sanitize-uninit` no longer false-positives on the 68000/68010's
  `MOVEM` dummy read** — the same class of issue as #223's `CLR` fix,
  for memory-to-register `MOVEM`'s documented extra read-and-discard
  of the word just past the last register loaded. `gcc`'s own
  `movem.l (sp)+,...` epilogue hit this on almost every function with
  a non-trivial frame; a real `libnix` target-tests run under `--cpu
  68000` went from 17 of 21 tests failing to 0.

## 0.15

- **`exec.library`'s `OpenLibrary` checks the requested version for
  every built-in library** (issue #218) — `OpenLibrary("intuition.library",
  99)` returned a valid base (`lib_Version` 40) instead of `NULL`. The
  registry-hit branch for a natively-implemented library (`exec`,
  `dos`, `intuition`, the math libraries, ...) wrote the base straight
  to `D0` without ever comparing `lib_Version` against the requested
  version — unlike the disk-loaded-library path, which already did
  this (issue #92's `CMP.W` fix). Both paths now agree.

- **`--sanitize-uninit` no longer false-positives on the 68000's `CLR`
  dummy read** (issue #222) — on real 68000 hardware, `CLR <ea>` reads
  its memory destination before writing zero (removed on the 68010+);
  the value is discarded and the byte becomes initialized regardless,
  but `--sanitize-uninit` reported it as a genuine uninitialized read.
  Any libnix program showed this through `malloc()`'s own
  `clr.l`/`clr.b` zeroing, making the flag unusable for 68000 code — a
  real program in the issue reported 33 false positives. The
  exemption applies only to an otherwise-valid-but-uninitialized
  destination; `CLR` through a genuinely bad pointer (e.g. a
  use-after-free) still reports.

- **`--fpsp-emulate`'s help text and docs no longer list `FINT`** —
  the 68060 has `FINT`/`FINTRZ` in silicon; it's the 68040 that lacks
  them. Issue #132 already fixed the actual emulation; this just
  catches up the two instruction lists that were left behind.

- **`m68k` crate bumped to 0.15.1** — fixes `FSIN`/`FCOS`/`FTAN` for
  large operands, missing overflow/underflow reporting in
  `FETOX`/`FSINH`/`FCOSH`, and move-rounding/zero-sign handling, plus
  adds (currently unused by volamos) host-synchronization-boundary and
  multi-region/read-only-fastmem primitives for future use.

## 0.14

- **`exec.library`'s `ObtainSemaphoreShared`/`AttemptSemaphoreShared`
  implemented** (issue #189) — libpthread's `pthread_getspecific`/
  `pthread_setspecific` take a shared lock, and libstdc++ calls them on
  every `throw` when gcc is built with `--enable-threads=posix`, so
  every C++ program built that way stopped at its first `throw` with
  "unhandled library call" (952 of 960 failures in the
  `m68k-amigaos-gcc` C++ testsuite). Semantics follow AROS's
  `rom/exec/semaphores.c`: both route through the same
  `InternalObtainSemaphore`/`InternalAttemptSemaphore` as their
  exclusive counterparts with a NULL owner, so a free semaphore
  obtained shared gets `ss_Owner = NULL`, and a shared or
  exclusively-held semaphore blocks/fails the same way the exclusive
  calls already do.

- **`dos.library`'s `GetArgStr`/`SetArgStr` and `exec.library`'s
  `SetTaskPri` implemented** (issue #193) — both were in the LVO
  tables without handlers, so no program built with clib2
  (`m68k-amigaos-gcc -mcrt=clib2`) could run: its startup code calls
  `GetArgStr` to read the command line and its exit code calls
  `SetTaskPri` to restore the priority the startup saved.
  `GetArgStr` returns `pr_Arguments` (the same buffer `Runtime::new`/
  `RunCommand` already populate); `SetArgStr` stores `D1` there and
  returns the old value, the same pattern as `GetFileSysTask`/
  `SetFileSysTask`; `SetTaskPri` stores the new priority in `ln_Pri`
  and returns the old one sign-extended (nothing to reschedule with
  only one task).

- **`ReadArgs`/`FindArg` fixes** (issue #203): a host argument like
  `ITER=0` is no longer force-quoted just because it contains `=`, so
  `volamos -- prog ITER=0` now means what `prog ITER=0` means in a
  shell — the keyword `ITER` with value `0` — matching AmigaOS and
  vamos; and a template keyword with more than two `=`-separated names
  (`HELP=--help=-h/S`) now matches every name, not just the first two.
  Also, `ReadArgs(NULL)` now reads the command line from the process's
  `Input()` filehandle buffer the way `RunCommand` actually populates
  it, instead of the guest's own A0/D0 startup buffer — which C
  startup code (e.g. vbcc's) edits in place while splitting it into
  `argv`, corrupting a later `ReadArgs(NULL)` call that read the same
  memory.

- **`timer.device`'s `GetSysTime`/`ReadEClock` resolve real
  microseconds** — without `--clock-mhz`, both (and Intuition's
  `CurrentTime`) took the host time through `now_as_datestamp()`'s
  1/50 s ticks, so every `tv_micro` was a multiple of 20000 and every
  interval a program timed was a multiple of 20 ms, making `--jit`
  timings useless for short runs. `host_time_secs_micro()` now reads
  `SystemTime` directly and keeps real `subsec_micros()`; `DateStamp`
  is unchanged.

- Fixed a test race (issue #210): `Runtime::run`'s dispatch loop only
  folds the process-global pending-host-break flag when a new
  `Runtime::enable_host_break_folding()` opt-in is set (the real CLI
  sets it; test-only `Runtime`s built by unrelated test modules don't),
  so unrelated tests calling `Runtime::run` in parallel can no longer
  clobber the two dedicated host-break tests' state.

## 0.13

- **`ixemul.library`-linked programs run a full round of path-based
  file I/O** (issues #186, #196) — `ixemul`'s `__plock()` resolves
  every path itself via `GetDeviceProc()` then raw `DosPacket`s sent
  straight to `dvp_Port`, which this runtime left `NULL`, so every
  path-based call (`open()`, `mkdir()`, `stat()`, `rename()`,
  `unlink()`, `opendir()`) failed with `ENOENT` before any packet was
  even sent. `GetDeviceProc` now returns the same synthetic filesystem
  packet port every lock's `fl_Task`/handle's `fh_Type` already does.
  With a real destination, `handle_fs_packet` now answers the rest of
  the path actions ixemul sends — `ACTION_CREATE_DIR`,
  `ACTION_DELETE_OBJECT`, `ACTION_RENAME_OBJECT`, `ACTION_MAKE_LINK`
  (hard and soft), `ACTION_SET_PROTECT`, `ACTION_SET_DATE`,
  `ACTION_SET_OWNER`, `ACTION_SET_FILE_SIZE`, `ACTION_WAIT_CHAR`, and
  `ACTION_DISK_INFO` — plus `dos.library`'s `Info()` call ixemul makes
  when resolving a path through `/`. An unknown packet action's
  `Res1` is now `DOSFALSE` rather than `-1`, which a caller reading it
  as a boolean (ixemul's `mkdir()`) previously misread as success.
  Verified against the real `ixemul.library` 80.1 SDK: a test program
  covering mkdir, open/create, read/write/lseek, fstat, ftruncate,
  `O_APPEND`, `O_EXCL`, `ENOENT`, rename, opendir/readdir, unlink, and
  rmdir now passes all 21 checks on `--cpu 68000` and `68020`, with and
  without `--sanitize`.

- **`exec.library`'s `Supervisor()` enters its routine through a real
  exception frame** (issue #192) — it used to push a 6-byte 68000
  frame regardless of the emulated CPU, so a 68010+'s `RTE` (which
  reads a format word after the PC) ran off the end of guest memory on
  `--cpu 68020`/`68040`. `Supervisor()` now switches to supervisor mode
  and the supervisor stack and pushes the frame the model's `RTE`
  actually pops — SR, PC, and on a 68010+ a format-0 vector word —
  the same way a real hardware exception does. This also fixes a
  second, independent gap: the routine may now make its own library
  calls and `RTE` anywhere, not just back to its caller, which
  unblocks `ixemul.library`'s `expunge()` cleanup (`sigreturn()`'s
  `Supervisor()`-based `longjmp()`) on normal program exit. gcc's
  `setjmp`/`longjmp` execute-testsuite cases now pass against both
  `ixemul` 47.3 and 80.1 at every optimization level.

- **libnix's `clock()` no longer crashes** — it reads
  `DOSBase->dl_TimeReq->io_Device` directly and calls through it at
  `ReadEClock`'s LVO instead of going through `OpenDevice`/`DoIO`, a
  documented RKRM idiom real `dos.library` relies on internally.
  `dl_TimeReq` previously held whatever the sentinel prefill left
  there; it's now a real `timerequest` pointing at `timer.device`,
  exactly as an explicit `OpenDevice("timer.device")` already
  produces.

- **`AllocDosObject`/`FreeDosObject`** gain the two remaining
  `<dos/dos.h>` types: `DOS_STDPKT` (a `StandardPacket` linked the
  documented way for `SendPkt`/`WaitPkt`) and `DOS_CLI` (a
  `CommandLineInterface` with its four `BSTR` buffers sized per
  `<dos/dostags.h>`'s `ADO_*Len` tags). Every object type the header
  defines is now implemented.

- Fixed a guest-heap leak in `Lock`'s `new_lock`: if allocating the
  synthetic filesystem port failed right after the `FileLock` struct
  itself was allocated, the `FileLock` block was never freed.

## 0.12

- **`ixemul.library`-linked programs run file I/O** (issue #186) —
  `ixemul`'s `__open()` does `AllocDosObject(DOS_FILEHANDLE)` for a
  `FileHandle` of its own, then drives the rest of the I/O with raw
  `DosPacket`s sent straight to a handler's message port instead of
  further library calls (the same packet-level idiom issue #24's
  `sc1.library` fix already covers for `ACTION_READ`/`WRITE`/`SEEK`/
  `END`). `AllocDosObject(DOS_FILEHANDLE)`/`FreeDosObject` are now
  real (reusing the same `FileHandle` allocation `Open` itself uses,
  with bookkeeping so a later explicit `FreeDosObject` doesn't race a
  packet-driven `Close`), and `handle_fs_packet` now also answers
  `ACTION_LOCATE_OBJECT` (the packet-level `Lock`), `ACTION_FINDINPUT`/
  `ACTION_FINDOUTPUT`/`ACTION_FINDUPDATE` (the packet-level `Open`),
  `ACTION_EXAMINE_FH`, and `ACTION_READ_LINK` (reusing the real
  host-symlink support issue #160 added). Every lock's `fl_Task` now
  points at the same synthetic handler port a `FileHandle`'s `fh_Type`
  does, since `ixemul`'s `__plock()` sends `ACTION_LOCATE_OBJECT`
  straight to a lock's own task to resolve path components — the real,
  documented AmigaOS idiom. Verified against the real `ixemul.library`
  80.1 SDK (Aminet `dev/lib/ixemul-80.1-m68k.lha`): a program linked
  against it now runs to completion of its own logic (see issue #192
  for a separate, still-open gap in its *exit* cleanup path).

- **`m68k` crate bumped to 0.14.7** — fixes three real FPU correctness
  bugs, all traced to the crate's old lossy extended-to-double/single
  conversion and extended-format exponent handling:
    - Issue #150: values below 2^-16382 were off by a factor of two
      (the crate read a biased exponent of 0 the x87 way, "treat it as
      if biased 1"; the MC68881 reads it as 2^-16383 with the integer
      bit still stored — M68000 PRM Table 1-6), and `FDIV`/`FSQRT`
      truncated instead of rounding to nearest.
    - Issue #155: `FMOVE` from an FP register to `.d`/`.s`/an integer
      format truncated instead of rounding — every hard-float `double`
      a program stores was up to 1 ulp off, rounded toward zero.
    - Issue #181: a denormal `double` round-tripped through an FP
      register (`fmove.d <mem>,fp0` then back out) came back as zero.

  Verified directly against each issue's own repro values (hand-built
  m68k instruction sequences) rather than just trusting the upstream
  changelog — all three now match the expected bit patterns exactly,
  including `FDIV`'s correctly-rounded last digit. Found and fixed via
  the gcc toolchain's test suite running under `--cpu 68020 --fpu`.

- **Three `ixemul.library` 80.1 startup gaps fixed** (issue #178) —
  with issue #175's `AllocEntry` and the `--libs-dir` vector-table cap
  raise already in place, an `ixemul`-linked program's library-init
  path still stopped on three more calls: `dos.library`'s
  `StartNotify`/`EndNotify` (unhandled — `ix_init.c`'s `ENV:` watch now
  fails cleanly with `ERROR_ACTION_NOT_KNOWN`, which it already
  tolerates, instead of crashing the run); `AddIntServer(INTB_VERTB)`
  (refused on principle before — `ix_open.c` adds one unconditionally
  on every `OpenLibrary`, so `VERTB` is now accepted and tracked,
  though still never fired, since there's still no VBlank tick model);
  and `pr_ReturnAddr`/`cli_DefaultStack` (never populated — `ixemul`'s
  stack-extension logic follows the real `RunCommand` convention for
  both, and with them left at zero it always "extended" the stack
  using bounds computed from address zero, corrupting the live stack
  mid-copy; both are now laid out for real, right below the exit-stub
  return address already at the initial `sp`).

- **`--sanitize` no longer false-positives on `fmovem.x <list>,-(sp)`**
  (issue #180) — the below-stack-pointer "grace band" that forgives a
  push's own store landing below the stack pointer before the run loop
  republishes it was sized for `movem.l`'s widest push (16 integer
  registers, 64 bytes), but `fmovem.x` can push up to 8 FPU registers
  at 12 bytes each (96-bit extended precision) for 96 bytes — wider
  than the band, so a 6-register FP-register-save prologue (gcc's own)
  flagged its deepest bytes as invalid. The band is now 96 bytes.

## 0.11

- **`AllocEntry`/`FreeEntry` implemented** (the other half of issue
  #175) — `ixemul.library`'s init calls `AllocEntry()` right after
  reading its environment variables, which was the first unhandled
  library call on the way to running `-mcrt=ixemul` binaries. Each
  entry is allocated exactly as `AllocMem` would with that entry's own
  `MEMF_*` requirements (`MEMF_CLEAR` honoured per entry), failure
  returns the failed entry's requirements with bit 31 set (the
  documented, unusual convention), and a partial failure backs out
  fully — the post-SetPatch behavior that's been ROM since V36, not
  the leaky V1.x one the autodoc's BUGS section describes. Blocks
  handed out get the full `--sanitize` treatment (redzones,
  uninitialised marking, use-after-free on `FreeEntry`), same as
  `AllocMem`'s.

- **`--cpu 68040`/`68060` now default to the full chip with its on-die
  FPU present** (issues #174/#175) — after #167's fixes, a plain
  `--cpu 68060` (no `--fpu`) inherited the global no-FPU default and
  ran as an FPU-less 68060, so an ordinary `-m68020-60 -m68881` binary
  died on its first FPU instruction unless `--fpu` was spelled out,
  while the equivalent plain `--cpu 68040` ran it fine — the two full
  chips disagreeing about the same default. Both now resolve the FPU
  as present unless `--no-fpu` is given explicitly (`--cpu 68040
  --no-fpu` still substitutes to `68ec040`; `--cpu 68060 --no-fpu`
  still selects the genuinely FPU-less 68LC060/68EC060 with the clean
  vector-11 stop). With the FPU present, `AttnFlags` now also reports
  `AFF_68881|AFF_68882` alongside `AFF_FPU40`, matching a real
  68040/68060 system booted with SetPatch — programs commonly test
  `AFF_68881` alone to mean "an FPU is present" (`ixemul.library`'s
  init is one); the FPU-less 68060 case advertises no FPU bits at all,
  as a real LC/EC060 machine does.

- **`--libs-dir` can load libraries with large vector tables, like
  `ixemul.library`** (issue #171) — the loader's "treat an unterminated
  vector table as corrupt rather than scanning forever" safety cap was
  256 entries, comfortable headroom for an ordinary AmigaOS library
  (`dos.library` has about 170) but too small for a shared C library:
  `ixemul.library` exports around 720 functions, so loading it via
  `--libs-dir` was refused outright as "corrupt" even though the file
  is fine. Raised to 1024. Whether `ixemul`-linked binaries actually
  run under volamos afterward is a separate, unexamined question (it
  wants a real process environment this runtime doesn't fully provide)
  -- this only fixes the loader's own refusal to read the file.

- **`--cpu 68040 --no-fpu` now behaves correctly instead of silently
  doing nothing, and `--cpu 68060 --no-fpu` no longer crashes** (issue
  #167, both halves) — the full 68040/68060 always have their on-die
  FPU on real hardware (there's no plug-in-68881 option to leave out,
  unlike 68020/68030), so before this fix the CPU core kept executing
  every FPU instruction regardless of `--no-fpu` while `AttnFlags`
  told the guest there was no FPU, a combination no real chip has.
  `--cpu 68040` combined with an explicit `--no-fpu` now runs as
  `--cpu 68ec040` instead — the model that really has no FPU at all —
  printing a one-line note; pass `--cpu 68ec040`/`68lc040` directly to
  skip it. `AttnFlags`' `AFF_FPU40` bit is now also unconditional for
  `--cpu 68040`/`68060` (previously gated on `--fpu`, which was itself
  the source of the lie). `--cpu 68060 --no-fpu` had a separate, deeper
  bug: the `m68k` crate's own internal 68060 FPU-disabled exception
  delivery bypasses this runtime's usual guest-exception interception
  entirely, landing on whatever garbage happened to sit at vector 11's
  slot and manifesting as a baffling "continuation stub trapped ...
  with no pending continuation" — now mitigated by pre-seeding that
  vector with a dedicated stub that reports a clean, attributable stop
  instead, without affecting any other `--cpu`/`--fpu` combination's
  existing (correct) behavior, including a guest that installs its own
  real FPU-probe handler there.

- **`--sanitize` now reaches `exec.library`'s `Allocate`/`Deallocate`**
  (issue #83, Tier 1) — a successful `Allocate` marks its returned
  block uninitialized and `Deallocate` poisons the freed block as
  used-after-free, the same shadow-map states the `AllocMem`/`AllocVec`
  family already got. This matters because a C program's `malloc`
  (under both libnix and newlib) takes a few big blocks via `AllocVec`
  and then sub-allocates from its own pool with `Allocate`, so most of
  a real C program's heap traffic was previously invisible to the
  detector entirely. No redzones yet (that's Tier 2, a separate,
  bigger decision noted in the issue) — so a `malloc` overrun one byte
  past the end of a block still isn't caught, only use-after-free and
  uninitialized reads. See [`--sanitize`](CLI-Reference.md#-sanitize).

- **`FINT`/`FINTRZ` no longer trap under `--cpu 68060`** — the `m68k`
  CPU core crate's 68060 model wrongly treated both as unimplemented in
  hardware (true of the 68040, but the 68060 brought them back), so a
  correctly built 68060 binary that used them — GCC emits `FINTRZ` for
  `-m68060`, and libm's `exp()` hits it — died with an unimplemented-
  instruction exception under `--cpu 68060 --fpu`, with or without
  [`--fpsp-emulate`](CLI-Reference.md#-fpsp-emulate). Fixed upstream and
  picked up by the crate update to 0.14.5; there is no volamos-side
  change. The transcendentals, `FMOD`/`FREM`/`FSCALE`, `FGETEXP`/
  `FGETMAN`, `FSINCOS` and the other genuinely removed instructions
  still trap as on real hardware. This clears the known issue listed in
  the v0.10 release notes.

- **`--uae-debug`: UAE's debug sprintf port** (issue #140) — a
  program that formats debug text with plain stores to `0xBFFF00` (the
  channel WinUAE/amiberry expose as `debug_mem`) now gets that text on
  `stderr` instead of nothing: a store at `+0` pushes an argument, a
  long store at `+4` prints a format string, a long store at `+8`
  switches to a `va_list`-style argument block in guest memory. Format
  codes are `%% %c %s %b %p %x %X %d %i %u %o` with C flags, width and
  precision; integers are 16-bit unless the directive has an `l`. The
  68000/68010 word-pair stores UAE latches are honoured. The port works
  whatever `--ram` is (stores are intercepted before the memory lookup),
  its 12 bytes are kept out of the guest heap, `--sanitize` does not
  report stores to it, and it forces `--no-jit` like `--sanitize` does.
  Off by default and CLI-only; nested `System()`/`Execute()` runs
  inherit it. The same flag also enables the `uaelib` log call below.

- **`--uae-debug`: UAE's `uaelib` debug-log trap** (issue #140) — with
  the flag on, a C-style call to `0xF0FF60` (`calltrap(86, "message")`
  as declared in amiberry's `uae_pragmas.h`, used by e.g. the
  vscode-amiga-debug toolchain) writes `DBG: message` to `stderr` and
  returns 1 in `D0` (0 for a bad pointer). Only mode 86 is implemented;
  any other mode returns 0 with a one-time-per-mode warning. It is a
  code address, so it needs `--ram` of 16 MiB or more (a startup
  warning says otherwise); its two bytes are kept out of the guest
  heap, it works on every `--cpu`, and with the flag off nothing
  changes.

- **`--emu68-debug`: Emu68's debug byte port** (issue #140) — a
  byte-sized store to the absolute address `0xDEADBEEF` (the debug
  console of Emu68, the PiStorm JIT) now writes that byte to `stderr`,
  raw: no newline or prefix added. Word and long stores there stay
  ordinary memory. Needs a 32-bit CPU (`--cpu 68020` or later): the
  68000/68010 present `0x00ADBEEF`, so the port never triggers and a
  startup warning says so. Off by default and CLI-only; forces
  `--no-jit` like `--uae-debug`, composes with it, and is inherited by
  nested runs.

- **`SIGTERM` and a second `SIGINT` now force-exit immediately**
  (issue #151) — `volamos` could keep running after `SIGTERM`/`SIGINT`
  if the guest never made a library call: host signals are only folded
  into the guest as a cooperative `SIGBREAKF_CTRL_C` at a dispatched
  library-call boundary, so a tight, call-free guest loop could never
  observe either. `SIGTERM` now terminates the process on receipt --
  it means "terminate", not "ask the guest nicely" -- exiting with the
  shell's usual `128 + SIGTERM` (143). A *second* `SIGINT` (arriving
  before the first was folded into the guest) also force-exits,
  matching the double-Ctrl-C "I mean it" convention most interpreters
  use, exiting `128 + SIGINT` (130). A single `SIGINT` keeps the
  existing cooperative-delivery behavior, unchanged. Both forced paths
  use `_exit` directly from the signal handler.

- **`--cache`: an opt-in direct-mapped instruction-cache model**
  (issue #148) -- `--clock-mhz` timings treated every instruction fetch
  as a free cache hit, so cache-thrashing effects never showed up: a
  loop bigger than the 68020/030/060's on-chip cache, `-Os` vs `-O2`
  code-size trade-offs, block duplication, etc. all cost nothing.
  `--cache` adds a real direct-mapped model, sized by `--cpu` (256
  bytes on 68020/68030, 4096 on 68040/68060), wired into the `m68k`
  crate's own cache-aware cycle tables. `CacheClearU`/`CacheClearE`
  now actually invalidate the model instead of being pure no-ops. Off
  by default, so existing `--clock-mhz` numbers stay comparable. Known
  limitations: no effect on `--cpu 68040` (the crate's 68040 timing
  model doesn't consult cache state at all yet), `CacheControl`'s
  `CACRF_EnableI` toggle isn't wired to the model, and data-cache/
  memory-wait-state modeling (also proposed in #148) is explicitly not
  included -- left as a follow-up.

- **`RunCommand()` now really overlays the calling process** (issues
  #8 and #156) -- it used to run the invoked seglist through a
  brand-new `Runtime`/`CpuCore`/`FlatMemory`, the same path `System()`/
  `Execute()` use (correct for those two, which really do spawn
  independent processes on real hardware, but wrong for `RunCommand`:
  real AmigaOS runs it as a subroutine *in the caller's own process*,
  inheriting whatever the caller left in its registers -- `FPCR`/
  `FPSR` included -- and leaving its own writes behind for the caller
  to see afterward). `RunCommand` now resolves the entry point directly
  from the already-`LoadSeg`'d bytes in guest memory, carves a stack
  region from the caller's own heap, and runs the invoked program
  through the ordinary dispatch loop via the `trampoline` primitive,
  resuming the caller once it returns with `D0` as the exit code.
  `System()`/`Execute()` are unaffected -- they keep the nested-
  `Runtime` path. A real consequence of running on the same CPU: no
  register is actually safe across a `RunCommand` call, matching real
  hardware (a program invoked this way is free to clobber `D0`-`D7`/
  `A0`-`A6` exactly as it pleases).

- **dos.library: `ExamineFH`, `DupLockFromFH`, `ParentOfFH`,
  `GetCurrentDirName`, `SetFileSize`, `SplitName`, `SetProgramName`**
  (issue #159, "Tier 1") -- codewiz's newlib-porting feedback flagged
  that volamos 0.10 aborted the program on several dos.library calls a
  real libc port needs: `fstat()` had to fall back to `Seek`, `getcwd()`
  to `Lock("")`+`NameFromLock`, and `link()`/`symlink()`/`fchdir()` were
  implemented but excluded from CI pending a real-AmigaOS run. These
  seven are the calls that were genuinely cheap to add because they
  reuse infrastructure that already existed (`Examine`/`Lock`'s own
  `fill_fib`/`new_lock` helpers, `Vfs::cwd()`, `Seek`'s offset-mode
  resolution, `GetProgramName`'s own BSTR handling) rather than needing
  new capability.

- **dos.library: `OpenFromLock`, `ChangeMode`** (issue #159, "Tier 2")
  -- cheap in the same sense as Tier 1 above, but needed a small
  refactor first: `DosState::open` was split into its VFS-resolution
  step and a reusable `open_resolved` that `OpenFromLock` could call
  directly on an existing lock's already-resolved path, relinquishing
  the lock on success.

- **dos.library: `MakeLink`, `ReadLink`, `LockRecord`/`LockRecords`/
  `UnLockRecord`/`UnLockRecords`** (issue #160, "Tier 3") -- the
  remaining, genuinely new-capability half of codewiz's feedback above.
  `MakeLink` maps real AmigaOS "soft link"/"hard link" semantics onto a
  real host symlink/hard link (`soft != FALSE` creates a symlink via
  `std::os::unix::fs::symlink`, pointing at a target that need not
  exist yet, matching real soft links' documented "resolved lazily"
  semantics; `soft == FALSE` creates a `std::fs::hard_link` from an
  existing lock). `ReadLink` reports a real host symlink's raw target
  string back to the caller. This runtime deliberately does **not**
  implement the real AmigaOS-level "filesystem returns
  `ERROR_IS_SOFT_LINK`, DOS calls `ReadLink`, retries" protocol inside
  `Lock`/`Open`/`Examine` -- a host symlink already resolves
  transparently through ordinary host filesystem calls, so those calls
  "just work" on a soft link without it. Symlink creation is Unix-only;
  on other targets `MakeLink`'s soft-link half reports a clean `IoErr()`
  rather than attempting a host call that would need elevated
  privileges/Developer Mode. `LockRecord`/`LockRecords`/`UnLockRecord`/
  `UnLockRecords` (byte-range record locking) are cheap, always-
  succeeds stubs -- this runtime models no real concurrency, so there's
  nothing a record lock could actually enforce.

## 0.10

- **`Cause()` software interrupts, and loud interrupt-registration
  stubs** (issue #136) — `exec.library`'s `Cause` now works for real:
  the node is marked `NT_SOFTINT` (a node already pending is ignored,
  with no nest count), queued on one of exec's five priority levels
  (-32/-16/0/+16/+32 from `ln_Pri`, truncating in-between values; a
  priority outside -32..=+32, a `NULL` node or a `NULL` `is_Code` stops
  the run with an error, before the node is touched), and its handler runs before
  `Cause` returns — highest priority first, FIFO within a level — with
  `A1` = `is_Data`, `A5` = `is_Code`, `A6` = ExecBase. A `Cause` made
  from inside a handler is queued and runs once the current handler
  returns; the node type goes back to `NT_INTERRUPT` just before its
  handler is entered. The caller's `A5` and `A6` are restored after
  the queue drains. `Disable`/`Enable` still keep no nest count, so a
  `Cause` inside a `Disable` section runs its handler immediately
  instead of at `Enable`. `SetIntVector`, `AddIntServer` and
  `RemIntServer` now stop the run with a message naming the requested
  `INTB_*` interrupt and explaining that this runtime never delivers
  hardware interrupts, rather than the generic unhandled-call text.
  These are deliberately not "register and ignore": a server that
  never fires would hang or misbehave far from the cause.
  Asynchronous interrupt delivery (VBlank, timers, CIA) is not
  implemented.
- **Non-`RTF_AUTOINIT` disk libraries, and the `exec.library` calls
  their init code needs** (issue #133) — `OpenLibrary` can now load an
  `NT_LIBRARY` whose `struct Resident` has no `RTF_AUTOINIT` flag, the
  shape real Kickstart modules such as `graphics.library` use:
  `rt_Init` is code that is called directly (`D0` = 0, `A0` = segList,
  `A6` = ExecBase, as `InitResident` does) and builds the library
  itself, returning the base in `D0`. Previously this was rejected
  with "Resident isn't RTF_AUTOINIT". If the routine adds itself to
  `LibList` but returns `NULL`, the library is found there by its
  Resident name; if it does neither the open is refused. The loader
  no longer double-links a library that already called `AddLibrary`,
  and since such a library owns its base's memory (its Close/Expunge
  code frees it, as on real exec) the host never frees or unlinks it a
  second time on the last close. New guest-callable `MakeLibrary` (runs
  its `init` routine too), `MakeFunctions`, `InitStruct` (the full
  `exec/initializers.i` byte-command interpreter, which also means an
  `RTF_AUTOINIT` library's non-`NULL` `InitStruct` table is now
  applied instead of rejected) and `AddLibrary` (links the node into
  `LibList` by priority and makes it openable by name, with no disk
  file). Also added alongside, since a hand-rolled init commonly
  reaches for them: `SumLibrary` (checksums the jump table's vector
  addresses into `lib_Sum`; a mismatch on a library not marked
  `LIBF_CHANGED` raises a recovery `Alert(AN_LibChkSum)`, reported on
  `stderr`), with `AddLibrary` setting `LIBF_SUMUSED` and computing the
  initial sum and `SetFunction` keeping it current; `RemLibrary` (calls
  the library's own Expunge vector and, for a non-zero segList result,
  unlinks/unloads it like the `CloseLibrary` delayed-expunge path, while
  a zero result leaves it resident); `AddResource`/`RemResource`/
  `OpenResource` on a real `ExecBase.ResourceList` (no built-in
  resources are modelled, so `OpenResource` of e.g. `misc.resource`
  returns `NULL`); and `TypeOfMem`, which classifies by address like a real machine: the
  first 2 MiB (including the reserved low region) is chip RAM
  (`MEMF_PUBLIC|MEMF_CHIP`), 2 MiB up to the end of guest RAM is fast
  (`MEMF_PUBLIC|MEMF_FAST`), and anything past the end of RAM is `0`
  (the chip range is capped when `--ram` is under 2 MiB). `AllocMem`
  still ignores the chip/fast flags, so which answer an allocation gets
  depends only on where the heap placed it. Interrupt servers and hardware access
  from a library's init (custom-chip registers) remain out of scope.
- **`--fpsp-emulate`** (issue #129) — software-emulates the
  instructions a real 68060 removed from silicon (most FPU
  transcendentals — FSIN/FCOS/FATAN/FETOX/FLOGN/FMOD/FSCALE/FINT/
  FGETEXP/FGETMAN/FSINCOS/... — plus a handful of integer ops: MOVEP,
  CHK2/CMP2, misaligned CAS/CAS2, 64-bit MUL/DIV) instead of taking a
  real "unimplemented instruction" exception for them, only meaningful
  together with `--cpu 68060`. Off by default, matching real 68060
  hardware fidelity — without it, a 68040-FP-targeted binary traps the
  same way it would on real silicon, since volamos has no equivalent
  of `68060.library`'s boot-time (`SetPatch`) exception-vector
  patching to emulate them for every later process the way real
  AmigaOS does. The `m68k` crate backing this runtime already had both
  the real-hardware trapping behavior and a reference software
  implementation to fall back to (`emulate_unimplemented_060`); this
  just exposes the existing flag on volamos's own CLI. CLI-only, like
  `--sanitize`/`--net`/`--clock-mhz` — not a `~/.volamos`/`.volamos`
  config key — and propagates to a nested `System()`/`Execute()`/
  `RunCommand()` run the same way those do.
- **`exec.library`'s `SetFunction`** — patches a single library
  jump-table entry with a real `JMP` to guest code and returns a
  function pointer the caller can chain through to the original
  behavior, matching real `SetFunction` semantics. Previously
  deliberately out of scope (see `docs/plan.md`'s 2026-08-19 gap audit)
  on the assumption it would need a "call back into guest code"
  primitive this runtime didn't have; it turns out not to need one —
  the entry just needs to stop being a host trap and become a real
  `JMP`, which the `m68k` backend already executes as ordinary guest
  code, the same trick `crate::execlib::make_library`'s `MakeLibrary`
  already uses for a genuinely `LoadSeg`ed library's own vectors. The
  "old function" returned for a first-ever patch is a synthesized stub
  (a verbatim copy of the entry's previous bytes) rather than a bare
  sentinel, so a guest hook that calls through it to get default
  behavior — the common real-world `SetFunction` idiom — works, not
  just a bare patch/restore pair. Doesn't yet support patching an
  auto-created fake (vamos-escape-hatch) library's jump table, which
  lacks the real 6-byte-per-vector spacing a `JMP abs.l` needs. A patch
  only affects the single guest run that installed it — there's no
  persistence across separate `volamos` invocations or shared
  system-wide library state, so this is for testing a program's own
  hooking logic against itself, not emulating a real system-wide patch
  tool.
- **`dos.library`'s `CompareDates`** — compares two `DateStamp`s
  field by field (`ds_Days`, then `ds_Minute`, then `ds_Tick`),
  returning a negative/zero/positive `D0` the same way real
  `CompareDates` does. Was already in the LVO table but had no
  handler registered; closes that gap.
- **`--libs-dir HOSTDIR`** — loads a real 68k library file from
  `HOSTDIR` instead of this runtime's own native implementation, for
  any library whose filename matches an Amiga library name exactly
  (e.g. `HOSTDIR/utility.library`), checked before this runtime's own
  native/fake library resolution. A library not found there falls
  back to normal resolution, unchanged; one found there but
  structurally invalid (no `Resident`/romtag, not `RTF_AUTOINIT`, ...)
  is a hard error, not a silent fallback to the fake-stub path --
  useful for testing a program against a real library implementation
  (benchmarking a real `utility.library` against this runtime's own),
  or validating a replacement library (e.g. a custom `graphics.library`)
  against real guest programs. Deliberately opt-in and CLI-only, not a
  `~/.volamos`/`.volamos` config key.

## 0.9

- **`--sanitize` exits `99` on a violation, and no longer misreports a
  `longjmp` return as a stack-smash** (issue #118). A `longjmp` returns
  through its `setjmp` slot, which a later call's frame may still
  occupy if nothing unwound it first — the check now recognizes a
  return landing on a reused slot instead of reporting it. Separately,
  a run that logged any violation now exits with status `99` instead
  of the guest's own exit code, so a harness that only checks the exit
  status doesn't pass a run that corrupted memory; a program started
  with `System()`/`Execute()` from inside the run still returns its
  own code to its caller.

- **The current task is now a real CLI process, and a bare `System()`
  command is looked up in `C:`** (issue #117). The task previously had
  `pr_CIS`/`pr_COS`/`pr_ConsoleTask` all zero, so startup code reading
  them directly instead of calling `Input()`/`Output()` — DICE's does —
  ran with no stdin, stdout or stderr; `SelectInput`/`SelectOutput` now
  keep those fields in step. Separately, a `System()`/`Execute()`
  command with no volume was resolved only against the current
  directory, but the real shell also searches `C:` — SAS/C's `sc`
  invokes its linker as `slink WITH ...` and failed on exactly this.

- **Dispatch now recognizes task-struct corruption instead of
  misreporting it as stack bounds.** `check_stack_bounds` reads
  `tc_SPLower`/`tc_SPUpper` fresh from guest memory on every dispatched
  trap, but a guest that overflows its stack without making a single
  library call in between can push `A7` all the way down through the
  task struct before the next trap gets a chance to fire — by then the
  "bounds" it reads are stack debris, not real bounds, and the old
  message presented that debris as the task's stack and suggested a
  larger `--stack`, a knob that can't help. Inverted bounds
  (`lower > upper`) are unambiguous: no runtime code path ever produces
  them. The diagnostic now says what actually happened — the task
  struct was overwritten and the overflow predates this call — instead
  of printing garbage numbers as if they meant something. Found
  debugging a Rust/LLVM-m68k guest whose panic handler re-panicked
  forever (an LLVM M68k backend miscompile), descending ~16 MB of stack
  with no trap in between.

- **Loader: support `HUNK_RELRELOC32`** (`0x3FD`) (issue #116). Same
  on-disk shape as `HUNK_RELOC32` (a `uint32` count/hunk-number/offsets
  list), but the arithmetic is PC-relative rather than absolute:
  `mem[loc] += target_hunk_addr - (this_hunk_addr + loc)`. Hit loading
  a real `rustc`-for-m68k-Amiga `-fPIC`-style binary that volamos
  previously rejected outright as an unrecognized hunk type.

- **Math libraries: condition codes extended to the basic arithmetic
  functions** (issue #113). Follows up #112's `SPCmp`/`SPTst` fix:
  verified against real Kickstart 3.1 (40.68) via Copperline that
  mathffp.library's `SPAdd`/`SPSub`/`SPMul`/`SPDiv`/`SPAbs`/`SPNeg`/
  `SPCeil`/`SPFloor` also set `N`/`Z` to match the result's actual
  sign/zero-ness, not just the compare/test functions. Added real
  regression coverage that branches on the condition codes directly
  (SAS/C's own idiom), since the existing tests only ever checked `D0`.
  IEEE single-precision arithmetic's flags were left alone pending
  follow-up — probing them on real hardware hit an unexplained crash
  partway through verification.

- **Math libraries: `Cmp`/`Tst` now set the condition codes** (issue
  #112). `IEEEDPCmp`, `IEEEDPTst`, `IEEESPCmp`, `IEEESPTst`, `SPCmp` and
  `SPTst` returned their result in `D0` only, but the real ROM also
  leaves it in the condition codes — and SAS/C's `scmieee.lib` branches
  on those without looking at `D0`, so every double comparison in a
  SAS/C program read as equal and `exp()` returned `HUGE_VAL` from its
  overflow check.

- **`--clock-mhz` reports native-handler call counts at exit**
  (issue #109). Native library handlers (`CopyMem`, `Write`, ...) run in
  zero emulated cycles — a documented limitation — but a benchmark had
  no way to see how much of its work vanished that way. A third report
  line now itemizes it: total native calls, the top handlers by count,
  and the bytes `CopyMem`/`CopyMemQuick` moved. Prompted by a real
  GCC-codegen benchmark (AmigaPorts/m68k-amigaos-gcc#89) where a memcpy
  test "improved" 49% under volamos against 5% on real hardware —
  exactly the signature of copies disappearing into a zero-cycle native
  handler, and now diagnosable from volamos's own output.

- **CLI argument parsing migrated to clap** (issue #101). User-visible
  improvements:
    - `volamos --version` works (long form only — `-V` stays
      `--volume`), prints to stdout, so `V=$(volamos --version)` does
      what you'd expect. Previously there was no version flag at all and
      the token was treated as a program path.
    - A mistyped flag before `<program>` is now a clean error with a
      did-you-mean suggestion (exit code `2`) instead of surfacing as
      `couldn't read '--sanitze': No such file or directory`. A program
      file genuinely named with a leading `-` is still expressible as
      `./-foo` or `-- -foo`.
    - `--flag=value` spellings now parse: `--clock-mhz=25` (a reported
      failure), `--stack=256K`, and friends previously fell through to
      the catch-all and were treated as the program name.
    - `--help` output is generated from the flag declarations themselves
      (so it can't drift), grouped into Logging / Filesystem / Machine /
      Execution / Instrumentation / Networking sections.

  Everything after `<program>` still reaches the guest verbatim, even
  tokens spelled like volamos's own flags; config-file precedence is
  unchanged.

    **Breaking** — command lines that worked before and now behave
    differently:

    - A program path given bare with a leading `-` (`volamos -foo`) is
      now an unknown-flag error; spell it `./-foo` or `-- -foo`. (A
      deliberate trade: every *mistyped flag* used to be silently tried
      as a program path instead of being diagnosed.)
    - A command-line parse error exits `2` (the conventional usage-error
      code) instead of `1`; `1` still means the parse succeeded but the
      run failed. Scripts testing for the specific value `1` on a bad
      invocation need updating.
    - `--help` prints to stdout (and still exits `0`); it used to print
      to stderr.
    - Diagnostic wording for parse errors is clap's, so anything
      matching the old exact stderr text needs updating.

- **`--clock-mhz` reports instruction and bus-access counts alongside
  emulated cycles** (issue #107). A second stderr line at exit —
  instructions executed, bus accesses split into read/write, and the
  derived cycles-per-instruction and accesses-per-instruction ratios —
  makes a run's memory intensity visible from the run itself. volamos
  bills no bus wait states, so its emulated time is close to real
  hardware for arithmetic-bound code and very optimistic for bus-bound
  code — measured between 1.02x and 25x against cycle-paced hardware on
  real benchmarks (issue #105), and accesses-per-instruction is the
  number that says which end of that range a given workload sits at.
  `read` includes instruction fetch, so its floor sits a little above
  1.0; `write` carries no fetch component and is the cleaner signal.

- **`--clock-mhz` reports total emulated cycles at exit** (issue #104).
  Previously the cycle counter was only reachable indirectly — a guest
  had to call `ReadEClock` and report its own elapsed time, which works
  for an instrumented benchmark but leaves a plain binary unmeasurable,
  where `vamos -v` has printed an equivalent "total cycles:" line all
  along. The new exit line goes to stderr (so a harness parsing the
  guest's own stdout never sees it) and prints even when the run ends
  in an error. Cross-checked against vamos on the same binary: within
  0.3%–1.0% agreement between the `m68k` crate's timing tables and
  Musashi's, two independently-implemented cycle models.

- **Added `--clock-mhz`: emulated time from `ReadEClock`** (issue
  #102). Makes `timer.device`'s `ReadEClock` report time derived from
  the CPU's own emulated m68k cycle count at a configurable rate,
  instead of host wall-clock time, so compiler A/B benchmarks under
  volamos are reproducible and independent of host load. Errors
  cleanly when combined with `--sanitize` (the cycle-counted run path
  never calls the sanitizer's per-instruction hooks, which would leave
  its shadow tracking silently stale) or an explicit `--jit` (the trace
  JIT never tracks a cycle count). `GetSysTime`/`TR_GETSYSTIME`/
  `DateStamp`/`CurrentTime` are untouched; real hardware derives the
  E-Clock from chipset timing, not the CPU clock, so `D0` always
  reports `ECLOCK_PAL_HZ` regardless of the configured rate.

## 0.8

- **`--sanitize` no longer reports a recycled heap block as
  use-after-free** (issue #95, reported by Bernie Innocenti). Once a run
  freed a block and the heap handed those same addresses back out, every
  write into the *new* allocation was reported against the *old* one's
  poison — one violation per byte, which slowed a BenchWork run from 10
  seconds to 6 minutes and looked like a hang.

  The clearing now happens inside the guest heap, at the single point
  where a block leaves its control, and the allocator takes the address
  space as a parameter so a new allocation site cannot compile without
  it. That matters because `AllocMem`/`AllocVec`/`AllocPooled` are only
  3 of some four dozen places that carve guest structures out of that
  heap — the `FileHandle` a `dos` `Open` returns, the `FileLock` a `Lock`
  returns, a `ReadArgs` argument buffer and many more — and any of them
  can be handed a poisoned block. Fixing only the exec allocators left a
  guest that freed a large block and then opened a file still reporting
  46 phantom use-after-free writes.

  Separately, `--sanitize`'s slowdown on a violation-heavy run is gone:
  the per-byte access check was deciding "did that byte report?" by
  summing the hit counts of every violation already logged, so the cost
  grew with the log. A 400,000-violation run goes from 1.33s to 0.03s,
  with identical output.

- **`--ram` above 16 MiB is now refused on a 68000/68010** (issue #98)
  instead of producing a program that dies confusingly later. Those CPUs
  have a 24-bit address bus, and the guest stack sits at the top of the
  address space, so `--ram 32M` on the default `--cpu 68000` put the
  stack pointer at an address the CPU cannot express: it wrapped, a
  `JSR` into a library pushed its return address into low memory, and
  the `RTS` popped whatever was there — surfacing several calls later as
  "continuation stub trapped at 0x000000c4 with no pending continuation",
  which points at nothing useful. It now fails up front naming both
  flags, the way an oversized `--stack` already did. Pass `--cpu 68020`
  (or later) for a 32-bit address bus. The default `--ram` is exactly
  16 MiB, so only a raised `--ram` was ever affected.

- **`pr_Arguments` is now populated on the fake `struct Process`.** `A0`/`D0`
  carry the command-line buffer at process entry, but real AmigaOS exposes
  the same string again through `pr_Arguments`, and volamos left that field
  permanently `NULL`. Found running the real
  [sidick/micropython](https://github.com/sidick/micropython) Amiga port,
  whose startup reads `argv` from `pr_Arguments` rather than `A0`/`D0`: it
  saw "no arguments" and dropped into its REPL even when a script path was
  passed.

- **`AllocDosObject`/`FreeDosObject` now support `DOS_FIB`** — a zeroed
  `struct FileInfoBlock`, the same shape as the already-supported
  `DOS_RDARGS` and `DOS_EXALLCONTROL`. Also found via the micropython port,
  whose `os.walk()` allocates its own `FileInfoBlock` this way instead of
  using `ExAll`.

- **`SetVar(name, NULL, ...)` on a variable that does not exist now succeeds
  silently**, as real `SetVar` does — and so does `DeleteVar`, which is
  implemented in terms of it. Both the local-variable path and the
  `ENV:`-backed global one were returning `ERROR_OBJECT_NOT_FOUND`. Verified
  against real Kickstart.

- **`OpenLibrary` now ignores garbage in the high word of the requested
  version**, matching the `CMP.W` real ROMs use: a caller passing
  `$30000000` in `D0` gets the library, where volamos previously compared
  all 32 bits and refused. Found via a recent AROS fix ("Frontier 2") that
  identified the same divergence in AROS; volamos had been reproducing the
  bug rather than the hardware. `D0` itself is left untouched for the `Open`
  vector, as on real hardware.

## 0.7

- **The heap detectors now cover four more allocators** (issue #83,
  tier 0): `utility.library`'s `AllocateTagItems`, `dos.library`'s
  `AllocDosObject`, and `exec.library`'s `CreateIORequest` and
  `CreateMsgPort`, plus their matching free calls. All four carve from
  the same guest heap as `AllocMem`, so redzone *space* was already
  being reserved for them whenever `--sanitize` was on — only the
  shadow marking was missing, which meant a guest overrunning a
  `FileInfoBlock`, an `RDArgs`, a `MsgPort` or a `TagItem` array that
  volamos handed it went unreported.

  It found a real bug on the first sweep: the PhxAss assembler asks
  `CreateIORequest` for 40 bytes (`sizeof(struct timerequest)`) and then
  reads two bytes one past the end. Harmless on real hardware, where
  that read lands in whatever follows on the heap, which is exactly the
  class of latent bug this exists to surface. So **PhxAss is no longer
  silent under `--sanitize`** — that one report is expected;
  `--sanitize-ignore-pc` silences it if you want a clean baseline.

  Still not covered: `exec.library/Allocate`, where the guest owns the
  memory pool, and which is where a C runtime's `malloc` actually
  sub-allocates.

- **Diagnostics now name the source location** (issue #74). Sanitizer
  violations are annotated with `file:line` when the program carries a
  `HUNK_DEBUG` `LINE` block (SAS/C's `DEBUG=LINE`, PhxAss's
  `LINEDEBUG`), falling back to `symbol+offset` from `HUNK_SYMBOL`
  otherwise, and to the bare address when a binary carries neither. The
  raw PC is always kept alongside, since that is what a disassembly
  needs.

  Worth knowing what this does and doesn't reach: m68k-amigaos-gcc
  emits *stabs* debug info, which isn't decoded, so `-g` alone doesn't
  give `file:line` — but gcc binaries do carry symbols, so a real
  gcc-built stack-smash now reports
  `expected 0x00002b40, found 0x41414141 ... (at ___main+0x3c)`.
  `static` functions never appear in a symbol table, so attribution
  inside one falls to the nearest exported symbol.

  Also new: `fixtures/linetest`, a repo-owned binary carrying real
  `LINE` data (PhxAss-built, since `amiga_asm.py` can't emit debug
  hunks), so the parser's tests don't depend on artefacts that vanish.

- **Added `--dirty-heap`** (issue #80): fills every allocation made
  without `MEMF_CLEAR` with `0xA5` instead of leaving it zeroed, so a
  guest that relies on uncleared memory being zero fails here the way it
  can on real hardware — where `AllocMem` returns whatever debris was
  there. `MEMF_CLEAR` allocations are untouched. Deliberately
  independent of `--sanitize`, because this one changes what the guest
  sees rather than only observing it, and `--sanitize`'s
  never-perturb-the-program property is worth protecting (re-verified:
  the real SAS/C compiler's output object file is still byte-identical
  under `--sanitize`).

  This also settled a verdict `--sanitize-uninit` had to leave open: the
  real PhxAss assembler reads an uninitialized field from a ~568-slot
  table, and with the fill on its output is byte-identical (checked on a
  60-symbol source as well as a trivial one), so it does not act on
  those values. Benign, not a latent bug.

- **Added `--sanitize-uninit`** (issue #68): opt-in uninitialized-read
  detection on top of `--sanitize`, plus `--sanitize-ignore-pc` for
  silencing a site you have already triaged. Byte-granular, so a
  partially-initialized structure is caught rather than being treated as
  initialized because something in it was written; `MEMF_CLEAR`
  allocations never report.

  Getting the false-positive rate usable was the bulk of the work, and
  it turned on two latent bugs that were harmless only because uninit
  reporting was off: a below-stack-pointer write forgiven by the grace
  band returned without healing the byte, so the value a `JSR` had just
  pushed read back as never-written; and stack growth blanket-marked the
  newly-exposed range uninitialized, clobbering the bytes the very
  instruction that moved the stack pointer had just written (a push
  writes as it decrements). Together those took real pLhA listing a
  102-file archive from **109,204** reports to **zero**, and every
  fixture to zero.

  Violation reports now also group by PC: a site with many violations
  collapses to one line with a count and address range, while a site
  with few prints each violation in full — so a corrupted return
  address never loses its expected/actual pair, which is its entire
  diagnostic value. Real PhxAss goes from a wall of 574 lines to 6
  legible sites, one of which accounts for 568 of them.

## 0.6

- **Added `--sanitize`, a valgrind/ASan-style memory sanitizer**
  (issue #65). `m68k-amigaos-gcc` has no `-fsanitize=address`, and
  MMU-based tools like MuForce are page-granular, so single-byte heap
  overruns and use-after-free went undetected. volamos can do better
  because it *is* the allocator and every guest access already funnels
  through one trait: a shadow byte per guest byte now backs poisoned
  redzones either side of every `AllocMem`/`AllocVec`/`AllocPooled`
  block (including the alignment padding), plus a free quarantine that
  keeps a freed address out of circulation so use-after-free can't hide
  behind an address nothing happened to reuse. Host-side library
  handlers write guest memory through the same checked path, so bad
  buffers passed to `dos.library` calls are caught with no
  per-function instrumentation. Violations are reported to stderr,
  deduplicated with hit counts, and never abort the guest -- a detector,
  not an enforcer. Two things worth knowing: `--sanitize` forces the
  JIT off, because its raw-pointer fast path bypasses the checks
  entirely (a sanitized JIT run would look clean no matter what the
  program did); and overflows *within* a single stack frame remain
  invisible, exactly as they are to valgrind, since catching those needs
  compiler instrumentation. New `fixtures/memtest` exercises all of it,
  and is the first fixture whose `.s` is assembled by the real PhxAss
  running under volamos itself.

- **Extended `--sanitize` to stack bugs** (issue #65, increment 2):
  accesses below the stack pointer, and return-address corruption via a
  shadow call stack that records what each `JSR`/`BSR` pushed and
  verifies it at the matching return — stack-smash detection valgrind
  itself doesn't offer. Getting this to zero false positives on real
  software was most of the work: a push writes below the stack pointer
  by definition, so a 64-byte grace band (sized to `MOVEM`'s worst case,
  the same window valgrind forgives) is needed or every subroutine call
  reports; volamos performs library-call returns itself rather than
  executing an `RTS`, so `dispatch` has to retire shadow frames
  explicitly or a stale frame sits exactly where the next push lands;
  and `StackSwap` abandons a whole stack, so both the stale poison and
  the pending call frames have to be cleared or the replacement stack's
  reused addresses produce bogus reports. Real PhxAss, real pLhA and the
  real SAS/C 6.58 compiler now all run clean, with `sc`'s object file
  byte-identical to an unsanitized run's. New `fixtures/stacktest`
  covers both detectors plus three false-positive guards.

## 0.5

- **Fixed the guest command-line buffer's missing trailing space**
  (issue #63): whenever a launched program has at least one argument,
  real AmigaOS's own command-line buffer carries a trailing space
  before the final `'\n'` (`"foo bar baz \n"`, not `"foo bar
  baz\n"`) -- confirmed directly against real Kickstart 2.0/3.0/3.1
  hardware via a new local, real-Kickstart comparison harness
  (`tools/compare_kickstart_versions.py`, using Copperline's
  `copperhf.device`). Kickstart 3.2 alone doesn't add it -- a real,
  intentionally-untouched AmigaOS version difference, not a bug (this
  project targets 3.1 first). Also fixed a real bug found along the
  way in `fixtures/echoargs.s`/`libcall.s`: `A0` is a scratch register
  across any library call (real Kickstart's `OpenLibrary` clobbers it;
  volamos's own doesn't), so reading the command-line pointer back from
  `A0` *after* an `OpenLibrary` call is real-hardware-unsafe even
  though it happened to work under volamos.
- **Implemented `mathieeesingbas.library`/`mathieeesingtrans.library`**:
  the single-precision IEEE math libraries, previously only a fake
  `OpenLibrary` stand-in with no real function support. Mirrors
  `mathieeedoubbas.library`/`mathieeedoubtrans.library` function-for-
  function on plain `f32` instead of `f64`. Fixed a real bug found via
  amitools' own `math_single_trans` ground truth along the way:
  `IEEESPPow`'s result is `y` raised to the `x` power (`IEEESPPow(3.0,
  4.0)` -> `64.0` = `4**3`), not `x` raised to `y` as a naive reading
  of its `.conf`-derived argument names would suggest -- tracing this
  down also revealed `mathieeedoubtrans.library`'s existing
  `IEEEDPPow` already had the equivalent (correct) behavior, just a
  misleading doc comment, now corrected.

## 0.4

- **Fixed `mathffp.library`/`mathtrans.library`'s FFP encoding**
  (issue #53): the sign bit and exponent field were in swapped bit
  positions (an old bug hidden by a unit test that re-derived the same
  wrong layout from this module's own -- also wrong -- doc comment
  instead of checking against real hardware), and overflow/underflow/
  domain-error (`NaN`) results weren't saturating correctly. Found via
  a new local comparison harness against amitools' own test corpus
  (`tools/compare_amitools_suite.py`); took the affected tests'
  divergence from `vamos` from the large majority of their output
  lines down to a handful of residual, believed-benign ones (a single
  overflow-boundary edge case and ordinary cross-implementation
  transcendental-function rounding variance). Both since confirmed
  against real Kickstart 3.1 hardware: the overflow-boundary case
  (`SPMul` saturating exactly at FFP's maximum exponent field) was
  correct as fixed, and two more real bugs turned up in the same pass
  -- `RawDoFmt`/`VPrintf`'s `%x`/`%lx` printed lowercase hex where real
  hardware prints uppercase (issue #48), and `IEEEDPCeil()` returned
  `-0.0` for a ceil-to-zero result where real hardware (matching
  `vamos`) returns `+0.0` (issue #51, originally misdiagnosed as
  correct IEEE-754 behavior on volamos's side and `vamos`'s divergence
  -- backwards). Also confirmed that `mathieeedoubbas`/
  `mathieeedoubtrans`'s positive-signed `NaN` convention for
  domain-error results (`0/0`, out-of-domain `acos`/`asin`/`log`/etc.)
  matches real hardware and `vamos`'s negative-signed convention is
  `vamos`'s own divergence (issue #52), and canonicalized an internal
  inconsistency where Rust's own `f64::asin`/`acos` didn't agree with
  themselves on `NaN` sign for symmetric out-of-domain inputs.
- **Fixed `RawDoFmt`'s `%b` (BSTR) format** (issue #45): the data-list
  entry for `%b` is a `BPTR`, not a raw byte address, so it needs the
  same `<< 2` conversion `dos.library`'s own `BPTR`-taking calls
  already apply -- confirmed against real Kickstart 3.1 hardware and
  amitools' own `exec_rawdofmt` test (`BStr: 'Hoi!'`, previously
  garbled).
- **Fixed `Seek()` not rejecting an out-of-range target position**
  (issue #47): a host file's own `seek()` happily allows seeking
  arbitrarily far past end-of-file (standard POSIX behavior), but real
  `Seek()`'s own NDK autodoc says "you cannot Seek() beyond the end of
  a file." The target position is now computed and validated against
  the file's actual length (and against a negative result) before
  touching the host file at all, matching `-1`/`ERROR_SEEK_ERROR`, the
  modern (post-V39) contract -- not the old, documented-as-fixed
  pre-V39 behavior of returning the current position instead, which
  amitools' own `dos_seek` test still (incorrectly, for a V40 target)
  expects since it's a literal `vamos`-captured assertion, not real
  hardware.
- **Implemented `dos.library/FindArg`** (issue #55): finds the
  zero-based slot index a keyword names in a `ReadArgs`-style template
  (or `-1`), reusing the same template parser and `NAME=ABBREV` alias
  handling `ReadArgs` itself already had. Previously an unhandled
  library call.
- **Fixed `AnchorPath`'s `ap_Buf` qualification** (issue #46): confirmed
  via real Kickstart 3.1 hardware (through a genuine in-memory FFS/OFS
  volume synthesized from a host directory, not just a convenience
  boot mount) that `ap_Buf` tracks whatever device/path qualification
  the caller's own `MatchFirst`/`MatchNext` pattern text had -- a
  device-qualified pattern (`"sys:"`) reports device-qualified entries
  (`"sys:c"`); a bare, current-directory-relative pattern with no
  prefix at all reports entries with no qualification either, matching
  `fib_FileName` exactly. volamos previously always stripped `ap_Buf`
  down to a bare relative name regardless (issue #14's own fix, which
  turned out to be treating a symptom rather than the actual
  mechanism -- see #46's closing comment for the full story).
- **Fixed `AnchorPath`'s volume-root `fib_FileName`** (issue #58): a
  `MatchFirst`/`MatchNext` report for a bare volume root now has a
  blank `fib_FileName`, matching real Kickstart 3.1 hardware -- a
  distinct convention from plain `Lock()`/`Examine()` on the same
  volume root, which correctly keeps reporting the volume name.
- **Built-in standard-volume defaults** (issue #43): `SYS:`, `RAM:`,
  and the standard `C:`/`S:`/`LIBS:`/`DEVS:`/`ENVARC:`/`T:`/`ENV:`
  assigns onto them now resolve out of the box, with zero `-V`/`-a`
  configuration needed — backed by empty host directories created only
  on first actual use (`SYS:` persists across runs under
  `--volumes-dir`/`VOLUMES_DIR`, default `~/.volamos.d/volumes`;
  `RAM:`/`T:`/`ENV:` are a fresh, unique-per-process temp directory,
  removed automatically once the run ends — never shared between, or
  surviving past, a single `volamos` invocation). An explicit `-V`/`-a`
  for the same name always overrides the matching default, so
  `-V SYS:~/amiga/wb31` brings that volume's own real `C:`/`Libs:`/etc.
  along with it rather than the synthetic skeleton reappearing
  underneath it. `--no-defaults`/`DEFAULTS=false` restores the
  original "nothing configured means no filesystem at all" behavior.
  Only these specific real-AmigaOS names are covered — unlike `vamos`'s
  broader auto-assign machinery, a genuinely unknown/typo'd volume name
  still fails loudly with an `IoErr()`. See
  [Volumes and Assigns](Volumes-and-Assigns.md#standard-defaults).
- **Program-directory config file** (issue #16): a `.volamos` next to
  the launched binary (in `<program>`'s own containing directory) is
  now consulted between `./.volamos` and `~/.volamos`, so a toolchain
  installation can carry its own volume/CPU settings and be invoked
  from anywhere. **Behavior change**: relative `VOLUME`/`AUTO_ASSIGN`
  paths in *any* config file now resolve against that file's own
  directory instead of volamos's process working directory — an
  existing `~/.volamos` or `./.volamos` using relative paths resolves
  differently if its directory isn't where you invoke volamos from
  (CLI-supplied relative paths are unchanged). See
  [Configuration](Configuration.md).
- **Parent-step (`a//b`) fidelity**: a parent step that climbs above
  the volume root now fails like a missing object instead of being
  clamped at the root — the root has no parent, matching real FFS
  behavior as verified in
  [amitools PR #7](https://github.com/AmigaPorts/amitools/pull/7)'s
  writeup (vamos made the same change there). Lock names reported back
  to the guest (`NameFromLock()`) now also carry the volume/assign
  name in its *configured* spelling (`Lock("sys:foo")` names itself
  `SYS:foo`), completing the canonical-path treatment their components
  already got (parent steps collapsed, on-disk case).
- **`ExAll`/`ExAllEnd`**: the batched directory scanner libnix's
  `readdir()` (and so most gcc-built programs that scan a directory)
  is built on, including continuation across calls via `eac_LastKey`,
  `eac_MatchString` pattern filtering, all `ED_NAME`..`ED_OWNER`
  entry levels, and `AllocDosObject`/`FreeDosObject` support for
  `DOS_EXALLCONTROL`. Before this, `ExAll` was an unhandled call, so
  every directory looked empty to `readdir()`-based programs. Mirrors
  [amitools PR #8](https://github.com/AmigaPorts/amitools/pull/8),
  which added the same to vamos.

## 0.3

- **Interpreter and release-build performance**: `FlatMemory`'s
  multi-byte reads/writes now do a single bounds check plus a native
  big-endian load/store instead of decomposing into repeated
  byte-level calls, and the non-`--jit` execution path now runs
  through the `m68k` crate's `run_batch` (batch size 1) instead of
  looping its plain `step`, picking up `run_batch`'s non-cycle-accurate
  bus mode and raw-pointer fast-memory access — same per-instruction
  granularity, no observable behavior change. Release builds also gain
  `lto = true`/`codegen-units = 1`. On a real CoreMark 1.0 run, this
  took the interpreter from 105.9 to 198.2 iterations/sec (~1.9x) and
  `--jit` from 445.1 to 537.1 (~1.2x) — see the [CLI Reference](CLI-Reference.md#-jit-no-jit)'s
  `--jit` note for the full comparison table, including `vamos`'s
  270.6 on the same binary.

## Unreleased (0.1, in development)

- **Core runtime**: CPU + A-line trap dispatch plumbing over the
  [`m68k`](https://crates.io/crates/m68k) crate, real guest heap and
  stack regions (with overflow detection), a configurable total guest
  address space (`--ram`, default 16 MiB) with a clean upfront error
  if `--stack` doesn't leave it room, a host-backed volume/assign
  filesystem (`-V`/`-a`/`--auto-assign`, multi-assign search order,
  real Amiga path semantics including `/`-as-parent-dir), and
  [config files](Configuration.md) (`~/.volamos`/`.volamos`) supplying
  default flag values for repeated-use projects.
- **`dos.library`**: file I/O, locks and directory traversal, pattern
  matching (`ParsePattern`/`MatchFirst`/`MatchNext`), `ReadArgs`/
  `FreeArgs`, a real `ENV:` volume for environment variables, `LoadSeg`/
  `UnLoadSeg`/`RunCommand`, and `System()`/`Execute()` for nested guest
  programs.
- **`exec.library`**: memory allocation (flat `AllocMem`/`AllocVec`/
  memory pools, and a real coalescing `MemHeader`/`MemChunk` free list
  for `Allocate`/`Deallocate`), guest-visible lists/nodes/message
  ports, task/signal basics with host `SIGINT`/`SIGTERM` delivery, the
  full `SignalSemaphore` API, and CPU-detection plumbing (`AttnFlags`/
  `CacheControl`/`Supervisor`) — `--cpu`/`--fpu` select the emulated
  model.
- **`utility.library`/`locale.library`**: tag lists, case-insensitive
  compare/conversion (classic Amiga charset), Amiga date conversions.
- **`intuition.library`**: a thin headless stub (`DisplayAlert`/
  `AutoRequest`/`EasyRequestArgs`/`CurrentTime`), matching `vamos`'s own
  scope for this library.
- **Math libraries**: `mathffp`, `mathtrans`, `mathieeedoubbas`,
  `mathieeedoubtrans` — real arithmetic, including a faithfully
  reproduced historical `SPSub`/`SPDiv` argument-order quirk.
- **Empirical hardening**: extensive testing against a real Workbench
  3.1.4 `C:` command corpus and real third-party binaries (the PhxAss
  assembler, a real backup-tool project), plus a full audit against
  `vamos`'s own library/device coverage to close the gaps it flagged.

## What's not done yet

- A formal three-oracle parity pass (volamos vs. `vamos` vs. real
  Kickstart, on a shared corpus).
- A tagged release / packaged binaries for direct download.
- `exec.library`'s `MakeLibrary`/`SetFunction` (would need a real
  architectural extension — see
  [Supported Libraries](Supported-Libraries.md)).
