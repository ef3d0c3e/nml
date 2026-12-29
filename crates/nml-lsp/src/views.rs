//! The views of apps: `nml/apps` lists them, `nml/view` lays one out as `nml/preview` lays
//! out a page, and `nml/viewChanged` tells the editor when an app changed one.
//!
//! `nml/action` runs an app's action on the element under the cursor, and `nml/open` asks
//! the editor to open a view.
//!
//! A view's URI is `nml-app://<app>/<view>?<args>`: the arguments go to the view's
//! function as a table of strings.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use lsp_server::Notification;
use nml_source::Url;
use serde::Deserialize;
use serde::Serialize;

use crate::Result;
use crate::Server;
use crate::screen::PreviewCode;
use crate::screen::PreviewScreen;

pub(crate) const APPS: &str = "nml/apps";
pub(crate) const VIEW: &str = "nml/view";
pub(crate) const VIEW_CHANGED: &str = "nml/viewChanged";
pub(crate) const ACTION: &str = "nml/action";
pub(crate) const OPEN: &str = "nml/open";
pub(crate) const FIELD: &str = "nml/field";
pub(crate) const FIELD_COMPLETE: &str = "nml/fieldComplete";
pub(crate) const SUBMIT: &str = "nml/submit";

/// The scheme of views' URIs.
pub(crate) const SCHEME: &str = "nml-app";

/// An app, as `nml/apps` lists it.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct AppInfo {
	pub name: String,
	pub views: Vec<String>,
	/// Whether it is running: an app that stopped, or failed to start, is not.
	pub running: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ViewParams {
	/// `nml-app://<app>/<view>?<args>`.
	pub uri: String,
	/// The width of the lines, in columns.
	pub width: usize,
}

/// A view laid out: as a page in `nml/preview`, with where its elements with data are.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ViewScreen {
	#[serde(flatten)]
	pub screen: PreviewScreen,
	pub regions: Vec<ViewRegion>,
	/// The app's actions in this view, wherever they apply.
	pub actions: Vec<ViewAction>,
	/// The fields of forms, in order: where their values are, for the editor to edit them.
	pub fields: Vec<ViewField>,
}

/// A field of a form in a view: its value is from `line` and `start` to `end_line` and `end`
/// (a byte column of that line, excluded), as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ViewField {
	pub form: String,
	pub name: String,
	pub multiline: bool,
	pub line: usize,
	pub start: usize,
	pub end_line: usize,
	pub end: usize,
}

/// A field of a form of a view's app, and what is typed in it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FieldParams {
	pub uri: String,
	pub form: String,
	pub name: String,
	/// The field's value, or what is typed for its completions.
	#[serde(default)]
	pub value: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SubmitParams {
	pub uri: String,
	pub form: String,
}

/// What a field's check, or a submission, has to say: nothing if all is right.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct FieldAnswer {
	pub message: Option<String>,
}

/// An action, as the editor binds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ViewAction {
	pub name: String,
	pub keys: Vec<String>,
	/// A name the data under the cursor must have for it to apply.
	pub when: Option<String>,
	pub description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActionParams {
	/// The view it runs in.
	pub uri: String,
	pub name: String,
	/// The data of the element under the cursor, if there is one.
	#[serde(default)]
	pub data: Option<BTreeMap<String, String>>,
}

/// Where an element with data is: from `line` and `start` to `end_line` and `end` (a byte
/// column of that line, excluded). Innermost first where they nest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ViewRegion {
	pub line: usize,
	pub start: usize,
	pub end_line: usize,
	pub end: usize,
	pub data: BTreeMap<String, String>,
}

/// The parts of a view's URI: its app, its view, and its arguments.
pub(crate) fn parse_uri(uri: &str) -> Result<(String, String, BTreeMap<String, String>)> {
	let url = Url::parse(uri)?;
	if url.scheme() != SCHEME {
		return Err(format!("{uri} is not a view: views are {SCHEME}://<app>/<view>").into());
	}
	let app = url.host_str().unwrap_or_default().to_string();
	let view = url.path().trim_start_matches('/').to_string();
	if app.is_empty() || view.is_empty() {
		return Err(format!("{uri} names no app or no view: {SCHEME}://<app>/<view>").into());
	}
	let args = url
		.query_pairs()
		.map(|(k, v)| (k.into_owned(), v.into_owned()))
		.collect();
	Ok((app, view, args))
}

impl Server {
	pub(crate) fn app_list(&self) -> Vec<AppInfo> {
		(self.apps.iter())
			.map(|(name, running)| AppInfo {
				name: name.clone(),
				views: running
					.app
					.as_ref()
					.map(|app| app.views())
					.unwrap_or_default(),
				running: running.app.is_some(),
			})
			.collect()
	}

