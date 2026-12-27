/* Build against Lua 5.4/5.5; --dump writes allocator-owned regions for portable decoder tests.
 * Without arguments, stay alive for a real Linux ptrace capture.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "lua.h"
#include "lauxlib.h"
#include "lualib.h"
#if LUA_VERSION_NUM == 505
#include "lstate.h"
#include "lfunc.h"
#include "lstring.h"
#include "ltable.h"
#endif

typedef struct { void *pointer; size_t size; } Block;
static Block blocks[100000];
static size_t count;
static void *tracking_alloc(void *ud, void *p, size_t old, size_t size) {
    size_t i;
    (void)ud; (void)old;
    for (i = 0; i < count && blocks[i].pointer != p; ++i) {}
    if (size == 0) {
        free(p);
        if (i < count) blocks[i] = blocks[--count];
        return NULL;
    }
    void *next = realloc(p, size);
    if (!next) return NULL;
    if (i == count) {
        if (count == 100000) abort();
        ++count;
    }
    blocks[i] = (Block){ next, size };
    return next;
}
static void word(FILE *f, uint64_t value) {
    if (fwrite(&value, sizeof(value), 1, f) != 1) abort();
}

#if LUA_VERSION_NUM == 505
/* package.path and package.cpath may point directly into the executable.
 * Export fixed strings separately from Lua-owned allocator blocks. */
static Block literals[1024];
static size_t literal_count;
static void remember_literal(TString *ts) {
    if (ts->shrlen != LSTRFIX) return;
    for (size_t i = 0; i < literal_count; ++i)
        if (literals[i].pointer == ts->contents) return;
    if (literal_count == 1024) abort();
    literals[literal_count++] = (Block){ts->contents, ts->u.lnglen + 1};
}

/* Compare with the VM's own GC accounting, independently of Rust offsets. */
static size_t object_size(GCObject *o) {
    switch (o->tt) {
    case LUA_VTABLE: return luaH_size(gco2t(o));
    case LUA_VTHREAD: return luaE_threadsize(gco2th(o));
    case LUA_VPROTO: return luaF_protosize(gco2p(o));
    case LUA_VLNGSTR: {
        TString *ts = gco2ts(o);
        return luaS_sizelngstr(ts->u.lnglen, ts->shrlen);
    }
    case LUA_VSHRSTR: return sizestrshr(gco2ts(o)->shrlen);
    case LUA_VLCL: return sizeLclosure(gco2lcl(o)->nupvalues);
    case LUA_VCCL: return sizeCclosure(gco2ccl(o)->nupvalues);
    case LUA_VUSERDATA: return sizeudata(gco2u(o)->nuvalue, gco2u(o)->len);
    case LUA_VUPVAL: return sizeof(UpVal);
    default: abort();
    }
}
#endif

int main(int argc, char **argv) {
#if LUA_VERSION_NUM == 505
    lua_State *L = lua_newstate(tracking_alloc, NULL, 12345);
#else
    lua_State *L = lua_newstate(tracking_alloc, NULL);
#endif
    if (!L) return 1;
    luaL_openlibs(L);
    lua_gc(L, LUA_GCSTOP);
    const char *script =
        "local a = {1, 'short', true, {}, 2.5}\n"
        "package.loaded['array.fixture'] = a\n"
        "local sessions = {}\n"
        "for i=1,200 do sessions['uid:'..i]={payload=string.rep('x',1000)..i} end\n"
        "local function flush() return sessions end\n"
        "package.loaded['player.cache']={sessions=sessions,flush=flush}\n"
        "package.loaded['alias']={sessions=sessions}\n"
        "sessions.self=sessions\n"
        "local weak=setmetatable({}, {__mode='v'})\n"
        "weak.lost={payload=string.rep('w',3000)}\n"
        "package.loaded['weak.fixture']=weak\n"
        "local eph=setmetatable({}, {__mode='k'})\n"
        "eph[{}]={secret='conditional'}\n"
        "package.loaded['ephemeron.fixture']=eph\n"
        "local co=coroutine.create(function() local captured={}; coroutine.yield(function() return captured end) end)\n"
        "coroutine.resume(co)\n"
        "package.loaded['coroutine.fixture']=co\n"
        "local dead=coroutine.create(function() end)\n"
        "local finalized=setmetatable({}, {__gc=function() end})\n"
        "package.loaded['finalized.fixture']=finalized\n";
    if (luaL_loadbuffer(L, script, strlen(script), "@heap_fixture.lua") || lua_pcall(L, 0, 0, 0)) {
        fprintf(stderr, "%s\n", lua_tostring(L, -1)); return 2;
    }
#if LUA_VERSION_NUM == 505
    /* Keep the bytes in the allocator dump while the string only owns its header. */
    char *external = tracking_alloc(NULL, NULL, 0, 201);
    if (!external) return 4;
    memset(external, 'Z', 200);
    external[200] = 0;
    static const char literal[] = "external literal not in Lua allocator memory, longer than the short-string limit";
    lua_pushexternalstring(L, literal, sizeof(literal)-1, NULL, NULL);
    lua_setfield(L, LUA_REGISTRYINDEX, "fixture.fixed");
    lua_pushexternalstring(L, external, 200, tracking_alloc, NULL);
    lua_setfield(L, LUA_REGISTRYINDEX, "fixture.managed");
#endif
    lua_newuserdatauv(L, 4096, 1);
    lua_getglobal(L, "package");
    lua_setiuservalue(L, -2, 1);
    lua_setfield(L, LUA_REGISTRYINDEX, "fixture.userdata");
    if (argc == 3 && strcmp(argv[1], "--dump") == 0) {
        FILE *f = fopen(argv[2], "wb");
        if (!f) return 3;
        word(f, (uintptr_t)L);
#if LUA_VERSION_NUM == 505
        global_State *g = G(L);
        GCObject *heads[] = {g->allgc, g->finobj, g->tobefnz, g->fixedgc};
        for (size_t i = 0; i < 4; ++i)
            for (GCObject *o = heads[i]; o; o = o->next)
                if (o->tt == LUA_VLNGSTR) remember_literal(gco2ts(o));
        word(f, count + literal_count);
#else
        word(f, count);
#endif
        for (size_t i = 0; i < count; ++i) {
            word(f, (uintptr_t)blocks[i].pointer);
            word(f, blocks[i].size);
            if (fwrite(blocks[i].pointer, blocks[i].size, 1, f) != 1) abort();
        }
#if LUA_VERSION_NUM == 505
        for (size_t i = 0; i < literal_count; ++i) {
            word(f, (uintptr_t)literals[i].pointer);
            word(f, literals[i].size);
            if (fwrite(literals[i].pointer, literals[i].size, 1, f) != 1) abort();
        }
        for (size_t i = 0; i < 4; ++i)
            for (GCObject *o = heads[i]; o; o = o->next) {
                word(f, (uintptr_t)o);
                word(f, object_size(o));
            }
#endif
        fclose(f);
        lua_close(L);
        return 0;
    }
    printf("READY lua_State=0x%llx\n", (unsigned long long)(uintptr_t)L);
    fflush(stdout);
    for (;;) sleep(1);
}
