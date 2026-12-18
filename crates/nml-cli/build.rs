//! Exports Lua's C API from the `nml` binary: apps load native modules, which find Lua's
//! functions in the process that loads them. Lua is linked into `nml`, so without this,
//! loading one fails with undefined symbols such as `lua_pushinteger`.

fn main() {
	let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
	match os.as_str() {
		"linux" | "android" | "freebsd" | "netbsd" | "openbsd" | "dragonfly" => {
			for pattern in ["lua_*", "luaL_*", "luaopen_*"] {
				println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol={pattern}");
			}
		}
		// The linker of macOS has no patterns: everything is exported.
		"macos" | "ios" => println!("cargo:rustc-link-arg-bins=-Wl,-export_dynamic"),
		// On Windows, native modules link to a Lua DLL, which `nml` does not have.
		_ => {}
	}
}
