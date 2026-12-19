// CfxLua (onelua.c, C++) with its public API under C linkage, for callers that are not C++ (Rust).
#include <stdarg.h>
#include <stddef.h>
#include <stdio.h>
#include <limits.h>
#include <float.h>
#include <stdint.h>
#include <assert.h>
#include <math.h>
// As onelua.c sets luaconf.h up (it reads it only once).
#define LUA_CORE
#define LUA_LIB
#define ltable_c
#define lvm_c
extern "C" {
#include "lua.h"
#include "lauxlib.h"
#include "lualib.h"
#include "lgrit_lib.h"  // lua_isvector, lua_tovector, lua_pushvector
}
#include "onelua.c"
