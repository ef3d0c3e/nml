//! `nml app` in a child process: an app runs, and loads a native module.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// A temporary workspace, removed when dropped.
struct Workspace(PathBuf);

impl Drop for Workspace {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

impl Workspace {
	fn new(name: &str, files: &[(&str, &str)]) -> Self {
		let dir = std::env::temp_dir().join(format!("nml-cli-app-{name}-{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		for (path, content) in files {
			let path = dir.join(path);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}
		Self(dir)
	}

	/// Runs `nml` with `args` in the workspace: whether it succeeded, and its stderr.
	fn run(&self, args: &[&str]) -> (bool, String) {
		let output = Command::new(env!("CARGO_BIN_EXE_nml"))
			.args(args)
			.current_dir(&self.0)
			.output()
			.unwrap();
		(
			output.status.success(),
			String::from_utf8(output.stderr).unwrap(),
		)
	}
}

#[test]
fn runs_an_app_until_it_quits() {
	let workspace = Workspace::new(
		"quits",
		&[
			("nml.toml", "[apps]\ndemo = \"demo.lua\"\n"),
			(
				"demo.lua",
				"print('hi')\napp.spawn(function() app.sleep(5); app.notify('done', 'warn'); app.quit() end)\n",
			),
		],
	);
	assert_eq!(
		workspace.run(&["app", "demo"]),
		(true, "log: hi\nwarning: done\n".into())
	);
	let (ok, stderr) = workspace.run(&["app", "other"]);
	assert!(!ok);
	assert_eq!(stderr, "error: no app \"other\": `[apps]` declares demo\n");
}

/// A native module in C, with Lua's functions declared by hand: no headers needed.
const MODULE: &str = r#"
typedef struct lua_State lua_State;
typedef long long lua_Integer;
typedef int (*lua_CFunction)(lua_State *L);
extern lua_Integer luaL_checkinteger(lua_State *L, int arg);
extern void lua_pushinteger(lua_State *L, lua_Integer n);
extern void lua_pushcclosure(lua_State *L, lua_CFunction fn, int n);

static int twice(lua_State *L) {
	lua_pushinteger(L, 2 * luaL_checkinteger(L, 1));
	return 1;
}

int luaopen_twice(lua_State *L) {
	lua_pushcclosure(L, twice, 0);
	return 1;
}
"#;

#[test]
fn apps_load_native_modules() {
	if cfg!(not(target_os = "linux")) || Command::new("cc").arg("--version").output().is_err() {
		eprintln!("skipped: needs Linux and a C compiler");
		return;
	}
	let workspace = Workspace::new(
		"native",
		&[
			("nml.toml", "[apps]\nnative = \"app/init.lua\"\n"),
			("app/twice.c", MODULE),
			(
				"app/init.lua",
				"local twice = require('twice')\napp.notify('twice 21 is ' .. twice(21))\napp.quit()\n",
			),
		],
	);
	let app = workspace.0.join("app");
	let status = Command::new("cc")
		.args(["-shared", "-fPIC", "-o", "twice.so", "twice.c"])
		.current_dir(&app)
		.status()
		.unwrap();
	assert!(status.success());
	assert_eq!(
		workspace.run(&["app", "native"]),
		(true, "twice 21 is 42\n".into())
	);
}
