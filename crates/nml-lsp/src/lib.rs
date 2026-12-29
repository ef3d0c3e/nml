//! The NML language server.

mod actions;
mod agenda;
mod apps;
mod completion;
mod convert;
mod display;
mod find;
mod folding;
mod footnotes;
mod formatting;
mod images;
mod lua;
mod luals;
mod navigate;
mod proxy;
mod rename;
mod runs;
mod screen;
mod search;
mod semantic;
mod spell;
mod structure;
mod symbols;
mod variables;
mod views;

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use lsp_server::Connection;
use lsp_server::Message;
use lsp_server::Notification;
use lsp_server::Response;
use lsp_types::CodeActionParams;
use lsp_types::CodeActionProviderCapability;
use lsp_types::CompletionOptions;
use lsp_types::CompletionParams;
use lsp_types::DidChangeTextDocumentParams;
use lsp_types::DidCloseTextDocumentParams;
use lsp_types::DidOpenTextDocumentParams;
use lsp_types::ExecuteCommandOptions;
use lsp_types::ExecuteCommandParams;
use lsp_types::GotoDefinitionParams;
use lsp_types::GotoDefinitionResponse;
use lsp_types::HoverParams;
use lsp_types::HoverProviderCapability;
use lsp_types::InitializeParams;
use lsp_types::OneOf;
use lsp_types::PublishDiagnosticsParams;
use lsp_types::ReferenceParams;
use lsp_types::SaveOptions;
use lsp_types::SemanticTokens;
use lsp_types::SemanticTokensFullOptions;
use lsp_types::SemanticTokensOptions;
use lsp_types::SemanticTokensParams;
use lsp_types::SemanticTokensServerCapabilities;
use lsp_types::ServerCapabilities;
use lsp_types::SignatureHelpOptions;
use lsp_types::TextDocumentPositionParams;
use lsp_types::TextDocumentSyncCapability;
use lsp_types::TextDocumentSyncKind;
use lsp_types::TextDocumentSyncOptions;
use lsp_types::TextDocumentSyncSaveOptions;
use lsp_types::Uri;
use lsp_types::notification::DidChangeTextDocument;
use lsp_types::notification::DidCloseTextDocument;
use lsp_types::notification::DidOpenTextDocument;
use lsp_types::notification::DidSaveTextDocument;
use lsp_types::notification::Notification as _;
use lsp_types::notification::PublishDiagnostics;
use lsp_types::request::CodeActionRequest;
use lsp_types::request::Completion;
use lsp_types::request::DocumentHighlightRequest;
use lsp_types::request::DocumentSymbolRequest;
use lsp_types::request::ExecuteCommand;
use lsp_types::request::GotoDefinition;
use lsp_types::request::HoverRequest;
use lsp_types::request::InlayHintRequest;
use lsp_types::request::References;
use lsp_types::request::Rename;
use lsp_types::request::Request as _;
use lsp_types::request::SemanticTokensFullRequest;
use lsp_types::request::SignatureHelpRequest;
use nml_build::BuildOptions;
use nml_build::WorkspaceResolver;
use nml_diagnostics::Diagnostic;
use nml_diagnostics::Localizer;
use nml_document::Dependency;
use nml_lang::Language;
use nml_source::Encoding;
use nml_source::Source;
use nml_source::Url;
use nml_workspace::CONFIG_FILE;
use nml_workspace::Config;

/// Analyses an included file in another includer: arguments are the file's URI and the
/// includer's workspace path.
const INCLUDE_CONTEXT_COMMAND: &str = "nml.includeContext";

/// Starts the live preview, if it is not running, and answers the URL of a page: argument
/// is the page's URI, or none for the workspace's index.
const PREVIEW_COMMAND: &str = "nml.preview";

/// Writes the code blocks with `tangle=path` to their files, as `nml tangle`: answers the
/// files written and those unchanged.
const TANGLE_COMMAND: &str = "nml.tangle";

/// Where the editor's cursor is, `TextDocumentPositionParams`: the preview follows it.
const CURSOR: &str = "nml/cursor";

/// The includers of a file: `{ current, candidates }`.
const INCLUDE_CONTEXTS: &str = "nml/includeContexts";

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Serves the language server protocol on stdin and stdout.
pub fn run_stdio() -> Result<()> {
	let (connection, threads) = Connection::stdio();
	run(connection)?;
	threads.join()?;
	Ok(())
}

