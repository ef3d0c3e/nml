//! Apps: trusted Lua programs the language server runs, each in its own Lua state and
//! thread, for as long as the server runs.
//!
//! Pages' Lua is sandboxed and runs once per build. An app's Lua is the opposite: it has the
//! whole standard library (files, programs, `require` of Lua and native modules), keeps its
//! state, and runs timers and tasks. Only the apps a workspace declares in `[apps]` run.
//!
//! An app is a Lua file. It gets an `app` table:
//! - `app.name`, `app.dir`: its name, and the directory of its file;
//! - `app.timer(ms, fn)`, `app.every(ms, fn)`: call a function once, or every `ms`; both
//!   answer a timer with a `stop` method;
//! - `app.spawn(fn, ...)`: runs a function as a task, which can `app.sleep(ms)`;
//! - `app.notify(text, level?)`: a message for the user (`"error"`, `"warn"`, `"info"`);
//! - `app.log(text)`, and `print`: the server's log;
//! - `app.pages()`, `app.page(path)`: the workspace's pages, as its last build left them;
//! - `app.on_workspace(fn)`: calls `fn` when they change, and once they are first known;
//! - `app.el.<kind>(spec)`, `app.element(kind, spec)`, `app.parse(text)`: elements, as
//!   `nml.element` and `nml.parse` build them;
//! - `app.view(name, fn)`: a view, a document `fn(args)` builds from those, whenever an
//!   editor shows it; `app.refresh(name)` tells the editors showing it to ask again;
//! - `app.action{ name, run, keys?, view?, when?, desc? }`: a function the editor runs on
//!   the element under its cursor, with `ctx = { view, args, data }`;
//! - `app.open(view, args?)`: opens a view in the editor;
//! - `app.form(name, spec)`, `app.field(form, name, options?)`, `app.values(form)`,
//!   `app.set_values(form, values)`: forms, whose fields the editor edits in views;
//! - `app.quit()`: stops the app;
//! - `app.on_stop`: a function the app sets, called when it stops or is reloaded.
//!
//! The app is loaded again when one of its Lua files changes.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use crossbeam_channel::Receiver;
use crossbeam_channel::RecvTimeoutError;
use crossbeam_channel::Sender;
use mlua::FromLua;
use mlua::Function;
use mlua::Lua;
use mlua::LuaOptions;
use mlua::StdLib;
use mlua::Table;
use mlua::UserData;
use mlua::UserDataMethods;
use nml_lua::Nodes;
use nml_lua::PageInfo;

/// How often an app's files are checked for changes.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// The Lua run before an app's file: the parts of `app` written in Lua.
const PRELUDE: &str = include_str!("prelude.lua");

/// How important a message of an app is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
	Error,
	Warning,
	Info,
	/// For the log only.
	Log,
}

/// What an app tells the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
	/// A message, from `app.notify`, `app.log` or `print`, or an error of the app.
	Message {
		app: String,
		level: Level,
		text: String,
	},
	/// The app was loaded again, after its files changed.
	Reloaded { app: String },
	/// The app stopped, on `app.quit()` or when it was asked to.
	Stopped { app: String },
	/// A view changed, with `app.refresh`: editors showing it ask for it again.
	ViewChanged { app: String, view: String },
	/// The app asks the editor to open one of its views, with `app.open`.
	Open {
		app: String,
		view: String,
		args: BTreeMap<String, String>,
	},
}

/// An action of an app, as `app.action` declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionInfo {
	pub name: String,
	/// The keys that run it, in the editor's notation: `r`, `<C-r>`, `dd`.
	pub keys: Vec<String>,
	/// The views it applies to; all the app's if empty.
	pub views: Vec<String>,
	/// A name the data under the cursor must have for it to apply: `uid`.
	pub when: Option<String>,
	pub description: Option<String>,
}

impl ActionInfo {
	/// Whether it applies in a view, on an element with this data.
	pub fn applies(&self, view: &str, data: Option<&BTreeMap<String, String>>) -> bool {
		let in_view = self.views.is_empty() || self.views.iter().any(|v| v == view);
		let here = match &self.when {
			None => true,
			Some(name) => data.is_some_and(|data| data.contains_key(name)),
		};
		in_view && here
	}
}

