/* Verify the stock and skynet 5.5 heap offsets against their own headers. */
#include <stddef.h>
#include "lstate.h"
#include "lfunc.h"
#include "lgc.h"
#include "ltable.h"
#include "lstring.h"
#define OFF(T, f, n) _Static_assert(offsetof(T, f) == (n), #T "." #f)
#define SIZE(T, n) _Static_assert(sizeof(T) == (n), #T)
_Static_assert(LUA_VERSION_NUM == 505, "expected Lua 5.5");
OFF(global_State, l_registry, 64);
OFF(global_State, gcstate, 107);
OFF(global_State, allgc, 112);
OFF(global_State, finobj, 128);
OFF(global_State, tobefnz, 176);
OFF(global_State, fixedgc, 184);
OFF(global_State, memerrmsg, 264);
OFF(global_State, tmname, 272);
OFF(global_State, mt, 472);
OFF(global_State, mainth.l, 1416);
_Static_assert(TM_N == 25 && LUA_NUMTYPES == 9, "runtime roots");
SIZE(lua_State, 208);
SIZE(LX, 216);
SIZE(CallInfo, 64);
SIZE(StackValue, 16);
_Static_assert(EXTRA_STACK == 5, "thread stack overhead");
OFF(lua_State, top, 16);
OFF(lua_State, l_G, 24);
OFF(lua_State, stack_last, 40);
OFF(lua_State, stack, 48);
OFF(lua_State, openupval, 56);
OFF(lua_State, nci, 184);
_Static_assert(sizeof(((lua_State *)0)->nci) == 4, "CallInfo count");
SIZE(Table, 48);
OFF(Table, flags, 10);
OFF(Table, lsizenode, 11);
OFF(Table, asize, 12);
OFF(Table, array, 16);
OFF(Table, node, 24);
OFF(Table, metatable, 32);
SIZE(Node, 24);
OFF(Node, u.key_tt, 9);
OFF(Node, u.key_val, 16);
SIZE(Value, 8);
SIZE(unsigned, 4);
_Static_assert(BITDUMMY == 64, "dummy hash");
OFF(TString, shrlen, 11);
_Static_assert(LSTRREG == -1 && LSTRFIX == -2 && LSTRMEM == -3, "long string types");
#ifdef TRACEMOON_SKYNET_LUA
_Static_assert(G_SHARED == 7 && AGEBITS == 7, "shared object age");
OFF(TString, u.lnglen, 24);
OFF(TString, contents, 32);
OFF(TString, falloc, 40);
SIZE(TString, 56);
#else
OFF(TString, u.lnglen, 16);
OFF(TString, contents, 24);
OFF(TString, falloc, 32);
SIZE(TString, 48);
#endif
SIZE(UpVal, 40);
OFF(UpVal, v, 16);
OFF(UpVal, u.value, 24);
OFF(LClosure, upvals, 32);
OFF(CClosure, upvalue, 32);
OFF(Udata, nuvalue, 10);
OFF(Udata, len, 16);
OFF(Udata, metatable, 24);
#if LUA_VERSION_RELEASE_N == 1 && !(defined(__APPLE__) && defined(__aarch64__))
OFF(Udata, uv, 48);
#else
OFF(Udata, uv, 40);
#endif
_Static_assert(udatamemoffset(0) == 32, "userdata0");
SIZE(UValue, 16);
_Static_assert(LUA_VUPVAL == 9 && LUA_VPROTO == 10, "internal tags");
SIZE(Proto, 128);
OFF(Proto, flag, 11);
_Static_assert(PF_FIXED == 4, "fixed bytecode");
OFF(Proto, sizeupvalues, 16);
OFF(Proto, sizek, 20);
OFF(Proto, sizecode, 24);
OFF(Proto, sizelineinfo, 28);
OFF(Proto, sizep, 32);
OFF(Proto, sizelocvars, 36);
OFF(Proto, sizeabslineinfo, 40);
OFF(Proto, linedefined, 44);
OFF(Proto, k, 56);
OFF(Proto, code, 64);
OFF(Proto, p, 72);
OFF(Proto, upvalues, 80);
OFF(Proto, lineinfo, 88);
OFF(Proto, abslineinfo, 96);
OFF(Proto, locvars, 104);
OFF(Proto, source, 112);
SIZE(Upvaldesc, 16);
SIZE(LocVar, 16);
SIZE(AbsLineInfo, 8);
