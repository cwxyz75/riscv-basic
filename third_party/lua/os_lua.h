/* Build settings for Lua on this OS (S7d), force-included (`-include`) by both the cross build
 * and the host oracle, so the two compile the same configuration. The upstream sources under
 * third_party/lua/src are unmodified. This is a plain ISO C build: no POSIX (so no `popen`,
 * `isatty`, `mkstemp`, `dlopen`, `readline`) and the default `double` / 64-bit integer types. */
#undef LUA_USE_POSIX
#undef LUA_USE_LINUX
#undef LUA_USE_MACOSX
/* (DL7: the dynamically linked build has `dlopen`, and with it C modules) */
#ifdef OS_LUA_DYNAMIC
#define LUA_USE_DLOPEN
#else
#undef LUA_USE_DLOPEN
#endif
#undef LUA_USE_READLINE
