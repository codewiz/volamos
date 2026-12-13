/*
 * Geiger, what differs between m68k-amigaos toolchains.
 *
 * sniprintf()/vsniprintf() are the integer-only printf family: they keep the
 * floating-point formatter out of a program that never prints a float.  Newer
 * libnix has them; where the build did not find them (see the Makefile's
 * probe), the full snprintf()/vsnprintf() do the same job a little larger.
 *
 * SPDX-License-Identifier: MIT
 */

#ifndef GEIGER_COMPAT_H
#define GEIGER_COMPAT_H

#include <stdio.h>
#include <stdarg.h>

#ifndef GEIGER_HAVE_SNIPRINTF
#  define sniprintf  snprintf
#  define vsniprintf vsnprintf
#endif

#endif