/// What the server asks an app.
enum Command {
	Stop,
	/// The workspace's pages, after a build.
	Workspace(Arc<Vec<PageInfo>>),
	/// Runs an action, in a view, on an element with data.
	Action {
		name: String,
		view: String,
		args: BTreeMap<String, String>,
		data: BTreeMap<String, String>,
		reply: Sender<Result<(), String>>,
	},
	/// Calls a function of the prelude, `app._<name>`, for forms: it answers nothing, a
	/// message, or a list of them.
	Call {
		function: &'static str,
		args: Vec<String>,
		reply: Sender<Result<Vec<String>, String>>,
	},
	/// Builds a view with arguments.
	Render {
		view: String,
		args: BTreeMap<String, String>,
		reply: Sender<Result<Nodes, String>>,
	},
}

/// How long the server waits for a view: an app busy longer does not block it.
pub const RENDER_TIMEOUT: Duration = Duration::from_secs(5);

/// A running app. Dropping it stops the app, and waits for its thread.
pub struct App {
	name: String,
	/// The views the app registered, as its last load left them.
	views: Arc<Mutex<Vec<String>>>,
	/// Its actions, likewise.
	actions: Arc<Mutex<Vec<ActionInfo>>>,
	commands: Sender<Command>,
	thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for App {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("App")
			.field("name", &self.name)
			.finish_non_exhaustive()
	}
}

impl App {
	/// Starts an app: `entry` is its Lua file, or a directory with an `init.lua`. Its
	/// messages and errors, loading it included, are sent to `events`.
	pub fn start(name: &str, entry: &Path, events: Sender<Event>) -> std::io::Result<Self> {
		let entry = if entry.is_dir() {
			entry.join("init.lua")
		} else {
			entry.to_path_buf()
		};
		let entry = entry.canonicalize()?;
		let (commands, receiver) = crossbeam_channel::unbounded();
		let dir = entry.parent().map_or_else(PathBuf::new, Path::to_path_buf);
		let host_name = name.to_string();
		let views = Arc::new(Mutex::new(Vec::new()));
		let host_views = views.clone();
		let actions = Arc::new(Mutex::new(Vec::new()));
		let host_actions = actions.clone();
		let thread = std::thread::Builder::new()
			.name(format!("nml-app-{name}"))
			.spawn(move || {
				let host = Host {
					name: host_name,
					dir,
					entry,
					events,
					commands: receiver,
					pages: Rc::default(),
					views: host_views,
					actions: host_actions,
				};
				host.run();
			})?;
		Ok(Self {
			name: name.to_string(),
			views,
			actions,
			commands,
			thread: Some(thread),
		})
	}

	pub fn name(&self) -> &str {
		&self.name
	}

	/// Tells the app the workspace's pages, which it shows as `app.pages()`; its
	/// `app.on_workspace` functions are called.
	pub fn workspace(&self, pages: Arc<Vec<PageInfo>>) {
		let _ = self.commands.send(Command::Workspace(pages));
	}

	/// The names of the app's views, sorted.
	pub fn views(&self) -> Vec<String> {
		self.views
			.lock()
			.map(|views| views.clone())
			.unwrap_or_default()
	}

	/// The app's actions, in the order it declared them.
	pub fn actions(&self) -> Vec<ActionInfo> {
		self.actions
			.lock()
			.map(|actions| actions.clone())
			.unwrap_or_default()
	}

	/// Runs an action: `view` and `args` are the view it runs in, `data` the data under the
	/// cursor. Waits for its function, not for the tasks it starts, up to [`RENDER_TIMEOUT`].
	pub fn run_action(
		&self,
		name: &str,
		view: &str,
		args: BTreeMap<String, String>,
		data: BTreeMap<String, String>,
	) -> Result<(), String> {
		let (reply, answer) = crossbeam_channel::bounded(1);
		let command = Command::Action {
			name: name.to_string(),
			view: view.to_string(),
			args,
			data,
			reply,
		};
		self.wait(command, answer)
	}