/// Serves the language server protocol on a connection, until the client exits.
pub fn run(connection: Connection) -> Result<()> {
	let capabilities = ServerCapabilities {
		text_document_sync: Some(TextDocumentSyncCapability::Options(
			TextDocumentSyncOptions {
				open_close: Some(true),
				change: Some(TextDocumentSyncKind::FULL),
				save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
					include_text: Some(false),
				})),
				..TextDocumentSyncOptions::default()
			},
		)),
		completion_provider: Some(CompletionOptions {
			trigger_characters: Some(vec![
				"[".into(),
				"#".into(),
				":".into(),
				".".into(),
				",".into(),
				"=".into(),
				">".into(),
			]),
			..CompletionOptions::default()
		}),
		inlay_hint_provider: Some(OneOf::Left(true)),
		execute_command_provider: Some(ExecuteCommandOptions {
			commands: vec![
				INCLUDE_CONTEXT_COMMAND.into(),
				PREVIEW_COMMAND.into(),
				runs::RUN_COMMAND.into(),
				runs::RUN_ALL_COMMAND.into(),
				runs::RUN_OUTPUT_COMMAND.into(),
				runs::SHOW_RUN_OUTPUT_COMMAND.into(),
				structure::PROMOTE_COMMAND.into(),
				structure::DEMOTE_COMMAND.into(),
				structure::MOVE_UP_COMMAND.into(),
				structure::MOVE_DOWN_COMMAND.into(),
				TANGLE_COMMAND.into(),
				agenda::TOGGLE_TASK_COMMAND.into(),
				spell::ADD_WORD_COMMAND.into(),
			],
			..ExecuteCommandOptions::default()
		}),
		signature_help_provider: Some(SignatureHelpOptions {
			trigger_characters: Some(vec!["(".into(), ",".into()]),
			..SignatureHelpOptions::default()
		}),
		code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
		workspace_symbol_provider: Some(OneOf::Left(true)),
		document_formatting_provider: Some(OneOf::Left(true)),
		document_range_formatting_provider: Some(OneOf::Left(true)),
		folding_range_provider: Some(lsp_types::FoldingRangeProviderCapability::Simple(true)),
		code_lens_provider: Some(lsp_types::CodeLensOptions {
			resolve_provider: Some(false),
		}),
		hover_provider: Some(HoverProviderCapability::Simple(true)),
		definition_provider: Some(OneOf::Left(true)),
		references_provider: Some(OneOf::Left(true)),
		// For Lua, from LuaLS.
		rename_provider: Some(OneOf::Left(true)),
		// Files moved by the editor: references and paths to them are written again.
		workspace: Some(lsp_types::WorkspaceServerCapabilities {
			workspace_folders: None,
			file_operations: Some(lsp_types::WorkspaceFileOperationsServerCapabilities {
				will_rename: Some(lsp_types::FileOperationRegistrationOptions {
					filters: vec![lsp_types::FileOperationFilter {
						scheme: Some("file".into()),
						pattern: lsp_types::FileOperationPattern {
							glob: "**/*".into(),
							matches: None,
							options: None,
						},
					}],
				}),
				..Default::default()
			}),
		}),
		document_highlight_provider: Some(OneOf::Left(true)),
		document_symbol_provider: Some(OneOf::Left(true)),
		semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
			SemanticTokensOptions {
				legend: semantic::legend(),
				full: Some(SemanticTokensFullOptions::Bool(true)),
				..SemanticTokensOptions::default()
			},
		)),
		..ServerCapabilities::default()
	};
	let params = connection.initialize(serde_json::to_value(capabilities)?)?;
	let params: InitializeParams = serde_json::from_value(params)?;
	let luals = match params
		.initialization_options
		.as_ref()
		.and_then(|options| options.get("luals"))
	{
		Some(serde_json::Value::Bool(false)) => None,
		Some(serde_json::Value::String(path)) => Some(PathBuf::from(path)),
		_ => luals::find(),
	};
	let mut server = Server::new(connection, root(&params), luals);
	server.snippets = (params.capabilities.text_document.as_ref())
		.and_then(|document| document.completion.as_ref())
		.and_then(|completion| completion.completion_item.as_ref())
		.and_then(|item| item.snippet_support)
		.unwrap_or(false);
	server.show_document = (params.capabilities.window.as_ref())
		.and_then(|window| window.show_document.as_ref())
		.is_some_and(|show| show.support);
	server.code_lens_refresh = (params.capabilities.workspace.as_ref())
		.and_then(|workspace| workspace.code_lens.as_ref())
		.and_then(|lens| lens.refresh_support)
		.unwrap_or(false);
	server.run()
}

