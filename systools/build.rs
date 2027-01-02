// A dynamic program of the system set (DL8): `libos.so` is its interpreter and its one library (`LIBOS_SO` names the built one, which
// `scripts/build_dynamic.py` gives), linked as `daemons/build.rs` links the daemons.
include!("../daemons/build.rs");
