/* `hello`, a C module for Lua (DL7): `require "hello"` loads it with `dlopen`, and the Lua it calls is the interpreter's own. */
#include "lauxlib.h"
#include "lua.h"

static int greet(lua_State *L) {
    lua_pushfstring(L, "hello, %s, from a C module", luaL_checkstring(L, 1));
    return 1;
}

int luaopen_hello(lua_State *L) {
    lua_newtable(L);
    lua_pushcfunction(L, greet);
    lua_setfield(L, -2, "greet");
    return 1;
}
