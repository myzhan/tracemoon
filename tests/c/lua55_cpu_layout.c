/* Stock v5.5.0. Skynet has a different TString layout. */
#include <stddef.h>
#include "lstate.h"

#define OFF(T, f, n) _Static_assert(offsetof(T, f) == (n), #T "." #f)
_Static_assert(LUA_VERSION_NUM == 505, "Lua 5.5 headers required");
_Static_assert(sizeof(lua_State) == 208, "lua_State size");
OFF(lua_State, status, 11);
OFF(lua_State, ci, 32);
OFF(lua_State, stack, 48);
OFF(lua_State, base_ci, 96);
OFF(CallInfo, previous, 16);
OFF(CallInfo, u.l.savedpc, 32);
OFF(CallInfo, callstatus, 60);
OFF(Proto, source, 112);
OFF(Proto, linedefined, 44);
OFF(Proto, lastlinedefined, 48);
OFF(Proto, lineinfo, 88);
OFF(Proto, abslineinfo, 96);
OFF(TString, shrlen, 11);
OFF(TString, u.lnglen, 16);
OFF(TString, contents, 24);