	/// A view built by its app, and laid out.
	pub(crate) fn view_screen(&mut self, params: ViewParams) -> Result<ViewScreen> {
		let (app_name, view, args) = parse_uri(&params.uri)?;
		let app = (self.apps.get(&app_name))
			.and_then(|running| running.app.as_ref())
			.ok_or_else(|| format!("no app {app_name:?} is running"))?;
		let nodes = app.render(&view, args)?;
		let actions = (app.actions().into_iter())
			.filter(|action| action.views.is_empty() || action.views.contains(&view))
			.map(|action| ViewAction {
				name: action.name,
				keys: action.keys,
				when: action.when,
				description: action.description,
			})
			.collect();
		let compiled = nml_lua::compile_view(
			&self.language,
			Url::parse(&params.uri)?,
			&nodes,
			Arc::new(nml_lang::MemoryResolver::default()),
		);
		if let Some(error) = compiled.diagnostics.first() {
			let message = crate::convert::diagnostic(error, &self.localizer).message;
			return Err(format!("view {view} of {app_name}: {message}").into());
		}
		let document = compiled.unit.document;
		let options = nml_term::Options {
			width: params.width.clamp(10, 1000),
			// Views have no images yet: images show their text.
			image: &|_, _, _| None,
		};
		let screen = nml_term::layout(&document, &HashMap::new(), &options);
		let regions = (screen.regions.iter())
			.map(|region| ViewRegion {
				line: region.line,
				start: region.start,
				end_line: region.end_line,
				end: region.end,
				data: document
					.get(region.element)
					.attributes
					.data
					.iter()
					.cloned()
					.collect(),
			})
			.collect();
		Ok(ViewScreen {
			screen: PreviewScreen {
				title: format!("{app_name}: {view}"),
				lines: screen.lines,
				highlights: (screen.highlights.into_iter())
					.map(|h| (h.line, h.start, h.end, h.group.to_string()))
					.collect(),
				images: Vec::new(),
				blocks: Vec::new(),
				links: (screen.links.into_iter())
					.map(|link| (link.line, link.start, link.end, link.target, None))
					.collect(),
				code: (screen.code.into_iter())
					.map(|code| PreviewCode {
						language: code.language,
						line: code.line,
						columns: code.columns,
					})
					.collect(),
			},
			regions,
			actions,
			fields: (screen.fields.into_iter())
				.map(|field| ViewField {
					form: field.form,
					name: field.name,
					multiline: field.multiline,
					line: field.line,
					start: field.start,
					end_line: field.end_line,
					end: field.end,
				})
				.collect(),
		})
	}

	/// The running app of a view.
	fn app_of(&self, uri: &str) -> Result<&nml_app::App> {
		let (app_name, _, _) = parse_uri(uri)?;
		let app = (self.apps.get(&app_name))
			.and_then(|running| running.app.as_ref())
			.ok_or_else(|| format!("no app {app_name:?} is running"))?;
		Ok(app)
	}

	pub(crate) fn set_field(&self, params: FieldParams) -> Result<FieldAnswer> {
		let app = self.app_of(&params.uri)?;
		let message = app.set_field(&params.form, &params.name, &params.value)?;
		Ok(FieldAnswer { message })
	}

	pub(crate) fn complete_field(&self, params: FieldParams) -> Result<Vec<String>> {
		let app = self.app_of(&params.uri)?;
		Ok(app.complete_field(&params.form, &params.name, &params.value)?)
	}

	pub(crate) fn submit(&self, params: SubmitParams) -> Result<FieldAnswer> {
		let app = self.app_of(&params.uri)?;
		let message = app.submit(&params.form)?;
		Ok(FieldAnswer { message })
	}

	/// Runs an action of a view's app.
	pub(crate) fn run_action(&mut self, params: ActionParams) -> Result<()> {
		let (app_name, view, args) = parse_uri(&params.uri)?;
		let app = (self.apps.get(&app_name))
			.and_then(|running| running.app.as_ref())
			.ok_or_else(|| format!("no app {app_name:?} is running"))?;
		let action = (app.actions().into_iter())
			.find(|action| action.name == params.name)
			.ok_or_else(|| format!("no action {:?} in {app_name}", params.name))?;
		if !action.applies(&view, params.data.as_ref()) {
			return Err(format!("the action {} does not apply here", params.name).into());
		}
		app.run_action(&params.name, &view, args, params.data.unwrap_or_default())?;
		Ok(())
	}

	/// Asks the editor to open a view of an app.
	pub(crate) fn open_view(&self, app: &str, view: &str, args: &BTreeMap<String, String>) {
		let mut url = Url::parse(&format!("{SCHEME}://{app}/{view}")).expect("a view's URI");
		if !args.is_empty() {
			url.query_pairs_mut().extend_pairs(args);
		}
		let params = serde_json::json!({ "uri": url.as_str() });
		let notification = Notification::new(OPEN.into(), params);
		let _ = self.connection.sender.send(notification.into());
	}

	/// Tells the editor that a view changed: it asks again for the buffers showing it.
	pub(crate) fn view_changed(&self, app: &str, view: &str) {
		let params = serde_json::json!({ "uri": format!("{SCHEME}://{app}/{view}") });
		let notification = Notification::new(VIEW_CHANGED.into(), params);
		let _ = self.connection.sender.send(notification.into());
	}
}
