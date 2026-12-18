//! `nml app`: runs an app of the workspace in the foreground, as the language server would,
//! with its messages on stderr. For trying an app out, and its native modules.

use std::path::Path;
use std::process::ExitCode;

use nml_app::App;
use nml_app::Event;
use nml_app::Level;

pub(crate) fn app(root: &Path, name: &str) -> ExitCode {
	let root = match root.canonicalize() {
		Ok(root) => root,
		Err(error) => {
			eprintln!("error: {}: {error}", root.display());
			return ExitCode::FAILURE;
		}
	};
	let root = root.as_path();
	let config = match nml_build::config(root) {
		Ok(config) => config,
		Err(error) => {
			eprintln!("error: {error}");
			return ExitCode::FAILURE;
		}
	};
	let Some(entry) = config.apps.get(name) else {
		let names: Vec<&str> = config.apps.keys().map(String::as_str).collect();
		if names.is_empty() {
			eprintln!("error: no app {name:?}: `[apps]` in nml.toml declares none");
		} else {
			eprintln!(
				"error: no app {name:?}: `[apps]` declares {}",
				names.join(", ")
			);
		}
		return ExitCode::FAILURE;
	};
	let (sender, events) = crossbeam_channel::unbounded();
	let app = match App::start(name, &root.join(entry), sender) {
		Ok(app) => app,
		Err(error) => {
			eprintln!(
				"error: app {name} ({}): {error}",
				root.join(entry).display()
			);
			return ExitCode::FAILURE;
		}
	};
	// The pages as they are now: the workspace is built first, without writing pages.
	match nml_build::updated_index(root).and_then(|_| nml_build::workspace_pages(root)) {
		Ok(pages) => app.workspace(std::sync::Arc::new(pages)),
		Err(error) => eprintln!("warning: the app does not see the workspace's pages: {error}"),
	}
	let mut failed = false;
	for event in events {
		match event {
			Event::Message { level, text, .. } => {
				let prefix = match level {
					Level::Error => {
						failed = true;
						"error: "
					}
					Level::Warning => "warning: ",
					Level::Info => "",
					Level::Log => "log: ",
				};
				eprintln!("{prefix}{text}");
			}
			Event::Reloaded { .. } => eprintln!("reloaded"),
			// No editor shows views here.
			Event::ViewChanged { .. } | Event::Open { .. } => {}
			Event::Stopped { .. } => break,
		}
	}
	app.stop();
	if failed {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}
