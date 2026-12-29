use std::path::PathBuf;
use std::time::Duration;

use crossbeam_channel::Receiver;

use super::App;
use super::Event;
use super::Level;

/// A directory with an app's files, removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
	fn new(name: &str, files: &[(&str, &str)]) -> Self {
		let dir = std::env::temp_dir().join(format!("nml-app-{name}-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		for (path, content) in files {
			let path = dir.join(path);
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, content).unwrap();
		}
		Self(dir.canonicalize().unwrap())
	}
}

impl Drop for Dir {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

fn start(dir: &Dir) -> (App, Receiver<Event>) {
	let (sender, receiver) = crossbeam_channel::unbounded();
	let app = App::start("test", &dir.0, sender).unwrap();
	(app, receiver)
}

/// The text of the next message, skipping other events.
fn next_message(events: &Receiver<Event>) -> (Level, String) {
	loop {
		match events
			.recv_timeout(Duration::from_secs(10))
			.expect("no message from the app")
		{
			Event::Message { level, text, .. } => return (level, text),
			_ => continue,
		}
	}
}

#[test]
fn runs_timers_and_tasks() {
	let dir = Dir::new(
		"timers",
		&[(
			"init.lua",
			r#"
			local count = 0
			local ticker
			ticker = app.every(5, function()
				count = count + 1
				if count == 3 then
					ticker:stop()
					app.notify("ticked " .. count)
				end
			end)
			app.spawn(function(what)
				app.sleep(20)
				app.notify(what .. " woke up", "warn")
			end, "task")
			local cancelled = app.timer(1, function() app.notify("not cancelled") end)
			cancelled:stop()
			"#,
		)],
	);
	let (_app, events) = start(&dir);
	let mut messages = vec![next_message(&events), next_message(&events)];
	messages.sort_by(|a, b| a.1.cmp(&b.1));
	assert_eq!(
		messages,
		[
			(Level::Warning, "task woke up".to_string()),
			(Level::Info, "ticked 3".to_string()),
		]
	);
	assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
}

#[test]
fn has_files_modules_and_its_directory() {
	let dir = Dir::new(
		"io",
		&[
			(
				"init.lua",
				r#"
				local helper = require("lib.helper")
				local file = assert(io.open(app.dir .. "/cache/out.txt", "w"))
				file:write(helper.greet(app.name))
				file:close()
				print("wrote", 1)
				app.quit()
			"#,
			),
			(
				"lib/helper.lua",
				"return { greet = function(name) return 'hello ' .. name end }",
			),
			("cache/.keep", ""),
		],
	);
	let (app, events) = start(&dir);
	assert_eq!(next_message(&events), (Level::Log, "wrote\t1".to_string()));
	assert!(matches!(
		events.recv_timeout(Duration::from_secs(5)),
		Ok(Event::Stopped { .. })
	));
	app.stop();
	assert_eq!(
		std::fs::read_to_string(dir.0.join("cache/out.txt")).unwrap(),
		"hello test"
	);
}

#[test]
fn reports_errors_and_keeps_running() {
	let dir = Dir::new(
		"errors",
		&[(
			"init.lua",
			r#"
			app.timer(1, function() error("boom") end)
			app.spawn(function() app.sleep(5); local x = nil; return x.field end)
			app.timer(20, function() app.notify("still here") end)
			"#,
		)],
	);
	let (_app, events) = start(&dir);
	let (level, text) = next_message(&events);
	assert_eq!(level, Level::Error);
	assert!(text.contains("boom"), "{text}");
	let (level, text) = next_message(&events);
	assert_eq!(level, Level::Error);
	assert!(
		text.contains("field") && text.contains("init.lua"),
		"{text}"
	);
	assert_eq!(
		next_message(&events),
		(Level::Info, "still here".to_string())
	);
}

#[test]
fn reloads_when_its_files_change_and_stops() {
	let dir = Dir::new(
		"reload",
		&[(
			"init.lua",
			r#"
			app.notify("version 1")
			app.on_stop = function() app.notify("stopping 1") end
			"#,
		)],
	);
	let (app, events) = start(&dir);
	assert_eq!(next_message(&events).1, "version 1");
	// Past the file system's time resolution.
	std::thread::sleep(Duration::from_millis(50));
	std::fs::write(
		dir.0.join("init.lua"),
		r#"
		app.notify("version 2")
		app.on_stop = function() app.notify("stopping 2") end
		"#,
	)
	.unwrap();
	assert_eq!(next_message(&events).1, "stopping 1");
	assert_eq!(next_message(&events).1, "version 2");
	app.stop();
	assert_eq!(next_message(&events).1, "stopping 2");
	assert!(matches!(
		events.recv_timeout(Duration::from_secs(1)),
		Ok(Event::Stopped { .. })
	));
}

#[test]
fn a_broken_app_starts_once_fixed() {
	let dir = Dir::new("broken", &[("init.lua", "this is not lua")]);
	let (_app, events) = start(&dir);
	let (level, text) = next_message(&events);
	assert_eq!(level, Level::Error);
	assert!(text.starts_with("cannot start:"), "{text}");
	std::thread::sleep(Duration::from_millis(50));
	std::fs::write(dir.0.join("init.lua"), "app.notify('fixed')").unwrap();
	assert_eq!(next_message(&events).1, "fixed");
}

#[test]
fn sleeping_outside_a_task_is_an_error() {
	let dir = Dir::new("sleep", &[("init.lua", "app.sleep(1)")]);
	let (_app, events) = start(&dir);
	let (level, text) = next_message(&events);
	assert_eq!(level, Level::Error);
	assert!(text.contains("app.spawn"), "{text}");
}

fn page(path: &str, title: &str, variables: &[(&str, &str)]) -> nml_lua::PageInfo {
	nml_lua::PageInfo {
		path: path.into(),
		name: path.trim_end_matches(".nml").into(),
		title: title.into(),
		output: path.replace(".nml", ".html"),
		variables: variables
			.iter()
			.map(|(n, v)| (n.to_string(), v.to_string()))
			.collect(),
		tasks: Vec::new(),
		tags: vec!["mail".into()],
		categories: Vec::new(),
		links: Vec::new(),
		wanted: Vec::new(),
	}
}

#[test]
fn sees_the_workspace_and_its_changes() {
	let dir = Dir::new(
		"workspace",
		&[(
			"init.lua",
			r#"
			app.notify("before: " .. #app.pages())
			app.on_workspace(function()
				local account = app.page("accounts.nml")
				local host = account and account.variables["mail.host"] or "none"
				app.notify(#app.pages() .. " pages, host " .. host .. ", tag " .. app.pages()[1].tags[1])
			end)
			"#,
		)],
	);
	let (app, events) = start(&dir);
	assert_eq!(next_message(&events).1, "before: 0");
	app.workspace(std::sync::Arc::new(vec![page(
		"accounts.nml",
		"Accounts",
		&[("mail.host", "imap.example.com")],
	)]));
	assert_eq!(
		next_message(&events).1,
		"1 pages, host imap.example.com, tag mail"
	);
	app.workspace(std::sync::Arc::new(vec![
		page(
			"accounts.nml",
			"Accounts",
			&[("mail.host", "imap.other.org")],
		),
		page("index.nml", "Home", &[]),
	]));
	assert_eq!(
		next_message(&events).1,
		"2 pages, host imap.other.org, tag mail"
	);
}

#[test]
fn builds_views_and_tells_when_they_change() {
	let dir = Dir::new(
		"views",
		&[(
			"init.lua",
			r#"
			local messages = { { uid = 1, from = "Ann", subject = "Hello" } }
			app.view("inbox", function(args)
				local items = {}
				for _, m in ipairs(messages) do
					table.insert(items, app.el.list_item { data = { uid = m.uid }, app.el.bold { m.from }, " ", m.subject })
				end
				return { app.el.heading { level = 1, args.folder or "Inbox" }, app.el.list(items) }
			end)
			app.view("broken", function() return { {} , function() end } end)
			app.timer(1, function()
				table.insert(messages, { uid = 2, from = "Bob", subject = "Hi" })
				app.refresh("inbox")
			end)
			"#,
		)],
	);
	let (app, events) = start(&dir);
	match events.recv_timeout(Duration::from_secs(10)).unwrap() {
		Event::ViewChanged { view, .. } => assert_eq!(view, "inbox"),
		other => panic!("{other:?}"),
	}
	assert_eq!(app.views(), ["broken", "inbox"]);
	let args = [("folder".to_string(), "Work".to_string())].into();
	let nodes = app.render("inbox", args).unwrap();
	let compiled = nml_lua::compile_view(
		&nml_lang::Language::builtin(),
		nml_source::Url::parse("nml-app://test/inbox").unwrap(),
		&nodes,
		std::sync::Arc::new(nml_lang::MemoryResolver::default()),
	);
	let document = compiled.unit.document;
	let text = document.text(document.root());
	assert!(
		text.contains("Work") && text.contains("Ann Hello") && text.contains("Bob Hi"),
		"{text}"
	);
	let uids: Vec<String> = (document.descendants(document.root()))
		.filter_map(|(_, element)| element.attributes.data.first().map(|(_, uid)| uid.clone()))
		.collect();
	assert_eq!(uids, ["1", "2"]);
	let error = app.render("broken", Default::default()).unwrap_err();
	assert!(error.contains("not a function"), "{error}");
	assert_eq!(
		app.render("nothing", Default::default()).unwrap_err(),
		"no view \"nothing\""
	);
}

#[test]
fn runs_actions_on_the_element_under_the_cursor() {
	let dir = Dir::new(
		"actions",
		&[(
			"init.lua",
			r#"
			app.view("inbox", function() return "inbox" end)
			app.action {
				name = "reply", keys = { "r", "<C-r>" }, view = "inbox", when = "uid", desc = "Reply",
				run = function(ctx)
					app.notify(ctx.view .. " " .. ctx.args.folder .. " " .. ctx.data.uid)
					app.open("compose", { to = ctx.data.uid })
				end,
			}
			app.action { name = "fetch", keys = "F", run = function() app.spawn(function() app.sleep(5); app.notify("fetched") end) end }
			app.action { name = "fail", run = function() error("nope") end }
			"#,
		)],
	);
	let (app, events) = start(&dir);
	// Loaded once its actions are there: they are declared after its view.
	while app.actions().len() < 3 {
		std::thread::sleep(Duration::from_millis(5));
	}
	let actions = app.actions();
	assert_eq!(actions.len(), 3);
	assert_eq!(actions[0].keys, ["r", "<C-r>"]);
	assert_eq!(actions[1].keys, ["F"]);
	let data: std::collections::BTreeMap<String, String> =
		[("uid".to_string(), "42".to_string())].into();
	assert!(actions[0].applies("inbox", Some(&data)));
	assert!(!actions[0].applies("inbox", None));
	assert!(!actions[0].applies("other", Some(&data)));
	assert!(actions[1].applies("other", None));

	let args = [("folder".to_string(), "Work".to_string())].into();
	app.run_action("reply", "inbox", args, data).unwrap();
	assert_eq!(next_message(&events).1, "inbox Work 42");
	match events.recv_timeout(Duration::from_secs(5)).unwrap() {
		Event::Open { view, args, .. } => {
			assert_eq!(view, "compose");
			assert_eq!(args["to"], "42");
		}
		other => panic!("{other:?}"),
	}
	app.run_action("fetch", "inbox", Default::default(), Default::default())
		.unwrap();
	assert_eq!(next_message(&events).1, "fetched");
	let error = app
		.run_action("fail", "inbox", Default::default(), Default::default())
		.unwrap_err();
	assert!(error.contains("nope"), "{error}");
	assert_eq!(
		app.run_action("none", "inbox", Default::default(), Default::default())
			.unwrap_err(),
		"no action \"none\""
	);
}

#[test]
fn forms_check_complete_and_submit() {
	let dir = Dir::new(
		"forms",
		&[(
			"init.lua",
			r#"
			local contacts = { "ann@example.com", "andy@example.com", "bob@example.com" }
			app.form("compose", {
				values = { to = "", subject = "Hi" },
				fields = {
					to = {
						label = "To",
						check = function(value) if not value:find("@") then return "not an address" end end,
						complete = function(prefix)
							local found = {}
							for _, c in ipairs(contacts) do if c:sub(1, #prefix) == prefix then table.insert(found, c) end end
							return found
						end,
					},
					body = { label = "Body", multiline = true },
				},
				on_change = function(name, value) if name == "subject" then app.log("subject " .. value) end end,
				on_submit = function(values) app.notify("sent to " .. values.to .. ": " .. values.subject .. " / " .. values.body) end,
			})
			app.view("compose", function()
				return { app.field("compose", "to"), app.field("compose", "subject", { label = "Subject" }), app.field("compose", "body") }
			end)
			"#,
		)],
	);
	let (app, events) = start(&dir);
	while app.views().is_empty() {
		std::thread::sleep(Duration::from_millis(5));
	}
	assert_eq!(
		app.complete_field("compose", "to", "an").unwrap(),
		["ann@example.com", "andy@example.com"]
	);
	assert_eq!(
		app.set_field("compose", "to", "ann").unwrap().as_deref(),
		Some("not an address")
	);
	assert_eq!(
		app.submit("compose").unwrap().as_deref(),
		Some("to: not an address")
	);
	assert_eq!(
		app.set_field("compose", "to", "ann@example.com").unwrap(),
		None
	);
	assert_eq!(app.set_field("compose", "subject", "Lunch").unwrap(), None);
	assert_eq!(
		next_message(&events),
		(Level::Log, "subject Lunch".to_string())
	);
	app.set_field("compose", "body", "See you\nat noon")
		.unwrap();

	let nodes = app.render("compose", Default::default()).unwrap();
	let compiled = nml_lua::compile_view(
		&nml_lang::Language::builtin(),
		nml_source::Url::parse("nml-app://test/compose").unwrap(),
		&nodes,
		std::sync::Arc::new(nml_lang::MemoryResolver::default()),
	);
	let fields: Vec<(String, Option<String>, bool, String)> = (compiled
		.unit
		.document
		.descendants(compiled.unit.document.root()))
	.filter_map(|(_, element)| match &element.kind {
		nml_document::ElementKind::Field {
			name,
			label,
			multiline,
			value,
			..
		} => Some((name.clone(), label.clone(), *multiline, value.clone())),
		_ => None,
	})
	.collect();
	assert_eq!(
		fields,
		[
			(
				"to".into(),
				Some("To".into()),
				false,
				"ann@example.com".into()
			),
			(
				"subject".into(),
				Some("Subject".into()),
				false,
				"Lunch".into()
			),
			(
				"body".into(),
				Some("Body".into()),
				true,
				"See you\nat noon".into()
			),
		]
	);
	assert_eq!(app.submit("compose").unwrap(), None);
	assert_eq!(
		next_message(&events).1,
		"sent to ann@example.com: Lunch / See you\nat noon"
	);
	let error = app.set_field("nothing", "to", "x").unwrap_err();
	assert!(error.contains("no form nothing"), "{error}");
}