/// The workspace root: the first workspace folder, or the deprecated root URI.
#[allow(deprecated)]
fn root(params: &InitializeParams) -> Option<PathBuf> {
	let uri = params
		.workspace_folders
		.as_ref()
		.and_then(|folders| folders.first())
		.map(|folder| &folder.uri)
		.or(params.root_uri.as_ref())?;
	Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

struct Server {
	connection: Connection,
	/// The workspace root, if the client has one with an `nml.toml`.
	root: Option<PathBuf>,
	config: Option<Config>,
	language: Language,
	localizer: Localizer,
	/// The open documents: their URL and content.
	buffers: HashMap<Url, String>,
	/// The files with diagnostics from the last build, to clear them when they are fixed.
	built: BTreeSet<Url>,
	/// The last analysis of each open document.
	analyses: HashMap<Url, Analysis>,
	/// The includer chosen for an included file, by workspace path.
	contexts: HashMap<String, String>,
	luals: Option<luals::LuaLs>,
	/// The LuaLS program, if there is one.
	luals_program: Option<PathBuf>,
	/// Whether LuaLS was started again after it stopped.
	luals_restarted: bool,
	/// The requests forwarded to LuaLS, by the id LuaLS has for them.
	forwarded: HashMap<lsp_server::RequestId, proxy::Forwarded>,
	/// The virtual Lua document of each open document.
	lua_documents: HashMap<Url, lua::LuaDocument>,
	/// The diagnostics published for each document, NML's and LuaLS's.
	nml_diagnostics: HashMap<Url, Vec<lsp_types::Diagnostic>>,
	lua_diagnostics: HashMap<Url, Vec<lsp_types::Diagnostic>>,
	/// Whether the client takes snippets in completions.
	snippets: bool,
	/// The live preview, once a client asks for it.
	preview: Option<nml_preview::PreviewServer>,
	/// The workspace as `nml/preview` shows it, once a client asks for it.
	screen_preview: Option<nml_build::Preview>,
	/// The `:run` blocks running, by key, and since when.
	running: HashMap<String, std::time::Instant>,
	/// Where worker threads tell that a run ended.
	run_sender: crossbeam_channel::Sender<runs::RunDone>,
	run_receiver: crossbeam_channel::Receiver<runs::RunDone>,
	/// The PNGs being drawn for `textDocument/images`, and those that could not be.
	drawing: std::collections::HashSet<PathBuf>,
	image_errors: HashMap<PathBuf, String>,
	/// Where worker threads tell that a PNG was drawn.
	image_sender: crossbeam_channel::Sender<images::ImageDone>,
	image_receiver: crossbeam_channel::Receiver<images::ImageDone>,
	/// Whether the client can be asked to refresh its code lenses.
	code_lens_refresh: bool,
	/// Whether the client can be asked to open a document.
	show_document: bool,
	/// How many requests the server sent the client: their ids.
	requests: u64,
	/// When `nml.toml` was last changed, as it was read.
	config_mtime: Option<std::time::SystemTime>,
	/// The checker of spelling and grammar, if `[spell]` has one.
	spell: Option<spell::SpellWorker>,
	/// How many documents were sent to the checker: the version of each check.
	spell_version: u64,
	/// The prose of each open document last sent to the checker, and its version.
	spell_segments: HashMap<Url, (u64, Vec<nml_spell::Segment>)>,
	/// The checker's diagnostics of each open document.
	spell_diagnostics: HashMap<Url, Vec<Diagnostic>>,
	/// The workspace's apps, by name.
	apps: std::collections::BTreeMap<String, apps::RunningApp>,
	/// Where apps tell what they have to.
	app_sender: crossbeam_channel::Sender<nml_app::Event>,
	app_receiver: crossbeam_channel::Receiver<nml_app::Event>,
	/// The pages the apps were last told.
	app_pages: Option<Arc<Vec<nml_lua::PageInfo>>>,
}

/// What the server knows of an open document, from its last compilation.
struct Analysis {
	source: Arc<Source>,
	/// The document's path in the workspace.
	path: String,
	/// Its reference key: `nml.reference_key`, or its basename.
	key: String,
	tree: Vec<nml_grammar::Node>,
	document: nml_document::Document,
	exports: Vec<nml_document::Export>,
	/// The diagnostics of its last compilation, for code actions.
	diagnostics: Vec<Diagnostic>,
	/// The document's grammar, if its prologue extended the base one.
	language: Option<Arc<Language>>,
	/// The names the Lua of each imported module exports, by module file.
	module_exports: std::collections::BTreeMap<String, Vec<String>>,
	/// The variables it sets and imports.
	variables: HashMap<String, nml_lang::Variable>,
	/// The modules it imports, by namespace: `("wiki", "std.wiki")`.
	modules: Vec<(String, String)>,
	/// The variables they declare.
	declarations: Vec<nml_lang::Declaration>,
	/// The includer it was analysed in, for an included file.
	context: Option<IncludeContext>,
	/// Its `:run` blocks.
	runs: Vec<nml_lang::RunBlock>,
	/// The files its page shows, such as images.
	assets: Vec<nml_document::Asset>,
}

/// An includer an included file is analysed in.
struct IncludeContext {
	url: Url,
	/// Its path in the workspace.
	path: String,
	tree: Vec<nml_grammar::Node>,
	module_exports: std::collections::BTreeMap<String, Vec<String>>,
}

impl Server {
	fn new(connection: Connection, root: Option<PathBuf>, luals: Option<PathBuf>) -> Self {
		let root = root.and_then(|root| root.canonicalize().ok());
		let config = read_config(root.as_deref());
		let (run_sender, run_receiver) = crossbeam_channel::unbounded();
		let (image_sender, image_receiver) = crossbeam_channel::unbounded();
		let (app_sender, app_receiver) = crossbeam_channel::unbounded();
		let mut server = Self {
			connection,
			root,
			config,
			language: nml_build::language(),
			localizer: Localizer::from_env(),
			buffers: HashMap::new(),
			built: BTreeSet::new(),
			analyses: HashMap::new(),
			contexts: HashMap::new(),
			luals: None,
			luals_program: luals,
			luals_restarted: false,
			forwarded: HashMap::new(),
			lua_documents: HashMap::new(),
			nml_diagnostics: HashMap::new(),
			lua_diagnostics: HashMap::new(),
			snippets: false,
			preview: None,
			screen_preview: None,
			running: HashMap::new(),
			run_sender,
			run_receiver,
			drawing: std::collections::HashSet::new(),
			image_errors: HashMap::new(),
			image_sender,
			image_receiver,
			code_lens_refresh: false,
			show_document: false,
			requests: 0,
			config_mtime: None,
			spell: None,
			spell_version: 0,
			spell_segments: HashMap::new(),
			spell_diagnostics: HashMap::new(),
			apps: std::collections::BTreeMap::new(),
			app_sender,
			app_receiver,
			app_pages: None,
		};
		server.config_mtime = server.config_modified();
		// Editors open the modules that come with NML from there.
		if let (Some(root), Some(_)) = (&server.root, &server.config)
			&& let Err(error) = nml_lua::write_std(root)
		{
			let message = format!("cannot write {}: {error}", nml_lua::STD_DIR);
			server.show_message(lsp_types::MessageType::WARNING, message);
		}
		server.start_luals();
		server.start_spell();
		server.start_apps();
		server
	}

	/// Starts LuaLS, if there is one and a workspace. Without it, Lua in documents gets
	/// NML's diagnostics only. The client is told if it fails to start.
	fn start_luals(&mut self) {
		let (Some(program), Some(root)) = (&self.luals_program, &self.root) else {
			return;
		};
		match luals::LuaLs::start(program, root) {
			Ok(luals) => self.luals = Some(luals),
			Err(error) => {
				let message = format!("LuaLS ({}) did not start: {error}", program.display());
				self.show_message(lsp_types::MessageType::WARNING, message);
			}
		}
	}

	/// LuaLS stopped: the requests it had are answered with no result, and it is started
	/// again with the open documents, once. The client is told if it stops again.
	fn luals_stopped(&mut self) -> Result<()> {
		self.luals = None;
		self.drop_forwarded()?;
		self.lua_diagnostics.clear();
		if self.luals_restarted {
			let message = "LuaLS stopped: Lua in documents gets NML's diagnostics only".into();
			self.show_message(lsp_types::MessageType::WARNING, message);
			return Ok(());
		}
		self.luals_restarted = true;
		self.start_luals();
		if let Some(luals) = &mut self.luals {
			for (url, document) in &self.lua_documents {
				let _ = luals.sync(url, &document.content);
			}
		}
		Ok(())
	}

	fn show_message(&self, typ: lsp_types::MessageType, message: String) {
		let params = lsp_types::ShowMessageParams { typ, message };
		let notification = Notification::new("window/showMessage".into(), params);
		let _ = self.connection.sender.send(notification.into());
	}

	fn run(&mut self) -> Result<()> {
		loop {
			let lua = match &self.luals {
				Some(luals) => luals.receiver.clone(),
				None => crossbeam_channel::never(),
			};
			let spell = match &self.spell {
				Some(worker) => worker.done.clone(),
				None => crossbeam_channel::never(),
			};
			let message = crossbeam_channel::select! {
				recv(self.connection.receiver) -> message => match message {
					Ok(message) => message,
					Err(_) => return Ok(()),
				},
				recv(self.run_receiver.clone()) -> done => {
					if let Ok(done) = done {
						self.run_done(done)?;
					}
					continue;
				}
				recv(self.image_receiver.clone()) -> done => {
					if let Ok(done) = done {
						self.image_done(done)?;
					}
					continue;
				}
				recv(self.app_receiver.clone()) -> event => {
					if let Ok(event) = event {
						self.app_event(event);
					}
					continue;
				}
				recv(spell) -> done => {
					if let Ok(done) = done {
						self.spell_done(done)?;
					}
					continue;
				}
				recv(lua) -> message => {
					match message {
						Ok(message) => self.lua_message(message)?,
						Err(_) => self.luals_stopped()?,
					}
					continue;
				}
			};
			match message {
				Message::Request(request) => {
					if self.connection.handle_shutdown(&request)? {
						return Ok(());
					}
					// Answered when LuaLS answers.
					if self.forward(&request)? {
						continue;
					}
					let id = request.id.clone();
					let response = match self.request(request) {
						Ok(result) => Response::new_ok(id, result),
						Err(error) => Response::new_err(
							id,
							lsp_server::ErrorCode::InternalError as i32,
							error.to_string(),
						),
					};
					self.connection.sender.send(response.into())?;
				}
				Message::Notification(notification) => self.notification(notification)?,
				Message::Response(_) => {}
			}
		}
	}

	fn request(&mut self, request: lsp_server::Request) -> Result<serde_json::Value> {
		match request.method.as_str() {
			// Only Lua has these, from LuaLS.
			Rename::METHOD => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.rename(params)?)?)
			}
			lsp_types::request::WillRenameFiles::METHOD => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.will_rename_files(params)?)?)
			}
			SignatureHelpRequest::METHOD
			| DocumentHighlightRequest::METHOD
			| DocumentSymbolRequest::METHOD => Ok(serde_json::Value::Null),
			SemanticTokensFullRequest::METHOD => {
				let params: SemanticTokensParams = serde_json::from_value(request.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				let data = match self.analyses.get(&url) {
					Some(analysis) => semantic::tokens(&analysis.tree, &url),
					None => Vec::new(),
				};
				let tokens = SemanticTokens {
					result_id: None,
					data: semantic::encode(&data),
				};
				Ok(serde_json::to_value(tokens)?)
			}
			HoverRequest::METHOD => {
				let params: HoverParams = serde_json::from_value(request.params)?;
				let position = params.text_document_position_params;
				Ok(serde_json::to_value(self.hover(&position)?)?)
			}
			GotoDefinition::METHOD => {
				let params: GotoDefinitionParams = serde_json::from_value(request.params)?;
				let position = params.text_document_position_params;
				let location = self.definition(&position)?;
				Ok(serde_json::to_value(
					location.map(GotoDefinitionResponse::Scalar),
				)?)
			}
			References::METHOD => {
				let params: ReferenceParams = serde_json::from_value(request.params)?;
				let declaration = params.context.include_declaration;
				Ok(serde_json::to_value(self.references(
					&params.text_document_position,
					declaration,
				)?)?)
			}
			Completion::METHOD => {
				let params: CompletionParams = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.completion(&params)?)?)
			}
			InlayHintRequest::METHOD => {
				let params: lsp_types::InlayHintParams = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.inlay_hints(&params)?)?)
			}
			display::CONCEAL => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.conceal(params)?)?)
			}
			images::IMAGES => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.images(params)?)?)
			}
			search::SEARCH => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.search(params)?)?)
			}
			views::APPS => Ok(serde_json::to_value(self.app_list())?),
			views::FIELD => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.set_field(params)?)?)
			}
			views::FIELD_COMPLETE => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.complete_field(params)?)?)
			}
			views::SUBMIT => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.submit(params)?)?)
			}
			views::ACTION => {
				let params = serde_json::from_value(request.params)?;
				self.run_action(params)?;
				Ok(serde_json::Value::Null)
			}
			views::VIEW => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.view_screen(params)?)?)
			}
			screen::PREVIEW => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.preview_screen(params)?)?)
			}
			display::STYLE => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.style(params)?)?)
			}
			lua::CODE_RANGE => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.code_ranges(params)?)?)
			}
			lua::LUA_DOCUMENT => {
				let params = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.lua_document(params)?)?)
			}
			agenda::AGENDA => Ok(serde_json::to_value(self.agenda()?)?),
			INCLUDE_CONTEXTS => {
				let params: lua::LuaParams = serde_json::from_value(request.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				let path = self.workspace_path(&url).unwrap_or_default();
				Ok(serde_json::json!({
					"current": self.include_context(&path),
					"candidates": self.includers(&path),
				}))
			}
			ExecuteCommand::METHOD => {
				let params: ExecuteCommandParams = serde_json::from_value(request.params)?;
				if params.command == agenda::TOGGLE_TASK_COMMAND {
					self.toggle_task(&params.arguments)?;
					return Ok(serde_json::Value::Null);
				}
				if params.command == spell::ADD_WORD_COMMAND {
					self.add_word(&params.arguments)?;
					return Ok(serde_json::Value::Null);
				}
				if params.command == TANGLE_COMMAND {
					let Some(root) = &self.root else {
						return Err("tangling needs a workspace with an `nml.toml`".into());
					};
					let report = nml_build::tangle(root)?;
					if let Some(diagnostic) = report.diagnostics.first() {
						return Err(self.localizer.title(&diagnostic.kind).into());
					}
					let message = format!(
						"{} file(s) tangled, {} unchanged",
						report.written.len(),
						report.unchanged.len()
					);
					self.show_message(lsp_types::MessageType::INFO, message);
					return Ok(serde_json::json!({
						"written": report.written,
						"unchanged": report.unchanged,
					}));
				}
				if structure::COMMANDS.contains(&params.command.as_str()) {
					self.structure_command(&params.command, &params.arguments)?;
					return Ok(serde_json::Value::Null);
				}
				if params.command == runs::RUN_OUTPUT_COMMAND {
					return self.run_output(&params.arguments);
				}
				if params.command == runs::SHOW_RUN_OUTPUT_COMMAND {
					self.show_run_output(&params.arguments)?;
					return Ok(serde_json::Value::Null);
				}
				if matches!(
					params.command.as_str(),
					runs::RUN_COMMAND | runs::RUN_ALL_COMMAND
				) {
					self.run_command(&params.command, &params.arguments)?;
					return Ok(serde_json::Value::Null);
				}
				if params.command == PREVIEW_COMMAND {
					return Ok(serde_json::Value::String(self.preview(&params.arguments)?));
				}
				if params.command != INCLUDE_CONTEXT_COMMAND {
					return Err(format!("unknown command `{}`", params.command).into());
				}
				let [file, includer] = params.arguments.as_slice() else {
					return Err(
						"`nml.includeContext` takes a document URI and an includer path".into(),
					);
				};
				let (Some(file), Some(includer)) = (file.as_str(), includer.as_str()) else {
					return Err("`nml.includeContext` takes two strings".into());
				};
				let url = Url::parse(file)?;
				let path = self.workspace_path(&url).unwrap_or_default();
				self.contexts.insert(path, includer.to_string());
				self.diagnose(&url)?;
				Ok(serde_json::Value::Null)
			}
			lsp_types::request::Formatting::METHOD => {
				let params: lsp_types::DocumentFormattingParams =
					serde_json::from_value(request.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				Ok(serde_json::to_value(self.table_edits(&url, None)?)?)
			}
			lsp_types::request::RangeFormatting::METHOD => {
				let params: lsp_types::DocumentRangeFormattingParams =
					serde_json::from_value(request.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				Ok(serde_json::to_value(
					self.table_edits(&url, Some(params.range))?,
				)?)
			}
			lsp_types::request::FoldingRangeRequest::METHOD => {
				let params: lsp_types::FoldingRangeParams = serde_json::from_value(request.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				Ok(serde_json::to_value(self.folding_ranges(&url)?)?)
			}
			lsp_types::request::WorkspaceSymbolRequest::METHOD => {
				let params: lsp_types::WorkspaceSymbolParams =
					serde_json::from_value(request.params)?;
				let symbols = self.workspace_symbols(&params.query)?;
				Ok(serde_json::to_value(
					lsp_types::WorkspaceSymbolResponse::Flat(symbols),
				)?)
			}
			lsp_types::request::CodeLensRequest::METHOD => {
				let params: lsp_types::CodeLensParams = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.code_lenses(&params)?)?)
			}
			CodeActionRequest::METHOD => {
				let params: CodeActionParams = serde_json::from_value(request.params)?;
				Ok(serde_json::to_value(self.code_actions(&params)?)?)
			}
			method => Err(format!("unsupported request `{method}`").into()),
		}
	}

	fn notification(&mut self, notification: Notification) -> Result<()> {
		match notification.method.as_str() {
			DidOpenTextDocument::METHOD => {
				let params: DidOpenTextDocumentParams =
					serde_json::from_value(notification.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				self.buffers.insert(url.clone(), params.text_document.text);
				self.preview_edited();
				self.diagnose(&url)?;
			}
			DidChangeTextDocument::METHOD => {
				let params: DidChangeTextDocumentParams =
					serde_json::from_value(notification.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				// Full synchronization: the last change is the whole document.
				if let Some(change) = params.content_changes.into_iter().last() {
					self.buffers.insert(url.clone(), change.text);
				}
				self.preview_edited();
				self.diagnose(&url)?;
			}
			DidCloseTextDocument::METHOD => {
				let params: DidCloseTextDocumentParams =
					serde_json::from_value(notification.params)?;
				let url = Url::parse(params.text_document.uri.as_str())?;
				self.buffers.remove(&url);
				self.analyses.remove(&url);
				self.lua_documents.remove(&url);
				self.lua_diagnostics.remove(&url);
				self.spell_segments.remove(&url);
				self.spell_diagnostics.remove(&url);
				// A LuaLS that stopped is noticed through its messages.
				if let Some(luals) = &mut self.luals {
					let _ = luals.close(&url);
				}
				self.preview_edited();
			}
			CURSOR => {
				let params: TextDocumentPositionParams =
					serde_json::from_value(notification.params)?;
				self.cursor(&params);
			}
			DidSaveTextDocument::METHOD => {
				self.build()?;
				if let Some(preview) = &self.preview {
					preview.saved();
				}
				if let Some(preview) = &mut self.screen_preview {
					// An invalid configuration is reported by the build.
					let _ = preview.reload_config();
				}
			}
			_ => {}
		}
		Ok(())
	}

	/// The path of a file in the workspace, with `/` separators.
	pub(crate) fn workspace_path(&self, url: &Url) -> Option<String> {
		let path = url.to_file_path().ok()?;
		let relative = path.strip_prefix(self.root.as_ref()?).ok()?;
		let parts: Vec<_> = relative
			.components()
			.map(|c| c.as_os_str().to_string_lossy())
			.collect();
		Some(parts.join("/"))
	}

	/// The open documents' content, by workspace path.
	fn overlay(&self) -> HashMap<String, String> {
		self.buffers
			.iter()
			.filter_map(|(url, text)| Some((self.workspace_path(url)?, text.clone())))
			.collect()
	}

	/// Starts the live preview if it is not running, and returns the URL of the page at
	/// `arguments[0]` (a URI), or of the workspace's index without one.
	fn preview(&mut self, arguments: &[serde_json::Value]) -> Result<String> {
		let Some(root) = self.root.clone() else {
			return Err("the preview needs a workspace with an `nml.toml`".into());
		};
		if self.preview.is_none() {
			// The index has every page.
			self.build()?;
			let preview = nml_preview::PreviewServer::start(&root)
				.map_err(|error| format!("the preview did not start: {error}"))?;
			preview.edited(self.overlay());
			self.preview = Some(preview);
		}
		let preview = self.preview.as_ref().unwrap();
		let Some(argument) = arguments.first() else {
			return Ok(format!("http://{}/", preview.address()));
		};
		let uri = argument
			.as_str()
			.ok_or("`nml.preview` takes the URI of a page")?;
		let url = Url::parse(uri)?;
		let path = self
			.workspace_path(&url)
			.ok_or_else(|| format!("`{uri}` is not in the workspace"))?;
		preview.page_url(&path).ok_or_else(|| {
			format!("`{path}` is not a page of the workspace, or it does not build yet").into()
		})
	}

	/// Tells the preview where the cursor is, in an open document.
	fn cursor(&self, params: &TextDocumentPositionParams) {
		let Some(preview) = &self.preview else {
			return;
		};
		let Ok(url) = Url::parse(params.text_document.uri.as_str()) else {
			return;
		};
		let Some(analysis) = self.analyses.get(&url) else {
			return;
		};
		let position = nml_source::Position::new(
			params.position.line as usize,
			params.position.character as usize,
		);
		if let Some(offset) = analysis.source.offset(position, Encoding::Utf16) {
			preview.cursor(&analysis.path, offset);
		}
	}

	/// Tells the preview the open documents changed.
	fn preview_edited(&self) {
		if let Some(preview) = &self.preview {
			preview.edited(self.overlay());
		}
	}

	/// Finds the workspace's files and modules, with the open documents' content.
	fn resolver(&self) -> WorkspaceResolver {
		let overlay = self.overlay();
		let root = self.root.clone().unwrap_or_else(|| PathBuf::from("/"));
		let Some(config) = &self.config else {
			return WorkspaceResolver::new(root, Vec::new()).with_overlay(overlay);
		};
		let runs = nml_build::run_cache(&root, config);
		// Blocks run only on request.
		WorkspaceResolver::new(root, config.modules.clone())
			.with_overlay(overlay)
			.with_runs(config.runners.clone(), runs, false)
			.with_task_states(config.agenda.clone())
			.with_prelude(config)
	}

	/// Compiles an open document from its buffer, with the other open documents as an
	/// overlay, and publishes its diagnostics. The database is not written.
	fn diagnose(&mut self, url: &Url) -> Result<()> {
		self.reload_config_if_changed();
		let Some(text) = self.buffers.get(url) else {
			return Ok(());
		};
		let path = self.workspace_path(url).unwrap_or_else(|| {
			url.path_segments()
				.and_then(|mut segments| segments.next_back())
				.unwrap_or("document.nml")
				.to_string()
		});
		let resolver = self.resolver();
		let source = Arc::new(Source::new(url.clone(), text.clone(), 0));
		let mut compiled = nml_lang::compile(
			&self.language,
			source.clone(),
			&path,
			Arc::new(resolver.clone()),
		);

		// An included file is analysed as part of an includer: it sees its grammar and
		// context, and its diagnostics are those of that includer, in this file.
		let mut include_context = None;
		if let Some(includer) = self.include_context(&path)
			&& let Some(includer_source) = self.file(&includer)
		{
			let context = nml_lang::compile(
				&self.language,
				includer_source.clone(),
				&includer,
				Arc::new(resolver),
			);
			if let Some(language) = &context.language {
				compiled.tree = nml_grammar::parse(language.rules(), source.clone()).nodes;
				compiled.language = Some(language.clone());
			}
			compiled.diagnostics = context.diagnostics;
			include_context = Some(IncludeContext {
				url: includer_source.location().clone(),
				path: includer,
				tree: context.tree,
				module_exports: context.module_exports,
			});
		}
		let basename = path.rsplit('/').next().unwrap_or(&path);
		let key = compiled.unit.reference_key.clone().unwrap_or_else(|| {
			basename
				.strip_suffix(".nml")
				.unwrap_or(basename)
				.to_string()
		});
		self.analyses.insert(
			url.clone(),
			Analysis {
				source,
				path: path.clone(),
				key,
				tree: compiled.tree.clone(),
				document: compiled.unit.document.clone(),
				exports: compiled.unit.exports.clone(),
				diagnostics: compiled.diagnostics.clone(),
				language: compiled.language.clone(),
				module_exports: compiled.module_exports.clone(),
				variables: compiled.variables.clone(),
				modules: compiled.modules.clone(),
				declarations: compiled.declarations.clone(),
				context: include_context,
				runs: compiled.runs.clone(),
				assets: compiled.unit.assets.clone(),
			},
		);

		// The Lua of the document, for LuaLS.
		let lua = self.lua_document_of(url);
		if let Some(luals) = &mut self.luals {
			let _ = luals.sync(url, &lua.content);
		}
		self.lua_documents.insert(url.clone(), lua);

		// Diagnostics located in other files (an included file) are reported with them.
		let diagnostics = compiled
			.diagnostics
			.iter()
			.filter(|diagnostic| convert::file(diagnostic) == *url)
			.map(|diagnostic| convert::diagnostic(diagnostic, &self.localizer))
			.collect();
		self.nml_diagnostics.insert(url.clone(), diagnostics);
		self.check_spelling(url);
		self.publish_document(url)
	}

	/// Publishes the diagnostics of a document: NML's, and LuaLS's for its Lua.
	fn publish_document(&self, url: &Url) -> Result<()> {
		let mut diagnostics = self.nml_diagnostics.get(url).cloned().unwrap_or_default();
		diagnostics.extend(self.lua_diagnostics.get(url).cloned().unwrap_or_default());
		diagnostics.extend(self.spell_lsp_diagnostics(url));
		self.publish(url, diagnostics)
	}

	/// The files that include the file at `path`, from the index.
	fn includers(&self, path: &str) -> Vec<String> {
		self.index()
			.and_then(|index| index.dependents(&Dependency::Include(path.into())).ok())
			.unwrap_or_default()
	}

	/// The includer a file is analysed in: the one chosen for it, or the first that includes
	/// it. Pages, and files that nothing includes, are analysed on their own.
	fn include_context(&self, path: &str) -> Option<String> {
		if self.config.as_ref()?.is_page(std::path::Path::new(path)) {
			return None;
		}
		match self.contexts.get(path) {
			Some(chosen) => Some(chosen.clone()),
			None => self.includers(path).into_iter().next(),
		}
	}

	/// Runs the build stages without writing outputs, and publishes the diagnostics of every
	/// file. Files that had diagnostics and have none now are cleared.
	fn build(&mut self) -> Result<()> {
		let Some(root) = self.root.clone() else {
			return Ok(());
		};
		let report = match nml_build::build_with(
			&root,
			BuildOptions {
				write: false,
				run: false,
			},
		) {
			Ok(report) => report,
			// No workspace: open documents are still diagnosed on their own.
			Err(_) => return Ok(()),
		};
		let mut by_file: HashMap<Url, Vec<&Diagnostic>> = HashMap::new();
		for diagnostic in &report.diagnostics {
			by_file
				.entry(convert::file(diagnostic))
				.or_default()
				.push(diagnostic);
		}
		let previous = std::mem::take(&mut self.built);
		// LuaLS's and the checker's diagnostics of open documents are kept.
		let lua = |url: &Url| {
			let mut kept = self.lua_diagnostics.get(url).cloned().unwrap_or_default();
			kept.extend(self.spell_lsp_diagnostics(url));
			kept
		};
		for url in previous.difference(&by_file.keys().cloned().collect()) {
			self.publish(url, lua(url))?;
		}
		let mut built = BTreeSet::new();
		for (url, diagnostics) in by_file {
			let mut diagnostics: Vec<_> = diagnostics
				.into_iter()
				.map(|diagnostic| convert::diagnostic(diagnostic, &self.localizer))
				.collect();
			diagnostics.extend(lua(&url));
			self.publish(&url, diagnostics)?;
			built.insert(url);
		}
		self.built = built;
		self.send_pages();
		Ok(())
	}

	fn publish(&self, url: &Url, diagnostics: Vec<lsp_types::Diagnostic>) -> Result<()> {
		let params = PublishDiagnosticsParams {
			uri: Uri::from_str(url.as_str())?,
			diagnostics,
			version: None,
		};
		let notification = Notification::new(PublishDiagnostics::METHOD.into(), params);
		self.connection.sender.send(notification.into())?;
		Ok(())
	}
}

/// The workspace's `nml.toml`, if it has a valid one.
fn read_config(root: Option<&std::path::Path>) -> Option<Config> {
	let path = root?.join(CONFIG_FILE);
	let content = std::fs::read_to_string(&path).ok()?;
	let url = Url::from_file_path(&path).ok()?;
	Config::parse(Arc::new(Source::new(url, content, 0))).ok()
}

#[cfg(test)]
mod tests;