	/// The editor changed a field of a form: its `on_change` and `check` run. Answers the
	/// check's message, if the value is not right.
	pub fn set_field(&self, form: &str, name: &str, value: &str) -> Result<Option<String>, String> {
		let answer = self.call("_field", vec![form.into(), name.into(), value.into()])?;
		Ok(answer.into_iter().next())
	}

	/// The completions a field's `complete` answers for what is typed in it.
	pub fn complete_field(
		&self,
		form: &str,
		name: &str,
		prefix: &str,
	) -> Result<Vec<String>, String> {
		self.call("_complete", vec![form.into(), name.into(), prefix.into()])
	}

	/// Submits a form: its fields are checked, then its `on_submit` runs. Answers the
	/// message of the first field that is not right.
	pub fn submit(&self, form: &str) -> Result<Option<String>, String> {
		Ok(self.call("_submit", vec![form.into()])?.into_iter().next())
	}

	fn call(&self, function: &'static str, args: Vec<String>) -> Result<Vec<String>, String> {
		let (reply, answer) = crossbeam_channel::bounded(1);
		self.wait(
			Command::Call {
				function,
				args,
				reply,
			},
			answer,
		)
	}

	/// Sends a command, and waits for its answer up to [`RENDER_TIMEOUT`].
	fn wait<T>(&self, command: Command, answer: Receiver<Result<T, String>>) -> Result<T, String> {
		if self.commands.send(command).is_err() {
			return Err(format!("the app {} is not running", self.name));
		}
		match answer.recv_timeout(RENDER_TIMEOUT) {
			Ok(result) => result,
			Err(RecvTimeoutError::Timeout) => Err(format!(
				"the app {} did not answer within {} seconds",
				self.name,
				RENDER_TIMEOUT.as_secs()
			)),
			Err(RecvTimeoutError::Disconnected) => Err(format!("the app {} stopped", self.name)),
		}
	}

	/// Builds a view of the app: what `app.view`'s function answers for `args`. Waits for
	/// the app up to [`RENDER_TIMEOUT`].
	pub fn render(&self, view: &str, args: BTreeMap<String, String>) -> Result<Nodes, String> {
		let (reply, answer) = crossbeam_channel::bounded(1);
		let command = Command::Render {
			view: view.to_string(),
			args,
			reply,
		};
		self.wait(command, answer)
	}

	/// Stops the app: its `app.on_stop` runs, then its thread ends.
	pub fn stop(mut self) {
		self.stop_thread();
	}

