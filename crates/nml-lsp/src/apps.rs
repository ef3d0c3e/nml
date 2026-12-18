//! The apps of the workspace, `[apps]` in `nml.toml`: the server runs them, and shows what
//! they tell the user.

use std::path::PathBuf;
use std::sync::Arc;

use lsp_server::Notification;
use lsp_types::MessageType;
use nml_app::App;
use nml_app::Event;
use nml_app::Level;

use crate::Server;

/// A running app, and the file it was started from.
pub(crate) struct RunningApp {
	entry: PathBuf,
	/// `None` once it stopped.
	pub(crate) app: Option<App>,
}

impl Server {
	/// Starts the apps the config declares, stops those it no longer does, and starts again
	/// those whose file changed in the config.
	pub(crate) fn start_apps(&mut self) {
		let wanted: std::collections::BTreeMap<String, PathBuf> = match (&self.root, &self.config) {
			(Some(root), Some(config)) => config
				.apps
				.iter()
				.map(|(name, path)| (name.clone(), root.join(path)))
				.collect(),
			_ => Default::default(),
		};
		self.apps
			.retain(|name, running| wanted.get(name) == Some(&running.entry));
		let mut started = Vec::new();
		for (name, entry) in wanted {
			if self.apps.contains_key(&name) {
				continue;
			}
			started.push(name.clone());
			let app = match App::start(&name, &entry, self.app_sender.clone()) {
				Ok(app) => Some(app),
				Err(error) => {
					let message = format!("app {name} ({}): {error}", entry.display());
					self.show_message(MessageType::ERROR, message);
					None
				}
			};
			self.apps.insert(name, RunningApp { entry, app });
		}
		if started.is_empty() {
			return;
		}
		// The new apps get the workspace's pages: from a build, the first time.
		match self.app_pages.clone() {
			Some(pages) => {
				for name in started {
					if let Some(app) = self
						.apps
						.get(&name)
						.and_then(|running| running.app.as_ref())
					{
						app.workspace(pages.clone());
					}
				}
			}
			None => {
				let _ = self.build();
			}
		}
	}

	/// Tells the apps the workspace's pages, after a build, if they changed.
	pub(crate) fn send_pages(&mut self) {
		if self.apps.is_empty() {
			return;
		}
		let Some(root) = &self.root else {
			return;
		};
		let Ok(pages) = nml_build::workspace_pages(root) else {
			return;
		};
		if self.app_pages.as_deref() == Some(&pages) {
			return;
		}
		let pages = Arc::new(pages);
		for running in self.apps.values() {
			if let Some(app) = &running.app {
				app.workspace(pages.clone());
			}
		}
		self.app_pages = Some(pages);
	}

	/// What an app tells: its messages go to the user, or to the log.
	pub(crate) fn app_event(&mut self, event: Event) {
		match event {
			Event::Message { app, level, text } => {
				let typ = match level {
					Level::Error => MessageType::ERROR,
					Level::Warning => MessageType::WARNING,
					Level::Info => MessageType::INFO,
					Level::Log => {
						let params = lsp_types::LogMessageParams {
							typ: MessageType::LOG,
							message: format!("[{app}] {text}"),
						};
						let notification = Notification::new("window/logMessage".into(), params);
						let _ = self.connection.sender.send(notification.into());
						return;
					}
				};
				self.show_message(typ, format!("[{app}] {text}"));
			}
			Event::Reloaded { app } => {
				let params = lsp_types::LogMessageParams {
					typ: MessageType::LOG,
					message: format!("[{app}] reloaded"),
				};
				let notification = Notification::new("window/logMessage".into(), params);
				let _ = self.connection.sender.send(notification.into());
			}
			Event::ViewChanged { app, view } => self.view_changed(&app, &view),
			Event::Open { app, view, args } => self.open_view(&app, &view, &args),
			Event::Stopped { app } => {
				// Its thread ended: it is dropped without waiting.
				if let Some(running) = self.apps.get_mut(&app) {
					running.app = None;
				}
			}
		}
	}
}