	fn stop_thread(&mut self) {
		let _ = self.commands.send(Command::Stop);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

impl Drop for App {
	fn drop(&mut self) {
		self.stop_thread();
	}
}

/// The thread of an app.
struct Host {
	name: String,
	entry: PathBuf,
	dir: PathBuf,
	events: Sender<Event>,
	commands: Receiver<Command>,
	/// The workspace's pages, once the server told them: kept when the app is reloaded.
	pages: Rc<RefCell<Option<Arc<Vec<PageInfo>>>>>,
	/// The names of the views, for the server.
	views: Arc<Mutex<Vec<String>>>,
	/// The actions, for the server.
	actions: Arc<Mutex<Vec<ActionInfo>>>,
}

/// Why an app's loop ended.
enum End {
	/// Asked to stop, or the server is gone.
	Stop,
	/// `app.quit()`.
	Quit,
	/// Its files changed.
	Reload,
}

impl Host {
	fn run(self) {
		let mut files = self.files();
		loop {
			let end = match self.load() {
				Ok(state) => {
					let end = self.serve(&state, &mut files);
					state.stop(&self);
					end
				}
				Err(error) => {
					self.error(format!("cannot start: {error}"));
					self.wait_for_change(&mut files)
				}
			};
			match end {
				End::Reload => {
					let _ = self.events.send(Event::Reloaded {
						app: self.name.clone(),
					});
				}
				End::Stop | End::Quit => {
					let _ = self.events.send(Event::Stopped {
						app: self.name.clone(),
					});
					return;
				}
			}
		}
	}

	fn message(&self, level: Level, text: String) {
		let _ = self.events.send(Event::Message {
			app: self.name.clone(),
			level,
			text,
		});
	}

	fn error(&self, text: String) {
		self.message(Level::Error, text);
	}

	/// A new Lua state, with the app's file run in it.
	// The one unsafe call of the crate: see below.
	#[allow(unsafe_code)]
	fn load(&self) -> mlua::Result<State> {
		// SAFETY: apps are trusted, as the workspace's config declares them: they may load
		// native modules, which `Lua::new` forbids. Nothing else here differs from a safe
		// state, and the state stays on this thread.
		let lua = unsafe { Lua::unsafe_new_with(StdLib::ALL, LuaOptions::new()) };
		let timers = Rc::new(RefCell::new(Timers::default()));
		let quit = Rc::new(RefCell::new(false));
		let watchers = Rc::new(RefCell::new(Vec::new()));
		let views = Rc::new(RefCell::new(BTreeMap::new()));
		let actions = Rc::new(RefCell::new(BTreeMap::new()));
		let app = self.api(&lua, &timers, &quit)?;
		self.workspace_api(&lua, &app, &watchers)?;
		self.view_api(&lua, &app, &views)?;
		self.action_api(&lua, &app, &actions)?;
		lua.globals().raw_set("app", app.clone())?;
		lua.load(PRELUDE)
			.set_name("=nml-app prelude")
			.call::<()>(app)?;

		let package: Table = lua.globals().get("package")?;
		let dir = self.dir.display().to_string();
		let path: String = package.get("path")?;
		package.set("path", format!("{dir}/?.lua;{dir}/?/init.lua;{path}"))?;
		let cpath: String = package.get("cpath")?;
		let extension = std::env::consts::DLL_EXTENSION;
		package.set("cpath", format!("{dir}/?.{extension};{cpath}"))?;

		let code = std::fs::read(&self.entry)?;
		let state = State {
			lua,
			timers,
			quit,
			watchers,
			views,
			actions,
		};
		state
			.lua
			.load(code)
			.set_name(format!("@{}", self.entry.display()))
			.exec()?;
		Ok(state)
	}

	/// The `app` table, without its Lua part.
	fn api(
		&self,
		lua: &Lua,
		timers: &Rc<RefCell<Timers>>,
		quit: &Rc<RefCell<bool>>,
	) -> mlua::Result<Table> {
		let app = lua.create_table()?;
		app.set("name", self.name.as_str())?;
		app.set("dir", self.dir.display().to_string())?;

		for (name, every) in [("timer", false), ("every", true)] {
			let timers = timers.clone();
			let function = lua.create_function(move |_, (ms, function): (f64, Function)| {
				if !(ms >= 0.0 && ms.is_finite()) {
					return Err(mlua::Error::runtime(
						"a timer's delay is a number of milliseconds",
					));
				}
				let delay = Duration::from_secs_f64(ms / 1000.0);
				let id = timers
					.borrow_mut()
					.add(delay, every.then_some(delay), function);
				Ok(Timer {
					id,
					timers: timers.clone(),
				})
			})?;
			app.set(name, function)?;
		}

		let events = self.events.clone();
		let name = self.name.clone();
		app.set(
			"notify",
			lua.create_function(move |_, (text, level): (String, Option<String>)| {
				let level = match level.as_deref() {
					None | Some("info") => Level::Info,
					Some("warn" | "warning") => Level::Warning,
					Some("error") => Level::Error,
					Some(other) => {
						return Err(mlua::Error::runtime(format!(
							"unknown level {other:?}: error, warn or info"
						)));
					}
				};
				let _ = events.send(Event::Message {
					app: name.clone(),
					level,
					text,
				});
				Ok(())
			})?,
		)?;
		let events = self.events.clone();
		let name = self.name.clone();
		app.set(
			"log",
			lua.create_function(move |_, text: String| {
				let _ = events.send(Event::Message {
					app: name.clone(),
					level: Level::Log,
					text,
				});
				Ok(())
			})?,
		)?;
		let quit = quit.clone();
		app.set(
			"quit",
			lua.create_function(move |_, ()| {
				*quit.borrow_mut() = true;
				Ok(())
			})?,
		)?;
		Ok(app)
	}

	/// `app.element`, `app.parse`, `app.view` and `app.refresh`; `app.el` is in the prelude.
	fn view_api(
		&self,
		lua: &Lua,
		app: &Table,
		views: &Rc<RefCell<BTreeMap<String, Function>>>,
	) -> mlua::Result<()> {
		nml_lua::register_builder(lua, app)?;
		let registered = views.clone();
		let names = self.views.clone();
		app.set(
			"view",
			lua.create_function(move |_, (name, function): (String, Function)| {
				let mut views = registered.borrow_mut();
				views.insert(name, function);
				if let Ok(mut names) = names.lock() {
					*names = views.keys().cloned().collect();
				}
				Ok(())
			})?,
		)?;
		let events = self.events.clone();
		let app_name = self.name.clone();
		let registered = views.clone();
		app.set(
			"refresh",
			lua.create_function(move |_, name: String| {
				if !registered.borrow().contains_key(&name) {
					return Err(mlua::Error::runtime(format!(
						"no view {name:?}: app.view registers one"
					)));
				}
				let _ = events.send(Event::ViewChanged {
					app: app_name.clone(),
					view: name,
				});
				Ok(())
			})?,
		)?;
		// A new load registers its views again.
		if let Ok(mut names) = self.views.lock() {
			names.clear();
		}
		Ok(())
	}

	/// `app.action` and `app.open`.
	fn action_api(
		&self,
		lua: &Lua,
		app: &Table,
		actions: &Rc<RefCell<BTreeMap<String, Function>>>,
	) -> mlua::Result<()> {
		let registered = actions.clone();
		let infos = self.actions.clone();
		app.set(
			"action",
			lua.create_function(move |lua, spec: Table| {
				let name: String = spec
					.get::<Option<String>>("name")?
					.ok_or_else(|| mlua::Error::runtime("an action needs a `name`"))?;
				let run: Function = spec.get::<Option<Function>>("run")?.ok_or_else(|| {
					mlua::Error::runtime(format!("the action {name} needs a `run` function"))
				})?;
				let list = |field: &str| -> mlua::Result<Vec<String>> {
					Ok(match spec.get::<mlua::Value>(field)? {
						mlua::Value::Nil => Vec::new(),
						mlua::Value::String(text) => vec![text.to_str()?.to_string()],
						value => Vec::<String>::from_lua(value, lua)?,
					})
				};
				let info = ActionInfo {
					name: name.clone(),
					keys: list("keys")?,
					views: list("view")?,
					when: spec.get("when")?,
					description: spec.get("desc")?,
				};
				registered.borrow_mut().insert(name.clone(), run);
				if let Ok(mut infos) = infos.lock() {
					infos.retain(|action| action.name != name);
					infos.push(info);
				}
				Ok(())
			})?,
		)?;
		let events = self.events.clone();
		let app_name = self.name.clone();
		app.set(
			"open",
			lua.create_function(
				move |_, (view, args): (String, Option<BTreeMap<String, String>>)| {
					let _ = events.send(Event::Open {
						app: app_name.clone(),
						view,
						args: args.unwrap_or_default(),
					});
					Ok(())
				},
			)?,
		)?;
		// A new load declares its actions again.
		if let Ok(mut infos) = self.actions.lock() {
			infos.clear();
		}
		Ok(())
	}

	/// `app.pages`, `app.page` and `app.on_workspace`.
	fn workspace_api(
		&self,
		lua: &Lua,
		app: &Table,
		watchers: &Rc<RefCell<Vec<Function>>>,
	) -> mlua::Result<()> {
		let pages = self.pages.clone();
		app.set(
			"pages",
			lua.create_function(move |lua, ()| {
				let list = lua.create_table()?;
				if let Some(pages) = &*pages.borrow() {
					for page in pages.iter() {
						list.raw_push(page_table(lua, page)?)?;
					}
				}
				Ok(list)
			})?,
		)?;
		let pages = self.pages.clone();
		app.set(
			"page",
			lua.create_function(move |lua, path: String| {
				let pages = pages.borrow();
				let page = pages
					.as_ref()
					.and_then(|pages| pages.iter().find(|page| page.path == path));
				page.map(|page| page_table(lua, page)).transpose()
			})?,
		)?;
		let watchers = watchers.clone();
		let pages = self.pages.clone();
		app.set(
			"on_workspace",
			lua.create_function(move |_, function: Function| {
				watchers.borrow_mut().push(function.clone());
				// Already known: called once now, as it would have been.
				if pages.borrow().is_some() {
					function.call::<()>(())?;
				}
				Ok(())
			})?,
		)?;
		Ok(())
	}

	/// Runs the app's timers until it is asked to stop, quits, or its files change.
	fn serve(&self, state: &State, files: &mut Files) -> End {
		let mut next_watch = Instant::now() + WATCH_INTERVAL;
		loop {
			if *state.quit.borrow() {
				return End::Quit;
			}
			let next = state
				.timers
				.borrow_mut()
				.next()
				.map_or(next_watch, |timer| timer.min(next_watch));
			match self.commands.recv_deadline(next) {
				Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return End::Stop,
				Ok(Command::Workspace(pages)) => {
					*self.pages.borrow_mut() = Some(pages);
					let watchers = state.watchers.borrow().clone();
					for watcher in watchers {
						if let Err(error) = watcher.call::<()>(()) {
							self.error(error.to_string());
						}
					}
					continue;
				}
				Ok(Command::Render { view, args, reply }) => {
					let _ = reply.send(state.render(&view, args));
					continue;
				}
				Ok(Command::Call {
					function,
					args,
					reply,
				}) => {
					let _ = reply.send(state.call(function, args));
					continue;
				}
				Ok(Command::Action {
					name,
					view,
					args,
					data,
					reply,
				}) => {
					let _ = reply.send(state.run_action(&name, &view, args, data));
					if *state.quit.borrow() {
						return End::Quit;
					}
					continue;
				}
				Err(RecvTimeoutError::Timeout) => {}
			}
			let now = Instant::now();
			loop {
				let due = state.timers.borrow_mut().pop_due(now);
				let Some(function) = due else {
					break;
				};
				if let Err(error) = function.call::<()>(()) {
					self.error(error.to_string());
				}
				if *state.quit.borrow() {
					return End::Quit;
				}
			}
			if now >= next_watch {
				next_watch = now + WATCH_INTERVAL;
				if self.changed(files) {
					return End::Reload;
				}
			}
		}
	}

	/// Waits, after the app failed to start, until its files change or it is stopped.
	fn wait_for_change(&self, files: &mut Files) -> End {
		loop {
			match self.commands.recv_timeout(WATCH_INTERVAL) {
				Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return End::Stop,
				Ok(Command::Workspace(pages)) => *self.pages.borrow_mut() = Some(pages),
				Ok(Command::Render { reply, .. }) => {
					let _ = reply.send(Err(format!("the app {} did not start", self.name)));
				}
				Ok(Command::Action { reply, .. }) => {
					let _ = reply.send(Err(format!("the app {} did not start", self.name)));
				}
				Ok(Command::Call { reply, .. }) => {
					let _ = reply.send(Err(format!("the app {} did not start", self.name)));
				}
				Err(RecvTimeoutError::Timeout) => {}
			}
			if self.changed(files) {
				return End::Reload;
			}
		}
	}

	/// The app's Lua files, under its directory, and when they were changed.
	fn files(&self) -> Files {
		let mut files = Files::new();
		let mut directories = vec![self.dir.clone()];
		while let Some(directory) = directories.pop() {
			let Ok(entries) = std::fs::read_dir(&directory) else {
				continue;
			};
			for entry in entries.flatten() {
				let path = entry.path();
				let hidden = entry.file_name().to_string_lossy().starts_with('.');
				let Ok(kind) = entry.file_type() else {
					continue;
				};
				if kind.is_dir() && !hidden {
					directories.push(path);
				} else if kind.is_file() && path.extension().is_some_and(|e| e == "lua") {
					let modified = entry.metadata().and_then(|m| m.modified()).ok();
					files.insert(path, modified);
				}
			}
		}
		files.entry(self.entry.clone()).or_insert(None);
		files
	}

	/// Whether the app's Lua files changed since `files`, which is brought up to date.
	fn changed(&self, files: &mut Files) -> bool {
		let now = self.files();
		if now == *files {
			return false;
		}
		*files = now;
		true
	}
}

/// A Lua value as text: strings as they are, other values as `tostring` shows them.
fn value_text(value: &mlua::Value) -> String {
	match value {
		mlua::Value::String(text) => text.to_string_lossy(),
		value => value.to_string().unwrap_or_default(),
	}
}

/// A page as apps see it: `{ path, name, title, output, variables, tags, categories,
/// links, wanted, tasks }`.
fn page_table(lua: &Lua, page: &PageInfo) -> mlua::Result<Table> {
	let entry = lua.create_table()?;
	entry.raw_set("path", page.path.as_str())?;
	entry.raw_set("name", page.name.as_str())?;
	entry.raw_set("title", page.title.as_str())?;
	entry.raw_set("output", page.output.as_str())?;
	let variables = lua.create_table()?;
	for (name, value) in &page.variables {
		variables.raw_set(name.as_str(), value.as_str())?;
	}
	entry.raw_set("variables", variables)?;
	entry.raw_set(
		"tags",
		lua.create_sequence_from(page.tags.iter().map(String::as_str))?,
	)?;
	entry.raw_set(
		"categories",
		lua.create_sequence_from(page.categories.iter().map(String::as_str))?,
	)?;
	entry.raw_set(
		"links",
		lua.create_sequence_from(page.links.iter().map(String::as_str))?,
	)?;
	entry.raw_set(
		"wanted",
		lua.create_sequence_from(page.wanted.iter().map(String::as_str))?,
	)?;
	let tasks = lua.create_table()?;
	for task in &page.tasks {
		let item = lua.create_table()?;
		item.raw_set("title", task.title.as_str())?;
		item.raw_set("state", task.state.as_str())?;
		item.raw_set("done", task.done)?;
		item.raw_set("heading", task.heading)?;
		item.raw_set("date", task.date.as_deref())?;
		item.raw_set("scheduled", task.scheduled.as_deref())?;
		item.raw_set("deadline", task.deadline.as_deref())?;
		tasks.raw_push(item)?;
	}
	entry.raw_set("tasks", tasks)?;
	Ok(entry)
}

/// The Lua files of an app, and when they were changed.
type Files = BTreeMap<PathBuf, Option<SystemTime>>;

/// The Lua state of a loaded app.
struct State {
	lua: Lua,
	timers: Rc<RefCell<Timers>>,
	quit: Rc<RefCell<bool>>,
	/// The functions `app.on_workspace` registered.
	watchers: Rc<RefCell<Vec<Function>>>,
	/// The functions of the views, by name.
	views: Rc<RefCell<BTreeMap<String, Function>>>,
	/// The functions of the actions, by name.
	actions: Rc<RefCell<BTreeMap<String, Function>>>,
}

impl State {
	/// Calls `app.<function>` with text arguments: it answers nothing, a text, or a list.
	fn call(&self, function: &str, args: Vec<String>) -> Result<Vec<String>, String> {
		let call = || -> mlua::Result<Vec<String>> {
			let app: Table = self.lua.globals().get("app")?;
			let function: Function = app.get(function)?;
			let args = mlua::MultiValue::from_iter(
				args.into_iter()
					.map(|arg| self.lua.create_string(arg).map(mlua::Value::String))
					.collect::<mlua::Result<Vec<_>>>()?,
			);
			Ok(match function.call::<mlua::Value>(args)? {
				mlua::Value::Nil => Vec::new(),
				mlua::Value::Table(list) => list
					.sequence_values::<mlua::Value>()
					.map(|value| value.map(|value| value_text(&value)))
					.collect::<mlua::Result<_>>()?,
				value => vec![value_text(&value)],
			})
		};
		call().map_err(|error| error.to_string())
	}

	/// Runs an action's function with its context: `{ view, args, data }`.
	fn run_action(
		&self,
		name: &str,
		view: &str,
		args: BTreeMap<String, String>,
		data: BTreeMap<String, String>,
	) -> Result<(), String> {
		let function = self.actions.borrow().get(name).cloned();
		let Some(function) = function else {
			return Err(format!("no action {name:?}"));
		};
		let run = || -> mlua::Result<()> {
			let ctx = self.lua.create_table()?;
			ctx.set("view", view)?;
			ctx.set("args", args)?;
			ctx.set("data", data)?;
			function.call::<()>(ctx)
		};
		run().map_err(|error| error.to_string())
	}

	/// Builds a view: its function's answer for `args`.
	fn render(&self, view: &str, args: BTreeMap<String, String>) -> Result<Nodes, String> {
		let function = self.views.borrow().get(view).cloned();
		let Some(function) = function else {
			return Err(format!("no view {view:?}"));
		};
		let build = || -> mlua::Result<Nodes> {
			let table = self.lua.create_table()?;
			for (name, value) in args {
				table.set(name, value)?;
			}
			Nodes::from_lua(function.call::<mlua::Value>(table)?)
		};
		build().map_err(|error| error.to_string())
	}

	/// Runs `app.on_stop`, if the app has one.
	fn stop(self, host: &Host) {
		let on_stop = self
			.lua
			.globals()
			.get::<Table>("app")
			.and_then(|app| app.get::<Option<Function>>("on_stop"));
		match on_stop {
			Ok(Some(function)) => {
				if let Err(error) = function.call::<()>(()) {
					host.error(format!("app.on_stop: {error}"));
				}
			}
			Ok(None) => {}
			Err(error) => host.error(error.to_string()),
		}
	}
}

/// An app's timers.
#[derive(Default)]
struct Timers {
	next_id: u64,
	/// When each timer is due, earliest first.
	queue: BinaryHeap<Reverse<(Instant, u64)>>,
	/// The function of each timer, and how often it repeats.
	timers: HashMap<u64, (Function, Option<Duration>)>,
}

impl Timers {
	fn add(&mut self, delay: Duration, every: Option<Duration>, function: Function) -> u64 {
		self.next_id += 1;
		let id = self.next_id;
		self.queue.push(Reverse((Instant::now() + delay, id)));
		self.timers.insert(id, (function, every));
		id
	}

	fn stop(&mut self, id: u64) {
		self.timers.remove(&id);
	}

	/// When the next timer is due.
	fn next(&mut self) -> Option<Instant> {
		while let Some(Reverse((when, id))) = self.queue.peek() {
			if self.timers.contains_key(id) {
				return Some(*when);
			}
			self.queue.pop();
		}
		None
	}

	/// The function of a timer due at `now`, which is rescheduled if it repeats.
	fn pop_due(&mut self, now: Instant) -> Option<Function> {
		let when = self.next()?;
		if when > now {
			return None;
		}
		let Reverse((_, id)) = self.queue.pop()?;
		let (function, every) = self.timers.get(&id)?.clone();
		match every {
			// A timer that runs late does not run again to catch up.
			Some(every) => self.queue.push(Reverse((
				now.max(when) + every.max(Duration::from_millis(1)),
				id,
			))),
			None => {
				self.timers.remove(&id);
			}
		}
		Some(function)
	}
}

/// A timer, as `app.timer` and `app.every` answer it.
struct Timer {
	id: u64,
	timers: Rc<RefCell<Timers>>,
}

impl UserData for Timer {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("stop", |_, timer, ()| {
			timer.timers.borrow_mut().stop(timer.id);
			Ok(())
		});
	}
}

#[cfg(test)]
mod tests;
