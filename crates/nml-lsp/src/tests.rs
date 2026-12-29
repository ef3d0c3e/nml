use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::thread::JoinHandle;
use std::time::Duration;

use lsp_server::Request;
use lsp_server::RequestId;
use lsp_types::DidChangeTextDocumentParams;
use lsp_types::DidOpenTextDocumentParams;
use lsp_types::DidSaveTextDocumentParams;
use lsp_types::NumberOrString;
use lsp_types::TextDocumentContentChangeEvent;
use lsp_types::TextDocumentIdentifier;
use lsp_types::TextDocumentItem;
use lsp_types::VersionedTextDocumentIdentifier;
use lsp_types::WorkspaceFolder;
use lsp_types::notification::Exit;
use lsp_types::notification::Initialized;

use super::*;

/// A client talking to a server in a thread.
struct Client {
	connection: Connection,
	server: Option<JoinHandle<()>>,
	/// Notifications received while waiting for a response.
	pending: std::cell::RefCell<std::collections::VecDeque<Message>>,
}

impl Client {
	fn start(root: Option<&Path>) -> Self {
		Self::start_with(root, serde_json::json!({ "luals": false }))
	}

	fn start_with(root: Option<&Path>, options: serde_json::Value) -> Self {
		let capabilities = serde_json::json!({
			"textDocument": { "completion": { "completionItem": { "snippetSupport": true } } },
		});
		Self::start_full(root, options, capabilities)
	}

	fn start_full(
		root: Option<&Path>,
		options: serde_json::Value,
		capabilities: serde_json::Value,
	) -> Self {
		let (server, connection) = Connection::memory();
		let server = std::thread::spawn(move || run(server).unwrap());
		let client = Self {
			connection,
			server: Some(server),
			pending: Default::default(),
		};
		let params = InitializeParams {
			workspace_folders: root.map(|root| {
				vec![WorkspaceFolder {
					uri: Uri::from_str(Url::from_file_path(root).unwrap().as_str()).unwrap(),
					name: "test".into(),
				}]
			}),
			initialization_options: Some(options),
			capabilities: serde_json::from_value(capabilities).unwrap(),
			..InitializeParams::default()
		};
		client.request("initialize", serde_json::to_value(params).unwrap());
		client.notify::<Initialized>(serde_json::json!({}));
		client
	}

	fn request(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
		let id = RequestId::from(1);
		let request = Request::new(id.clone(), method.into(), params);
		self.connection.sender.send(request.into()).unwrap();
		loop {
			match self.receive() {
				Message::Response(response) if response.id == id => {
					return response.response_result.expect("the request succeeds");
				}
				Message::Notification(notification) => {
					self.pending.borrow_mut().push_back(notification.into());
				}
				// Requests of the server, such as `window/showDocument`.
				Message::Request(request) => {
					self.pending.borrow_mut().push_back(request.into());
				}
				_ => {}
			}
		}
	}

	/// A request that fails: its error message.
	fn request_error(&self, method: &str, params: serde_json::Value) -> String {
		let id = RequestId::from(2);
		let request = Request::new(id.clone(), method.into(), params);
		self.connection.sender.send(request.into()).unwrap();
		loop {
			match self.receive() {
				Message::Response(response) if response.id == id => {
					return response
						.response_result
						.expect_err("the request fails")
						.message;
				}
				Message::Notification(notification) => {
					self.pending.borrow_mut().push_back(notification.into());
				}
				// Requests of the server, such as `window/showDocument`.
				Message::Request(request) => {
					self.pending.borrow_mut().push_back(request.into());
				}
				_ => {}
			}
		}
	}

	fn notify<N: lsp_types::notification::Notification>(&self, params: impl serde::Serialize) {
		let notification = Notification::new(N::METHOD.into(), params);
		self.connection.sender.send(notification.into()).unwrap();
	}

	fn receive(&self) -> Message {
		self.connection
			.receiver
			.recv_timeout(Duration::from_secs(10))
			.expect("the server answers")
	}

	/// The next request of the server with this method, among what it sent.
	fn server_request(&self, method: &str) -> Request {
		loop {
			let message = self.pending.borrow_mut().pop_front();
			let message = message.unwrap_or_else(|| self.receive());
			if let Message::Request(request) = message
				&& request.method == method
			{
				return request;
			}
		}
	}

	/// The next diagnostics the server publishes.
	fn diagnostics(&self) -> PublishDiagnosticsParams {
		loop {
			let message = self.pending.borrow_mut().pop_front();
			let message = message.unwrap_or_else(|| self.receive());
			if let Message::Notification(notification) = message
				&& notification.method == PublishDiagnostics::METHOD
			{
				return serde_json::from_value(notification.params).unwrap();
			}
		}
	}

	fn open(&self, url: &Url, text: &str) {
		self.notify::<DidOpenTextDocument>(DidOpenTextDocumentParams {
			text_document: TextDocumentItem::new(uri(url), "nml".into(), 0, text.into()),
		});
	}

	fn change(&self, url: &Url, text: &str) {
		self.notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
			text_document: VersionedTextDocumentIdentifier::new(uri(url), 1),
			content_changes: vec![TextDocumentContentChangeEvent {
				range: None,
				range_length: None,
				text: text.into(),
			}],
		});
	}

	fn save(&self, url: &Url) {
		self.notify::<DidSaveTextDocument>(DidSaveTextDocumentParams {
			text_document: TextDocumentIdentifier::new(uri(url)),
			text: None,
		});
	}
}

impl Drop for Client {
	fn drop(&mut self) {
		self.request("shutdown", serde_json::Value::Null);
		self.notify::<Exit>(serde_json::Value::Null);
		self.server.take().unwrap().join().unwrap();
	}
}

fn uri(url: &Url) -> Uri {
	Uri::from_str(url.as_str()).unwrap()
}

/// A temporary workspace, removed when dropped.
struct Workspace(PathBuf);

impl Drop for Workspace {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

impl Workspace {
	fn new(name: &str, files: &[(&str, &str)]) -> Self {
		let dir = std::env::temp_dir().join(format!("nml-lsp-{name}-{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		fs::create_dir_all(&dir).unwrap();
		let dir = dir.canonicalize().unwrap();
		for (path, content) in files {
			let path = dir.join(path);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}
		Self(dir)
	}

	fn url(&self, path: &str) -> Url {
		Url::from_file_path(self.0.join(path)).unwrap()
	}
}

fn position(line: u32, character: u32) -> lsp_types::Position {
	lsp_types::Position::new(line, character)
}

#[test]
fn diagnostics_follow_the_buffer() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(&url, "é **bold\n");
	let published = client.diagnostics();
	assert_eq!(published.uri.as_str(), url.as_str());
	let [diagnostic] = published.diagnostics.as_slice() else {
		panic!("{:?}", published.diagnostics)
	};
	assert_eq!(
		diagnostic.code,
		Some(NumberOrString::String("NML1001".into()))
	);
	// `é` is one UTF-16 unit: the opener is at columns 2 to 4.
	assert_eq!(diagnostic.range.start, position(0, 2));
	assert_eq!(diagnostic.range.end, position(0, 4));
	assert_eq!(diagnostic.message, "expected `**`: bold opened here");
	let related = diagnostic.related_information.as_ref().unwrap();
	assert_eq!(related[0].message, "ended here without `**`");
	assert_eq!(related[0].location.range.start, position(0, 8));

	client.change(&url, "é **bold**\n");
	assert!(client.diagnostics().diagnostics.is_empty());
}

#[test]
fn diagnostics_in_lua_map_to_the_file() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(&url, ":lua\n```\nlocal x = 1\nlocal y = nil + x\n```\n");
	let published = client.diagnostics();
	let diagnostic = &published.diagnostics[0];
	assert_eq!(
		diagnostic.code,
		Some(NumberOrString::String("NML4001".into()))
	);
	assert_eq!(diagnostic.range.start, position(3, 0));
	assert_eq!(diagnostic.range.end, position(3, 17));
}

#[test]
fn unsaved_buffers_are_an_overlay() {
	let workspace = Workspace::new(
		"overlay",
		&[
			("nml.toml", ""),
			("data.txt", "on disk\n"),
			(
				"a.nml",
				":lua`assert(nml.read('data.txt') == 'on disk\\n', 'changed') and nil`\n",
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	client.open(
		&workspace.url("a.nml"),
		&fs::read_to_string(workspace.0.join("a.nml")).unwrap(),
	);
	assert!(client.diagnostics().diagnostics.is_empty());

	// The data file is open and edited, but not saved.
	client.open(&workspace.url("data.txt"), "in memory\n");
	client.diagnostics();
	client.change(
		&workspace.url("a.nml"),
		&fs::read_to_string(workspace.0.join("a.nml")).unwrap(),
	);
	let published = client.diagnostics();
	assert_eq!(published.diagnostics[0].message, "changed");
}

#[test]
fn saving_builds_the_workspace() {
	let workspace = Workspace::new(
		"save",
		&[
			("nml.toml", ""),
			("a.nml", "[[#missing]]\n"),
			("b.nml", "# B\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	client.save(&workspace.url("a.nml"));
	let published = client.diagnostics();
	assert_eq!(published.uri.as_str(), workspace.url("a.nml").as_str());
	assert_eq!(
		published.diagnostics[0].code,
		Some(NumberOrString::String("NML3001".into()))
	);
	// The server builds without writing pages, but keeps the index.
	assert!(!workspace.0.join("public").exists());
	assert!(workspace.0.join(".nml/index.db").exists());

	// Fixed in another file: the diagnostics of `a` are cleared.
	fs::write(workspace.0.join("b.nml"), "# B {#missing}\n").unwrap();
	client.save(&workspace.url("b.nml"));
	let published = client.diagnostics();
	assert_eq!(published.uri.as_str(), workspace.url("a.nml").as_str());
	assert!(published.diagnostics.is_empty());
}

/// Semantic tokens as (line, column, length, type name).
fn decode(tokens: &[lsp_types::SemanticToken]) -> Vec<(u32, u32, u32, String)> {
	let legend = semantic::legend();
	let mut out = Vec::new();
	let (mut line, mut column) = (0, 0);
	for token in tokens {
		line += token.delta_line;
		column = if token.delta_line == 0 {
			column + token.delta_start
		} else {
			token.delta_start
		};
		let kind = legend.token_types[token.token_type as usize]
			.as_str()
			.to_string();
		out.push((line, column, token.length, kind));
	}
	out
}

#[test]
fn semantic_tokens() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(&url, "## Title {#top}\n> é **b**\n:lua`x = 1`\n");
	client.diagnostics();
	let result = client.request(
		SemanticTokensFullRequest::METHOD,
		serde_json::to_value(SemanticTokensParams {
			text_document: TextDocumentIdentifier::new(uri(&url)),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.unwrap(),
	);
	let tokens: SemanticTokens = serde_json::from_value(result).unwrap();
	assert_eq!(
		decode(&tokens.data),
		[
			(0, 0, 2, "operator".into()),
			(0, 11, 3, "variable".into()),
			(1, 0, 2, "operator".into()),
			// After `> é `: `é` is one UTF-16 unit.
			(1, 4, 2, "operator".into()),
			(1, 7, 2, "operator".into()),
			(2, 0, 4, "keyword".into()),
			(2, 4, 1, "operator".into()),
			(2, 10, 1, "operator".into()),
		]
	);
}

fn at(url: &Url, line: u32, character: u32) -> lsp_types::TextDocumentPositionParams {
	lsp_types::TextDocumentPositionParams::new(
		TextDocumentIdentifier::new(uri(url)),
		position(line, character),
	)
}

/// A workspace for navigation; `name` keeps tests that run in parallel apart.
fn navigation_workspace(name: &str) -> Workspace {
	Workspace::new(
		name,
		&[
			(
				"nml.toml",
				"exclude = [\"parts/**\", \"modules/**\"]\n[[module]]\nname = \"std\"\nroot = \"modules/std\"\n",
			),
			(
				"index.nml",
				":import std.util\n# Home {#top}\nSee [[guide#install]], [[top]] and [[guide#]].\n:include parts/x\n",
			),
			(
				"docs/guide.nml",
				"# Guide\n## Install {#install}\nBack to [[index#top]].\n",
			),
			("other.nml", "Also [[#install]].\n"),
			("parts/x.nml", "x\n"),
			("modules/std/util.nml", "\n"),
		],
	)
}

#[test]
fn hover_shows_figures() {
	let workspace = Workspace::new(
		"hover-figures",
		&[
			("nml.toml", ""),
			("a.nml", ":figure #f Flower\n![](f.png)\n\nSee [[f]].\n"),
			("f.png", "png"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let a = workspace.url("a.nml");
	client.save(&a);
	client.open(&a, &fs::read_to_string(workspace.0.join("a.nml")).unwrap());
	client.diagnostics();
	let result = client.request(
		HoverRequest::METHOD,
		serde_json::to_value(lsp_types::HoverParams {
			text_document_position_params: at(&a, 3, 6),
			work_done_progress_params: Default::default(),
		})
		.unwrap(),
	);
	let hover: lsp_types::Hover = serde_json::from_value(result).unwrap();
	let lsp_types::HoverContents::Markup(markup) = hover.contents else {
		unreachable!()
	};
	assert_eq!(
		markup.value,
		format!(
			"**Flower**\n\n`f` in `a.nml`\n\n![Flower]({})",
			workspace.url("f.png")
		)
	);
}

#[test]
fn hover_and_definition() {
	let workspace = navigation_workspace("hover");
	let client = Client::start(Some(&workspace.0));
	let index = workspace.url("index.nml");
	// The server handles messages in order: the build is done before the next request.
	client.save(&index);
	client.open(
		&index,
		&fs::read_to_string(workspace.0.join("index.nml")).unwrap(),
	);
	client.diagnostics();

	let hover = |line, character| -> Option<lsp_types::Hover> {
		let result = client.request(
			HoverRequest::METHOD,
			serde_json::to_value(lsp_types::HoverParams {
				text_document_position_params: at(&index, line, character),
				work_done_progress_params: Default::default(),
			})
			.unwrap(),
		);
		serde_json::from_value(result).unwrap()
	};
	let text = |hover: lsp_types::Hover| match hover.contents {
		lsp_types::HoverContents::Markup(markup) => markup.value,
		_ => unreachable!(),
	};
	assert_eq!(
		text(hover(2, 8).unwrap()),
		"**Install**\n\n`install` in `docs/guide.nml`"
	);
	assert_eq!(
		text(hover(2, 26).unwrap()),
		"**Home**\n\n`top` in `index.nml`"
	);
	assert_eq!(text(hover(2, 38).unwrap()), "**Guide**\n\n`docs/guide.nml`");
	assert!(hover(1, 2).is_none());

	let definition = |line, character| -> Option<lsp_types::Location> {
		let result = client.request(
			GotoDefinition::METHOD,
			serde_json::to_value(lsp_types::GotoDefinitionParams {
				text_document_position_params: at(&index, line, character),
				work_done_progress_params: Default::default(),
				partial_result_params: Default::default(),
			})
			.unwrap(),
		);
		serde_json::from_value(result).unwrap()
	};
	let place = |location: lsp_types::Location| {
		(
			location.uri.as_str().to_string(),
			location.range.start,
			location.range.end,
		)
	};
	assert_eq!(
		place(definition(2, 8).unwrap()),
		(
			workspace.url("docs/guide.nml").to_string(),
			position(1, 13),
			position(1, 20)
		)
	);
	assert_eq!(
		place(definition(2, 26).unwrap()),
		(index.to_string(), position(1, 9), position(1, 12))
	);
	assert_eq!(
		place(definition(3, 12).unwrap()),
		(
			workspace.url("parts/x.nml").to_string(),
			position(0, 0),
			position(0, 0)
		)
	);
	assert_eq!(
		place(definition(0, 12).unwrap()),
		(
			workspace.url("modules/std/util.nml").to_string(),
			position(0, 0),
			position(0, 0)
		)
	);
}

#[test]
fn references() {
	let workspace = navigation_workspace("references");
	let client = Client::start(Some(&workspace.0));
	let guide = workspace.url("docs/guide.nml");
	client.save(&guide);
	client.open(
		&guide,
		&fs::read_to_string(workspace.0.join("docs/guide.nml")).unwrap(),
	);
	client.diagnostics();

	let references = |line, character, include_declaration| -> Vec<(String, u32)> {
		let result = client.request(
			References::METHOD,
			serde_json::to_value(lsp_types::ReferenceParams {
				text_document_position: at(&guide, line, character),
				context: lsp_types::ReferenceContext {
					include_declaration,
				},
				work_done_progress_params: Default::default(),
				partial_result_params: Default::default(),
			})
			.unwrap(),
		);
		let locations: Vec<lsp_types::Location> = serde_json::from_value(result).unwrap();
		locations
			.into_iter()
			.map(|l| {
				(
					l.uri.as_str().rsplit('/').next().unwrap().to_string(),
					l.range.start.line,
				)
			})
			.collect()
	};
	// On the declaration `{#install}`.
	assert_eq!(
		references(1, 14, true),
		[
			("guide.nml".to_string(), 1),
			("index.nml".into(), 2),
			("other.nml".into(), 0)
		]
	);
	assert_eq!(
		references(1, 14, false),
		[("index.nml".to_string(), 2), ("other.nml".into(), 0)]
	);
	// On a reference to `index#top`: the uses of `top`.
	assert_eq!(
		references(2, 12, false),
		[("guide.nml".to_string(), 2), ("index.nml".into(), 2)]
	);
}

#[test]
fn quick_fixes() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(&url, "x\n\nsome **bold\n");
	client.diagnostics();
	let actions = |line, character| -> Vec<lsp_types::CodeActionOrCommand> {
		let params = lsp_types::CodeActionParams {
			text_document: TextDocumentIdentifier::new(uri(&url)),
			range: lsp_types::Range::new(position(line, character), position(line, character)),
			context: Default::default(),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		};
		let result = client.request(
			CodeActionRequest::METHOD,
			serde_json::to_value(params).unwrap(),
		);
		serde_json::from_value(result).unwrap()
	};
	let found = actions(2, 6);
	let [lsp_types::CodeActionOrCommand::CodeAction(action)] = found.as_slice() else {
		panic!("{found:?}")
	};
	assert_eq!(action.title, "Escape the opening delimiter");
	// `Uri` keys, as the protocol defines them: see `Server::code_actions`.
	#[allow(clippy::mutable_key_type)]
	let changes = action.edit.as_ref().unwrap().changes.as_ref().unwrap();
	let edits = &changes[&uri(&url)];
	assert_eq!(edits[0].new_text, "\\*\\*");
	assert_eq!(
		edits[0].range,
		lsp_types::Range::new(position(2, 5), position(2, 7))
	);

	// Elsewhere, nothing.
	assert!(actions(0, 0).is_empty());
}

#[test]
fn completion() {
	let workspace = navigation_workspace("completion");
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("index.nml");
	client.save(&page);
	let complete = |text: &str| -> Vec<String> {
		client.change(&page, text);
		client.diagnostics();
		let line = text.lines().count() as u32 - 1;
		let character = text.lines().last().unwrap().encode_utf16().count() as u32;
		let params = lsp_types::CompletionParams {
			text_document_position: at(&page, line, character),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: None,
		};
		let result = client.request(Completion::METHOD, serde_json::to_value(params).unwrap());
		let items: Vec<lsp_types::CompletionItem> = serde_json::from_value(result).unwrap();
		items.into_iter().map(|item| item.label).collect()
	};
	client.open(&page, "");
	client.diagnostics();

	// Unit keys, and the page's own symbols.
	assert_eq!(
		complete("# Home {#top}\nSee [["),
		["top", "guide#", "index#", "other#"]
	);
	assert_eq!(complete("# Home {#top}\nSee [[gu"), ["guide#"]);
	assert_eq!(complete("# Home {#top}\nSee [[guide#"), ["install"]);
	// The page's own symbols first: its buffer may be newer than the index.
	assert_eq!(complete("# Home {#top}\nSee [[#"), ["top", "install"]);
	// Commands at the start of a line, roles elsewhere.
	assert_eq!(complete(":i"), [":import", ":include"]);
	assert_eq!(complete("x :l"), [":lua"]);
	assert_eq!(complete(":import st"), ["std.util"]);
}

/// Completes at a position of a document: the items.
fn complete_at(
	client: &Client,
	url: &Url,
	line: u32,
	character: u32,
) -> Vec<lsp_types::CompletionItem> {
	let params = lsp_types::CompletionParams {
		text_document_position: at(url, line, character),
		work_done_progress_params: Default::default(),
		partial_result_params: Default::default(),
		context: None,
	};
	let result = client.request(Completion::METHOD, serde_json::to_value(params).unwrap());
	serde_json::from_value(result).unwrap()
}

/// An item's inserted text, its format, and its documentation.
fn inserted(item: &lsp_types::CompletionItem) -> (String, bool, String) {
	let Some(lsp_types::CompletionTextEdit::Edit(edit)) = &item.text_edit else {
		panic!("{item:?}")
	};
	let snippet = item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET);
	let doc = match &item.documentation {
		Some(lsp_types::Documentation::MarkupContent(markup)) => markup.value.clone(),
		_ => String::new(),
	};
	(edit.new_text.clone(), snippet, doc)
}

#[test]
fn documented_completion() {
	let workspace = navigation_workspace("documented-completion");
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("index.nml");
	client.save(&page);
	let text = ":set name = **Bob**\n:set nml.output = home.html\n\n# Home {#top}\n:figure #f Flower\nx\n\nSee [[ and [[f]], hi %na and %nml.output%.\nco\n:fig\n[[#]]\n%nml.output%\n";
	client.open(&page, text);
	client.diagnostics();
	let item = |items: Vec<lsp_types::CompletionItem>, label: &str| {
		let item = items.iter().find(|item| item.label == label);
		inserted(item.unwrap_or_else(|| panic!("no {label} in {items:?}")))
	};

	// References: their label and title, closed unless `]]` follows.
	let (text, snippet, doc) = item(complete_at(&client, &page, 7, 6), "f");
	assert_eq!((text.as_str(), snippet), ("f]]", false));
	assert_eq!(doc, "**Figure 1**: Flower\n\nfigure `f` in `index.nml`");
	let (text, _, doc) = item(complete_at(&client, &page, 7, 6), "top");
	assert_eq!(text, "top]]");
	assert_eq!(doc, "**Home**\n\nheading `top` in `index.nml`");
	let (text, _, doc) = item(complete_at(&client, &page, 7, 6), "guide#");
	assert_eq!(text, "guide#");
	assert!(doc.contains("The page `docs/guide.nml`"), "{doc}");
	assert_eq!(item(complete_at(&client, &page, 7, 14), "f").0, "f");
	assert_eq!(item(complete_at(&client, &page, 10, 3), "f").0, "f");
	let (text, _, doc) = item(complete_at(&client, &page, 10, 3), "install");
	assert_eq!(text, "install");
	assert!(doc.contains("`install` in `guide`"), "{doc}");

	// Variables: their value, and where they are set; closed unless `%` follows.
	let items = complete_at(&client, &page, 7, 24);
	assert_eq!(items.len(), 1);
	let (text, snippet, doc) = inserted(&items[0]);
	assert_eq!((text.as_str(), snippet), ("name%", false));
	assert_eq!(items[0].detail.as_deref(), Some("**Bob**"));
	assert_eq!(
		doc,
		"**`%name%`**\n\n```nml\n**Bob**\n```\n\nSet in `index.nml`, line 1."
	);
	assert_eq!(
		item(complete_at(&client, &page, 11, 11), "nml.output").0,
		"nml.output"
	);

	// A word at the start of a line: snippets, documented.
	let items = complete_at(&client, &page, 8, 2);
	let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
	assert_eq!(labels, ["code block", "code role", "code span"]);
	let (text, snippet, doc) = inserted(&items[0]);
	assert_eq!(
		(text.as_str(), snippet),
		("```${1:language} ${2:Title}\n${0}\n```", true)
	);
	assert!(doc.starts_with("**Code block**"), "{doc}");
	// The detail is plain: editors show it as code.
	assert_eq!(items[0].detail.as_deref(), Some("Code block"));

	// Commands insert their snippet.
	let (text, snippet, doc) = item(complete_at(&client, &page, 9, 4), ":figure");
	assert_eq!(
		(text.as_str(), snippet),
		(":figure #${1:name} ${2:Caption}\n${0}", true)
	);
	assert!(doc.starts_with("**Figure**"), "{doc}");
}

#[test]
fn bracket_and_quote_completion() {
	let workspace = navigation_workspace("bracket-completion");
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("index.nml");
	client.save(&page);
	let text = ":figure #f Flower\nx\n\nSee [ and [f]].\n>\n>t\n";
	client.open(&page, text);
	client.diagnostics();
	let find = |items: &[lsp_types::CompletionItem], label: &str| {
		let item = items.iter().find(|item| item.label == label);
		item.unwrap_or_else(|| panic!("no {label} in {items:?}"))
			.clone()
	};
	let range = |item: &lsp_types::CompletionItem| match &item.text_edit {
		Some(lsp_types::CompletionTextEdit::Edit(edit)) => {
			(edit.range.start.character, edit.range.end.character)
		}
		_ => panic!("{item:?}"),
	};

	// A lone `[` becomes `[[`, the reference closed unless `]]` follows.
	let items = complete_at(&client, &page, 3, 5);
	let figure = find(&items, "f");
	assert_eq!(inserted(&figure).0, "[[f]]");
	assert_eq!(figure.filter_text.as_deref(), Some("[f"));
	assert_eq!(range(&figure), (4, 5));
	assert_eq!(inserted(&find(&items, "guide#")).0, "[[guide#");
	let items = complete_at(&client, &page, 3, 12);
	assert_eq!(inserted(&find(&items, "f")).0, "[[f");

	// A `>` at the start of a line: quotes and callouts, matched after it.
	let items = complete_at(&client, &page, 4, 1);
	let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
	assert_eq!(
		labels,
		[
			"callout",
			"quote",
			"note",
			"tip",
			"important",
			"warning",
			"caution",
			"todo",
			"cited quote"
		]
	);
	let todo = find(&items, "todo");
	let (text, snippet, doc) = inserted(&todo);
	assert_eq!(
		(text.as_str(), snippet),
		("> [!todo] ${1:Title}\n> ${0}", true)
	);
	assert!(doc.starts_with("**Callout**"), "{doc}");
	assert_eq!(todo.filter_text.as_deref(), Some(">todo"));
	assert_eq!(range(&todo), (0, 1));
	let items = complete_at(&client, &page, 5, 2);
	let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
	assert_eq!(labels, ["tip", "todo"]);
}

#[test]
fn completion_without_snippets() {
	let (server, connection) = Connection::memory();
	let thread = std::thread::spawn(move || run(server).unwrap());
	let client = Client {
		connection,
		server: Some(thread),
		pending: Default::default(),
	};
	let params = InitializeParams {
		initialization_options: Some(serde_json::json!({ "luals": false })),
		..InitializeParams::default()
	};
	client.request("initialize", serde_json::to_value(params).unwrap());
	client.notify::<Initialized>(serde_json::json!({}));
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(&url, "co\n:fig\n>\n");
	client.diagnostics();
	assert!(complete_at(&client, &url, 0, 2).is_empty());
	// Quotes and callouts insert their start.
	let items = complete_at(&client, &url, 2, 1);
	let texts: Vec<_> = items.iter().map(|item| inserted(item).0).collect();
	assert_eq!(texts[0], "> ");
	assert!(texts.contains(&"> [!todo] ".to_string()), "{texts:?}");
	assert!(items.iter().all(|item| item.label != "callout"));
	let items = complete_at(&client, &url, 1, 4);
	let (text, snippet, doc) = inserted(&items[0]);
	assert_eq!((text.as_str(), snippet), (":figure", false));
	assert!(doc.starts_with("**Figure**"));
}

#[test]
fn syntax_hover() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	let text =
		":set name = **Bob**\n\nSome **bold** and %name% %nope%.\n\n```rust\nfn main() {}\n```\n";
	client.open(&url, text);
	client.diagnostics();
	let hover = |line, character| -> Option<(String, lsp_types::Range)> {
		let result = client.request(
			HoverRequest::METHOD,
			serde_json::to_value(lsp_types::HoverParams {
				text_document_position_params: at(&url, line, character),
				work_done_progress_params: Default::default(),
			})
			.unwrap(),
		);
		let hover: Option<lsp_types::Hover> = serde_json::from_value(result).unwrap();
		hover.map(|hover| {
			let lsp_types::HoverContents::Markup(markup) = hover.contents else {
				unreachable!()
			};
			(markup.value, hover.range.unwrap())
		})
	};
	let range =
		|line, start, end| lsp_types::Range::new(position(line, start), position(line, end));

	// On a marker: the rule's documentation, over the marker.
	let (doc, at) = hover(2, 5).unwrap();
	assert!(doc.starts_with("**Bold text**: `**text**`."), "{doc}");
	assert_eq!(at, range(2, 5, 7));
	// In its content: nothing.
	assert_eq!(hover(2, 9), None);
	// Variables: where they are used, and where they are set.
	let variable =
		"**`%name%`**\n\n```nml\n**Bob**\n```\n\nSet in `/tmp/nml-lsp-none/a.nml`, line 1.";
	assert_eq!(hover(2, 21), Some((variable.to_string(), range(2, 19, 23))));
	assert_eq!(hover(0, 6), Some((variable.to_string(), range(0, 5, 9))));
	assert_eq!(hover(2, 27).unwrap().0, "`nope` is not set");
	// The command of `:set`: its documentation.
	assert!(
		hover(0, 1)
			.unwrap()
			.0
			.starts_with("**Variable**, set in the prologue")
	);
	// A code block's fence and language, not its code.
	assert!(hover(4, 1).unwrap().0.starts_with("**Code block**"));
	assert!(hover(4, 4).unwrap().0.starts_with("**Code block**"));
	assert_eq!(hover(5, 3), None);
	// Plain text.
	assert_eq!(hover(2, 1), None);

	// While a variable is written, unclosed: the failed match documents nothing (it runs to
	// the end of its paragraph), and what follows it is documented as usual.
	client.change(&url, "Hello %wh and more\n\nSome **bold**.\n");
	client.diagnostics();
	assert_eq!(hover(0, 12), None);
	assert!(hover(2, 5).unwrap().0.starts_with("**Bold text**"));
}

#[test]
fn std_module_completion() {
	let workspace = Workspace::new("std-completion", &[("nml.toml", ""), ("a.nml", "")]);
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("a.nml");
	client.open(&page, ":import std.");
	client.diagnostics();
	let params = lsp_types::CompletionParams {
		text_document_position: at(&page, 0, 12),
		work_done_progress_params: Default::default(),
		partial_result_params: Default::default(),
		context: None,
	};
	let result = client.request(Completion::METHOD, serde_json::to_value(params).unwrap());
	let items: Vec<lsp_types::CompletionItem> = serde_json::from_value(result).unwrap();
	let labels: Vec<_> = items.into_iter().map(|item| item.label).collect();
	assert_eq!(labels, ["std.agenda", "std.nav", "std.toc", "std.wiki"]);
}

#[test]
fn module_variable_completion() {
	let workspace = Workspace::new(
		"variable-completion",
		&[
			("nml.toml", ""),
			(
				"a.nml",
				":import std.wiki\n:export wiki.tags = rust, Parsing\n:export wiki.category = languages/rust\n# A\n",
			),
			(
				"b.nml",
				":import std.wiki\n:export wiki.tags = rust, parsing, lexing\n:export wiki.category = languages/c, tools\n# B\n",
			),
			("c.nml", ""),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("c.nml");
	client.save(&workspace.url("a.nml"));
	client.open(&page, "");
	client.diagnostics();
	let complete = |text: &str| -> Vec<(String, String)> {
		client.change(&page, text);
		client.diagnostics();
		let line = text.lines().count() as u32 - 1;
		let character = text.lines().last().unwrap().encode_utf16().count() as u32;
		(complete_at(&client, &page, line, character).iter())
			.map(|item| (item.label.clone(), inserted(item).0))
			.collect()
	};
	let labels = |items: Vec<(String, String)>| -> Vec<String> {
		items.into_iter().map(|(label, _)| label).collect()
	};

	// Names, under the namespace of the import.
	assert_eq!(
		labels(complete(":import std.wiki as w\n:export w.")),
		["w.tags", "w.category", "w.tag_page", "w.category_page"]
	);
	// Tags in use, once each whatever their case, and not those already given.
	assert_eq!(
		labels(complete(":import std.wiki\n:export wiki.tags = ")),
		["lexing", "Parsing", "rust"]
	);
	assert_eq!(
		complete(":import std.wiki\n:export wiki.tags = rust, p"),
		[("Parsing".into(), "rust, Parsing".into())]
	);
	// Categories part by part.
	assert_eq!(
		labels(complete(":import std.wiki\n:export wiki.category = ")),
		["languages", "tools"]
	);
	assert_eq!(
		complete(":import std.wiki\n:export wiki.category = tools, languages/"),
		[
			("c".into(), "tools, languages/c".into()),
			("rust".into(), "tools, languages/rust".into()),
		]
	);
	// The values of another variable: `tag_page` is `like tags`.
	assert_eq!(
		labels(complete(":import std.wiki\n:export wiki.tag_page = ")),
		["lexing", "Parsing", "rust"]
	);
	// A boolean's words.
	assert_eq!(
		labels(complete(":import std.nav\n:export nav.hidden = ")),
		["true", "false"]
	);
	// Links to the page of a tag or a category.
	assert_eq!(
		complete(":import std.wiki\n\nSee :tag`le"),
		[("lexing".into(), "lexing`".into())]
	);
	assert_eq!(
		labels(complete(":import std.wiki\n\nSee :category`languages/")),
		["languages/c", "languages/rust"]
	);
}

#[test]
fn module_variable_hover() {
	let workspace = Workspace::new("variable-hover", &[("nml.toml", ""), ("a.nml", "")]);
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("a.nml");
	client.open(&page, ":import std.nav\n:export nav.order = 2\n# A\n");
	client.diagnostics();
	let result = client.request(
		HoverRequest::METHOD,
		serde_json::to_value(lsp_types::HoverParams {
			text_document_position_params: at(&page, 1, 10),
			work_done_progress_params: Default::default(),
		})
		.unwrap(),
	);
	let hover: lsp_types::Hover = serde_json::from_value(result).unwrap();
	let lsp_types::HoverContents::Markup(markup) = hover.contents else {
		panic!("{hover:?}")
	};
	assert!(
		markup
			.value
			.starts_with("**`nav.order`**: number\n\nA number"),
		"{}",
		markup.value
	);
	assert!(markup.value.contains("`std.nav.order`"), "{}", markup.value);
}

#[test]
fn inlay_hints() {
	let workspace = navigation_workspace("hints");
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("index.nml");
	client.save(&page);
	client.open(
		&page,
		"# Home {#top}\n[[guide#install]] [[top|cap]] [[guide#]] [[nope]]\n:figure #f F\nx\n\n[[f]]\n",
	);
	client.diagnostics();
	let params = lsp_types::InlayHintParams {
		text_document: TextDocumentIdentifier::new(uri(&page)),
		range: lsp_types::Range::new(position(0, 0), position(9, 0)),
		work_done_progress_params: Default::default(),
	};
	let result = client.request(
		InlayHintRequest::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	let hints: Vec<lsp_types::InlayHint> = serde_json::from_value(result).unwrap();
	let hints: Vec<_> = hints
		.into_iter()
		.map(|hint| match hint.label {
			lsp_types::InlayHintLabel::String(label) => (hint.position, label),
			_ => unreachable!(),
		})
		.collect();
	// Captioned and unresolved references get none.
	assert_eq!(
		hints,
		[
			(position(1, 17), ": Install".to_string()),
			(position(1, 40), ": Guide".into()),
			// A figure by its label, as in the page.
			(position(5, 5), ": Figure 1".into())
		]
	);
}

#[test]
fn conceal_and_style() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(
		&url,
		"# Title\na **b *c*** [[x|y]] `z`\n\n:lua`1` and\n:lua\n```\nx = 1\n```\n\n![*a*](b.png)\n[c](d) [](e)\n",
	);
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });

	let result = client.request(display::CONCEAL, params.clone());
	let conceals: Vec<display::ConcealInfo> = serde_json::from_value(result).unwrap();
	let ranges: Vec<_> = conceals
		.iter()
		.map(|c| (c.range.start.character, c.range.end.character))
		.collect();
	assert_eq!(
		ranges,
		[
			(2, 4),
			(6, 7),
			(8, 9),
			(9, 11),
			(12, 14),
			(17, 19),
			(20, 21),
			(22, 23),
			// After the Lua block's opening fence, as a code block's (the fences stay); the
			// role keeps its own.
			(3, 3),
			// A medium keeps its markers; its text does not.
			(2, 3),
			(4, 5),
			// A link shows its text, or its URL without one.
			(0, 1),
			(2, 6),
			(7, 10),
			(11, 12)
		]
	);
	assert_eq!(
		serde_json::to_value(&conceals[0]).unwrap()["concealText"],
		serde_json::json!({ "text": "" })
	);

	let result = client.request(display::STYLE, params);
	let styles: Vec<display::StyleInfo> = serde_json::from_value(result).unwrap();
	let styles: Vec<_> = styles
		.into_iter()
		.map(|s| {
			let display::StyleTarget::Group(group) = s.style;
			(s.range.start.line, s.range.start.character, group)
		})
		.collect();
	assert_eq!(
		styles,
		[
			(0, 0, "@markup.heading".to_string()),
			(1, 2, "@markup.strong".into()),
			(1, 6, "@markup.italic".into()),
			(1, 12, "@markup.link".into()),
			(1, 20, "@markup.raw".into()),
			(10, 0, "@markup.link".into()),
			(10, 7, "@markup.link".into())
		]
	);
}

#[test]
fn conceal_tokens() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	let text = " * a\n *- [x] b\n *- [-] c\n\n> q\n> r\n\n> [!warning] Careful\n> s\n\n```rust Main\nfn main() {}\n```\n\n> [!nope]\n> t\n";
	client.open(&url, text);
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });
	let result = client.request(display::CONCEAL, params);
	let conceals: Vec<display::ConcealInfo> = serde_json::from_value(result).unwrap();
	let shown: Vec<_> = conceals
		.iter()
		.map(|c| {
			let (start, end) = (c.range.start, c.range.end);
			assert_eq!(start.line, end.line);
			let target = match &c.conceal_text {
				display::ConcealTarget::Text(text) => format!("{text:?}"),
				display::ConcealTarget::Token { token, params } => format!("{token} {params}"),
			};
			(start.line, start.character, end.character, target)
		})
		.collect();
	let expected = [
		(0, 1, 2, r#"bullet {"depth":0,"numbered":false}"#),
		(1, 1, 2, r#"bullet {"depth":0,"numbered":false}"#),
		(1, 2, 3, r#"bullet {"depth":1,"numbered":true}"#),
		(1, 4, 7, r#"checkbox {"state":"Checked"}"#),
		(2, 1, 2, r#"bullet {"depth":0,"numbered":false}"#),
		(2, 2, 3, r#"bullet {"depth":1,"numbered":true}"#),
		(2, 4, 7, r#"checkbox {"state":"Partial"}"#),
		(4, 0, 1, r#"block {"name":"Quote"}"#),
		(5, 0, 1, r#"block {"name":"Quote"}"#),
		(7, 0, 1, r#"block {"name":"Warning"}"#),
		(8, 0, 1, r#"block {"name":"Warning"}"#),
		(7, 2, 12, r#"block_name {"name":"Warning"}"#),
		// The fences stay: the header is drawn over what follows the opening one.
		(10, 3, 12, r#"code {"language":"rust","name":"Main"}"#),
		// An unknown callout: its markers are text.
		(14, 0, 4, r#""""#),
		(14, 8, 9, r#""""#),
	];
	let shown: Vec<_> = (shown.iter())
		.map(|(line, start, end, target)| (*line, *start, *end, target.as_str()))
		.collect();
	assert_eq!(shown, expected);

	// Nested quotes, and a quote in a list entry: each `>` at its own column.
	let url = Url::parse("file:///tmp/nml-lsp-none/b.nml").unwrap();
	client.open(&url, "> a\n> > b\n> > c\n\n * e\n   > f\n   > g\n");
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });
	let result = client.request(display::CONCEAL, params);
	let conceals: Vec<display::ConcealInfo> = serde_json::from_value(result).unwrap();
	let blocks: Vec<_> = (conceals.iter())
		.filter(
			|c| matches!(&c.conceal_text, display::ConcealTarget::Token { token, .. } if token == "block"),
		)
		.map(|c| (c.range.start.line, c.range.start.character))
		.collect();
	assert_eq!(
		blocks,
		[(0, 0), (1, 0), (2, 0), (1, 2), (2, 2), (5, 3), (6, 3)]
	);

	// A listing's name is part of the header, with or without a title.
	let url = Url::parse("file:///tmp/nml-lsp-none/c.nml").unwrap();
	client.open(
		&url,
		"```rust #main\nx\n```\n\n```rust #lib The library\ny\n```\n",
	);
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });
	let result = client.request(display::CONCEAL, params);
	let conceals: Vec<display::ConcealInfo> = serde_json::from_value(result).unwrap();
	let headers: Vec<_> = (conceals.iter())
		.filter_map(|c| match &c.conceal_text {
			display::ConcealTarget::Token { token, params } if token == "code" => Some((
				c.range.start.line,
				c.range.end.character,
				params.to_string(),
			)),
			_ => None,
		})
		.collect();
	assert_eq!(
		headers,
		[
			(0, 13, r#"{"language":"rust","name":""}"#.to_string()),
			(
				4,
				24,
				r#"{"language":"rust","name":"The library"}"#.to_string()
			),
		]
	);
}

#[test]
fn rendered_blocks_show_as_code() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(
		&url,
		":lua\n```\nx = 1\n```\n\n:graph[layout=neato] #g The graph\n````dot\ndigraph {}\n````\n\n:tex\n```\n\\LaTeX\n```\n\n:typst\n```\n#rect[]\n```\n\nA :typst`$a$`.\n\n:run #p\n```R\nplot(x)\n```\n",
	);
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });

	// After the opening fence, a code block's header in the block's language; the fences
	// and the command stay.
	let result = client.request(display::CONCEAL, params.clone());
	let conceals: Vec<display::ConcealInfo> = serde_json::from_value(result).unwrap();
	let shown: Vec<_> = (conceals.iter())
		.map(|c| {
			let target = match &c.conceal_text {
				display::ConcealTarget::Text(text) => format!("{text:?}"),
				display::ConcealTarget::Token { token, params } => format!("{token} {params}"),
			};
			(
				c.range.start.line,
				c.range.start.character,
				c.range.end.character,
				target,
			)
		})
		.collect();
	let shown: Vec<_> = (shown.iter())
		.map(|(line, start, end, target)| (*line, *start, *end, target.as_str()))
		.collect();
	assert_eq!(
		shown,
		[
			(1, 3, 3, r#"code {"language":"lua","name":""}"#),
			(6, 4, 7, r#"code {"language":"dot","name":""}"#),
			(11, 3, 3, r#"code {"language":"tex","name":""}"#),
			(16, 3, 3, r#"code {"language":"typst","name":""}"#),
			(23, 3, 4, r#"code {"language":"R","name":""}"#),
		]
	);

	// Their code, highlighted in its language.
	let result = client.request(lua::CODE_RANGE, params);
	let ranges: Vec<lua::CodeRangeInfo> = serde_json::from_value(result).unwrap();
	let ranges: Vec<_> = (ranges.iter())
		.map(|r| (r.range.start, r.range.end, r.language.as_str()))
		.collect();
	assert_eq!(
		ranges,
		[
			(position(2, 0), position(3, 0), "lua"),
			(position(7, 0), position(8, 0), "dot"),
			(position(12, 0), position(13, 0), "tex"),
			(position(17, 0), position(18, 0), "typst"),
			(position(20, 9), position(20, 12), "typst"),
			(position(24, 0), position(25, 0), "R"),
		]
	);
}

#[test]
fn lua_documents() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(
		&url,
		":lua\n```\nx = 1\nfunction f() return x end\n```\n\nA :lua`f()` and :lua`x = 2`.\n\n```rust\nfn f() {}\n```\n\n```\nplain\n```\n",
	);
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });

	// The Lua, and the code blocks with their language, in order.
	let result = client.request(lua::CODE_RANGE, params.clone());
	let ranges: Vec<lua::CodeRangeInfo> = serde_json::from_value(result).unwrap();
	let ranges: Vec<_> = (ranges.iter())
		.map(|r| (r.range.start, r.range.end, r.language.as_str()))
		.collect();
	assert_eq!(
		ranges,
		[
			(position(2, 0), position(4, 0), "lua"),
			(position(6, 7), position(6, 10), "lua"),
			(position(6, 21), position(6, 26), "lua"),
			(position(9, 0), position(10, 0), "rust"),
			(position(13, 0), position(14, 0), ""),
		]
	);

	let result = client.request(lua::LUA_DOCUMENT, params);
	let document: lua::LuaDocument = serde_json::from_value(result).unwrap();
	assert_eq!(
		document.content,
		"x = 1\nfunction f() return x end\nlocal _ = (f())\ndo x = 2 end\n"
	);
	let fragments: Vec<_> = document
		.fragments
		.iter()
		.map(|f| (f.range.start, f.line, f.character))
		.collect();
	assert_eq!(
		fragments,
		[
			(position(2, 0), 0, 0),
			(position(6, 7), 2, 11),
			(position(6, 21), 3, 3)
		]
	);
}

#[test]
fn lua_documents_run_imported_modules() {
	let workspace = Workspace::new(
		"lua-modules",
		&[
			("nml.toml", "[[module]]\nname = \"lib\"\nroot = \"lib\"\n"),
			(
				"lib/util.nml",
				":import lib.base as b\n\n:lua\n```\n--- Greets.\nfunction greet(name) return b.prefix .. name end\n```\n\nText :lua`ignored()`.\n",
			),
			("lib/base.nml", ":lua\n```\nprefix = 'hi '\n```\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("a.nml");
	client.open(&page, ":import lib.util\n\n:lua`util.greet('x')`\n");
	assert!(client.diagnostics().diagnostics.is_empty());

	let params = serde_json::json!({ "textDocument": { "uri": page.as_str() } });
	let result = client.request(lua::LUA_DOCUMENT, params);
	let document: lua::LuaDocument = serde_json::from_value(result).unwrap();
	// The module's code, and its own imports, run where it is imported, and return its
	// exports: LuaLS follows them to their definitions.
	assert_eq!(
		document.content,
		"util = (function()\n\
		b = (function()\n\
		prefix = 'hi '\n\
		return { prefix = prefix, }\n\
		end)()\n\
		--- Greets.\n\
		function greet(name) return b.prefix .. name end\n\
		return { b = b, greet = greet, }\n\
		end)()\n\
		local _ = (util.greet('x'))\n"
	);
	// Only the document's own code maps back to it.
	let fragments: Vec<_> = (document.fragments.iter())
		.map(|f| (f.range.start, f.line, f.character))
		.collect();
	assert_eq!(fragments, [(position(2, 5), 9, 11)]);
	assert_eq!(document.to_nml(position(2, 0)), None);
}

#[test]
fn lua_documents_of_included_files() {
	let workspace = Workspace::new(
		"lua-includes",
		&[
			(
				"nml.toml",
				"exclude = [\"parts/**\"]\n[[module]]\nname = \"lib\"\nroot = \"lib\"\n",
			),
			("lib/util.nml", ":lua\n```\nfunction greet() end\n```\n"),
			(
				"a.nml",
				":import lib.util\n\n:lua\n```\nfunction helper() return 'A' end\n```\n\n:include parts/x\n\n:lua\n```\nafter = 1\n```\n",
			),
			("parts/x.nml", ":include y\n\nValue: :lua`helper()`\n"),
			("parts/y.nml", ":lua\n```\nfrom_y = 1\n```\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let part = workspace.url("parts/x.nml");
	client.save(&part);
	client.diagnostics();
	client.open(&part, ":include y\n\nValue: :lua`helper()`\n");
	assert!(client.diagnostics().diagnostics.is_empty());

	let params = serde_json::json!({ "textDocument": { "uri": part.as_str() } });
	let result = client.request(lua::LUA_DOCUMENT, params);
	let document: lua::LuaDocument = serde_json::from_value(result).unwrap();
	// The includer's Lua up to the inclusion, with its imports, then the file's, with what
	// it includes.
	assert_eq!(
		document.content,
		"util = (function()\n\
		function greet() end\n\
		return { greet = greet, }\n\
		end)()\n\
		function helper() return 'A' end\n\
		from_y = 1\n\
		local _ = (helper())\n"
	);
	let fragments: Vec<_> = (document.fragments.iter())
		.map(|f| (f.range.start, f.line, f.character))
		.collect();
	assert_eq!(fragments, [(position(2, 12), 6, 11)]);
}

#[test]
fn include_contexts() {
	let workspace = Workspace::new(
		"contexts",
		&[
			("nml.toml", "exclude = [\"parts/**\"]\n"),
			(
				"a.nml",
				":lua\n```\nfunction helper() return 'A' end\n```\n\n:include parts/x\n",
			),
			(
				"b.nml",
				":lua\n```\nfunction helper() return 'B' end\n```\n\n:include parts/x\n",
			),
			("parts/x.nml", "Value: :lua`helper()`\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let part = workspace.url("parts/x.nml");
	client.save(&part);
	client.diagnostics();

	// In the first includer's context, `helper` exists.
	client.open(&part, "Value: :lua`helper()`\n");
	assert!(client.diagnostics().diagnostics.is_empty());
	let result = client.request(
		INCLUDE_CONTEXTS,
		serde_json::json!({ "textDocument": { "uri": part.as_str() } }),
	);
	assert_eq!(
		result,
		serde_json::json!({ "current": "a.nml", "candidates": ["a.nml", "b.nml"] })
	);

	// `b` is edited, not saved, and chosen as the context: its helper now fails here.
	let b = workspace.url("b.nml");
	client.open(
		&b,
		":lua\n```\nfunction helper() return true end\n```\n\n:include parts/x\n",
	);
	client.diagnostics();
	let params = lsp_types::ExecuteCommandParams {
		command: INCLUDE_CONTEXT_COMMAND.into(),
		arguments: vec![part.as_str().into(), "b.nml".into()],
		work_done_progress_params: Default::default(),
	};
	client.request(
		ExecuteCommand::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	let published = client.diagnostics();
	assert_eq!(published.uri.as_str(), part.as_str());
	assert_eq!(published.diagnostics.len(), 1);
	assert!(published.diagnostics[0].message.contains("not a boolean"));
	assert_eq!(published.diagnostics[0].range.start, position(0, 7));
}

/// LuaLS for the proxy test: `NML_LUALS`, or where Mason installs it.
fn luals_path() -> Option<PathBuf> {
	if let Some(path) = std::env::var_os("NML_LUALS") {
		return Some(path.into());
	}
	let home = std::env::var_os("HOME")?;
	let path = PathBuf::from(home).join(".local/share/nvim/mason/bin/lua-language-server");
	path.is_file().then_some(path)
}

#[test]
fn luals_proxy() {
	let Some(luals) = luals_path() else {
		eprintln!("skipped: LuaLS not found (set NML_LUALS)");
		return;
	};
	let workspace = Workspace::new("luals", &[("nml.toml", "")]);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	let text = ":lua\n```\nfunction greet(name)\n\treturn 'hi ' .. name\nend\nundefined_global()\n```\n\nSay :lua`greet('x')` and :lua`gre`.\n";
	client.open(&page, text);

	// LuaLS's diagnostics arrive later, mapped to the document.
	let lua_diagnostic = (0..30).find_map(|_| {
		let published = client.diagnostics();
		published
			.diagnostics
			.into_iter()
			.find(|d| d.source.as_deref().is_some_and(|s| s.starts_with("Lua")))
	});
	let diagnostic = lua_diagnostic.expect("LuaLS reports the undefined global");
	assert_eq!(diagnostic.range.start, position(5, 0));

	// Hover on `greet` in the role: LuaLS knows the function from the block.
	let result = client.request(
		HoverRequest::METHOD,
		serde_json::to_value(lsp_types::HoverParams {
			text_document_position_params: at(&page, 8, 10),
			work_done_progress_params: Default::default(),
		})
		.unwrap(),
	);
	let hover = result.to_string();
	assert!(hover.contains("greet"), "{hover}");
	let range: lsp_types::Range = serde_json::from_value(result["range"].clone()).unwrap();
	assert_eq!(range.start, position(8, 9));

	// Completion in the second role.
	let result = client.request(
		Completion::METHOD,
		serde_json::to_value(lsp_types::CompletionParams {
			text_document_position: at(&page, 8, 32),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: None,
		})
		.unwrap(),
	);
	assert!(result.to_string().contains("\"greet\""), "{result}");

	// Definition of `greet`: its block, in the document.
	let result = client.request(
		GotoDefinition::METHOD,
		serde_json::to_value(lsp_types::GotoDefinitionParams {
			text_document_position_params: at(&page, 8, 10),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.unwrap(),
	);
	let locations: Vec<lsp_types::Location> = serde_json::from_value(result).unwrap();
	assert!(
		locations
			.iter()
			.any(|l| l.uri.as_str() == page.as_str() && l.range.start.line == 2),
		"{locations:?}"
	);
}

impl Client {
	/// The semantic tokens of a document, decoded.
	fn semantic_tokens(&self, url: &Url) -> Vec<(u32, u32, u32, String)> {
		let result = self.request(
			SemanticTokensFullRequest::METHOD,
			serde_json::to_value(SemanticTokensParams {
				text_document: TextDocumentIdentifier::new(uri(url)),
				work_done_progress_params: Default::default(),
				partial_result_params: Default::default(),
			})
			.unwrap(),
		);
		let tokens: SemanticTokens = serde_json::from_value(result).unwrap();
		decode(&tokens.data)
	}
}

#[test]
fn luals_semantic_tokens() {
	let Some(luals) = luals_path() else {
		eprintln!("skipped: LuaLS not found (set NML_LUALS)");
		return;
	};
	let workspace = Workspace::new("luals-tokens", &[("nml.toml", "")]);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	let text = ":lua\n```\nlocal n = 'x' -- note\nfunction greet(name) return n end\n```\n\n# Say :lua`greet(1)`\n";
	client.open(&page, text);
	client.diagnostics();
	let tokens = client.semantic_tokens(&page);
	let expected: &[(u32, u32, u32, &str)] = &[
		// NML's: the block's command and fence.
		(0, 0, 4, "keyword"),
		(1, 0, 3, "operator"),
		// LuaLS's, in the block.
		(2, 0, 5, "keyword"),
		(2, 6, 1, "variable"),
		(2, 10, 3, "string"),
		(2, 14, 7, "comment"),
		(3, 0, 8, "keyword"),
		(3, 9, 5, "function"),
		(3, 15, 4, "parameter"),
		(3, 21, 6, "keyword"),
		(3, 28, 1, "variable"),
		(3, 30, 3, "keyword"),
		(4, 0, 3, "operator"),
		// NML's around the role, LuaLS's in it; not its wrapper.
		(6, 0, 1, "operator"),
		(6, 6, 4, "keyword"),
		(6, 10, 1, "operator"),
		(6, 11, 5, "function"),
		(6, 17, 1, "number"),
		(6, 19, 1, "operator"),
	];
	let shown: Vec<_> = (tokens.iter())
		.map(|(line, column, length, kind)| (*line, *column, *length, kind.as_str()))
		.collect();
	assert_eq!(shown, expected);
}

#[test]
fn luals_sees_imported_modules() {
	let Some(luals) = luals_path() else {
		eprintln!("skipped: LuaLS not found (set NML_LUALS)");
		return;
	};
	let workspace = Workspace::new(
		"luals-modules",
		&[
			("nml.toml", "[[module]]\nname = \"lib\"\nroot = \"lib\"\n"),
			(
				"lib/util.nml",
				":lua\n```\n--- Greets someone.\n---@param name string\nfunction greet(name) return 'hi ' .. name end\n```\n",
			),
		],
	);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	let text = ":import lib.util\n\n:lua`util.greet('x')` :lua`util.g` :lua`missing()`\n";
	client.open(&page, text);

	// The namespace is defined; `missing` is not.
	let lua_diagnostics = (0..30)
		.find_map(|_| {
			let published = client.diagnostics();
			let lua: Vec<_> = (published.diagnostics.into_iter())
				.filter(|d| d.source.as_deref().is_some_and(|s| s.starts_with("Lua")))
				.collect();
			(!lua.is_empty()).then_some(lua)
		})
		.expect("LuaLS reports the undefined global");
	let messages: Vec<_> = lua_diagnostics.iter().map(|d| &d.message).collect();
	assert!(messages.iter().all(|m| !m.contains("util")), "{messages:?}");
	assert!(
		messages.iter().any(|m| m.contains("missing")),
		"{messages:?}"
	);

	// Hover on `greet`: the module's documentation.
	let result = client.request(
		HoverRequest::METHOD,
		serde_json::to_value(lsp_types::HoverParams {
			text_document_position_params: at(&page, 2, 12),
			work_done_progress_params: Default::default(),
		})
		.unwrap(),
	);
	assert!(result.to_string().contains("Greets someone."), "{result}");

	// Completion of the namespace's fields.
	let result = client.request(
		Completion::METHOD,
		serde_json::to_value(lsp_types::CompletionParams {
			text_document_position: at(&page, 2, 33),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: None,
		})
		.unwrap(),
	);
	assert!(result.to_string().contains("\"greet\""), "{result}");
}

#[test]
fn luals_sees_include_contexts() {
	let Some(luals) = luals_path() else {
		eprintln!("skipped: LuaLS not found (set NML_LUALS)");
		return;
	};
	let workspace = Workspace::new(
		"luals-includes",
		&[
			("nml.toml", "exclude = [\"parts/**\"]\n"),
			(
				"a.nml",
				":lua\n```\nfunction helper() return 'A' end\n```\n\n:include parts/x\n",
			),
			(
				"parts/x.nml",
				"Value: :lua`helper()` :lua`tostring(missing)`\n",
			),
		],
	);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let part = workspace.url("parts/x.nml");
	client.save(&part);
	client.open(&part, "Value: :lua`helper()` :lua`tostring(missing)`\n");

	// `helper` is defined by the includer; `missing` is not.
	let lua_diagnostics = (0..30)
		.find_map(|_| {
			let published = client.diagnostics();
			let lua: Vec<_> = (published.diagnostics.into_iter())
				.filter(|d| d.source.as_deref().is_some_and(|s| s.starts_with("Lua")))
				.collect();
			(!lua.is_empty()).then_some(lua)
		})
		.expect("LuaLS reports the undefined global");
	let messages: Vec<_> = lua_diagnostics.iter().map(|d| &d.message).collect();
	assert!(
		messages.iter().all(|m| !m.contains("helper")),
		"{messages:?}"
	);
	assert!(
		messages.iter().any(|m| m.contains("missing")),
		"{messages:?}"
	);
}

#[test]
fn luals_settings_come_from_the_server() {
	let Some(luals) = luals_path() else {
		eprintln!("skipped: LuaLS not found (set NML_LUALS)");
		return;
	};
	let workspace = Workspace::new("luals-settings", &[("nml.toml", "")]);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	client.open(&page, ":lua`tostring(nml.read)` :lua`tostring(io)`\n");
	// The sandbox has no `io`.
	let lua_diagnostics = (0..30)
		.find_map(|_| {
			let published = client.diagnostics();
			let lua: Vec<_> = (published.diagnostics.into_iter())
				.filter(|d| d.source.as_deref().is_some_and(|s| s.starts_with("Lua")))
				.collect();
			(!lua.is_empty()).then_some(lua)
		})
		.expect("LuaLS reports `io`");
	let messages: Vec<_> = lua_diagnostics.iter().map(|d| &d.message).collect();
	assert_eq!(messages, ["Undefined global `io`."]);
	// The declarations are written; the workspace gets no `.luarc.json`.
	assert!(workspace.0.join(".nml/types/nml.lua").is_file());
	assert!(!workspace.0.join(".luarc.json").exists());

	// The API is declared.
	let result = client.request(
		HoverRequest::METHOD,
		serde_json::to_value(lsp_types::HoverParams {
			text_document_position_params: at(&page, 0, 19),
			work_done_progress_params: Default::default(),
		})
		.unwrap(),
	);
	assert!(result.to_string().contains("function nml.read"), "{result}");
}

/// A stand-in for LuaLS: a shell script in the workspace.
fn fake_luals(workspace: &Workspace, script: &str) -> PathBuf {
	use std::os::unix::fs::PermissionsExt;
	let path = workspace.0.join("fake-luals");
	fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
	fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
	path
}

impl Client {
	/// The next message for which `matches` holds, skipping the others.
	fn next(&self, matches: impl Fn(&Message) -> bool) -> Message {
		loop {
			let message = self.pending.borrow_mut().pop_front();
			let message = message.unwrap_or_else(|| self.receive());
			if matches(&message) {
				return message;
			}
		}
	}

	/// The next message the server shows the user.
	fn shown_message(&self) -> String {
		let message = self.next(
			|message| matches!(message, Message::Notification(n) if n.method == "window/showMessage"),
		);
		let Message::Notification(notification) = message else {
			unreachable!()
		};
		notification.params["message"].as_str().unwrap().to_string()
	}

	/// Sends a hover request with `id`, without waiting for its response.
	fn send_hover(&self, id: i32, url: &Url, line: u32, character: u32) {
		let params = lsp_types::HoverParams {
			text_document_position_params: at(url, line, character),
			work_done_progress_params: Default::default(),
		};
		let request = Request::new(
			RequestId::from(id),
			HoverRequest::METHOD.into(),
			serde_json::to_value(params).unwrap(),
		);
		self.connection.sender.send(request.into()).unwrap();
	}
}

#[test]
fn luals_requests_do_not_block() {
	let workspace = Workspace::new("luals-silent", &[("nml.toml", "")]);
	let luals = fake_luals(&workspace, "exec sleep 60");
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	client.open(&page, ":lua`x = 1`\n");
	client.diagnostics();
	// A hover in Lua waits for LuaLS, which never answers; the server goes on meanwhile.
	client.send_hover(2, &page, 0, 6);
	let params = serde_json::json!({ "textDocument": { "uri": page.as_str() } });
	let result = client.request(lua::CODE_RANGE, params);
	assert_eq!(result.as_array().unwrap().len(), 1);
}

#[test]
fn luals_is_restarted_once() {
	let workspace = Workspace::new("luals-stops", &[("nml.toml", "")]);
	let luals = fake_luals(&workspace, "sleep 1");
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	client.open(&page, ":lua`x = 1`\n");
	client.diagnostics();
	// LuaLS stops before it answers: the request gets no result.
	client.send_hover(2, &page, 0, 6);
	let response = client
		.next(|message| matches!(message, Message::Response(r) if r.id == RequestId::from(2)));
	let Message::Response(response) = response else {
		unreachable!()
	};
	assert_eq!(response.response_result.unwrap(), serde_json::Value::Null);
	// It is started again once; the second time, the user is told.
	assert!(client.shown_message().starts_with("LuaLS stopped"));
}

#[test]
fn semantic_tokens_without_luals_answer() {
	let workspace = Workspace::new("luals-tokens-stops", &[("nml.toml", "")]);
	let luals = fake_luals(&workspace, "sleep 1");
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	client.open(&page, ":lua`x = 1`\n");
	client.diagnostics();
	// LuaLS stops before it answers: NML's tokens.
	assert_eq!(
		client.semantic_tokens(&page),
		[
			(0, 0, 4, "keyword".into()),
			(0, 4, 1, "operator".into()),
			(0, 10, 1, "operator".into()),
		]
	);
}

#[test]
fn missing_luals_is_reported() {
	let workspace = Workspace::new("luals-missing", &[("nml.toml", "")]);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": "/nonexistent/lua-language-server" }),
	);
	let message = client.shown_message();
	assert!(message.contains("did not start"), "{message}");
}

#[test]
fn luals_references_renames_and_symbols() {
	let Some(luals) = luals_path() else {
		eprintln!("skipped: LuaLS not found (set NML_LUALS)");
		return;
	};
	let workspace = Workspace::new(
		"luals-more",
		&[
			("nml.toml", "[[module]]\nname = \"lib\"\nroot = \"lib\"\n"),
			(
				"lib/util.nml",
				":lua\n```\nfunction greet() return 'hi' end\n```\n",
			),
		],
	);
	let client = Client::start_with(
		Some(&workspace.0),
		serde_json::json!({ "luals": luals.to_string_lossy() }),
	);
	let page = workspace.url("a.nml");
	let text = ":import lib.util\n\n:lua\n```\nlocal count = 1\nfunction bump() count = count + 1 end\n```\n\n:lua`bump()` :lua`bump()` :lua`util.greet()`\n";
	client.open(&page, text);
	client.diagnostics();
	let starts = |result: &serde_json::Value, key: &str| -> Vec<lsp_types::Position> {
		let mut starts: Vec<_> = (result.as_array().unwrap().iter())
			.map(|item| serde_json::from_value(item[key]["start"].clone()).unwrap())
			.collect();
		starts.sort();
		starts
	};

	// The first request waits for LuaLS to load the workspace.
	let references = |line, character| {
		let params = lsp_types::ReferenceParams {
			text_document_position: at(&page, line, character),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
			context: lsp_types::ReferenceContext {
				include_declaration: true,
			},
		};
		client.request(References::METHOD, serde_json::to_value(params).unwrap())
	};
	let result = references(5, 10);
	for location in result.as_array().unwrap() {
		assert_eq!(location["uri"].as_str(), Some(page.as_str()));
	}
	assert_eq!(
		starts(&result, "range"),
		[position(5, 9), position(8, 5), position(8, 18)]
	);

	let params = lsp_types::DocumentHighlightParams {
		text_document_position_params: at(&page, 4, 7),
		work_done_progress_params: Default::default(),
		partial_result_params: Default::default(),
	};
	let result = client.request(
		DocumentHighlightRequest::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	assert_eq!(
		starts(&result, "range"),
		[position(4, 6), position(5, 16), position(5, 24)]
	);

	let rename = |line, character| {
		let params = lsp_types::RenameParams {
			text_document_position: at(&page, line, character),
			new_name: "step".into(),
			work_done_progress_params: Default::default(),
		};
		let request = Request::new(
			RequestId::from(1),
			Rename::METHOD.into(),
			serde_json::to_value(params).unwrap(),
		);
		client.connection.sender.send(request.into()).unwrap();
		let response = client
			.next(|message| matches!(message, Message::Response(r) if r.id == RequestId::from(1)));
		let Message::Response(response) = response else {
			unreachable!()
		};
		response.response_result
	};
	let result = rename(5, 10).unwrap();
	let edits = &result["changes"][page.as_str()];
	assert_eq!(
		starts(edits, "range"),
		[position(5, 9), position(8, 5), position(8, 18)]
	);
	// `greet` is the module's: it is not renamed here alone.
	let error = rename(8, 36).unwrap_err();
	assert!(error.message.contains("outside"), "{}", error.message);

	let params = lsp_types::DocumentSymbolParams {
		text_document: TextDocumentIdentifier::new(uri(&page)),
		work_done_progress_params: Default::default(),
		partial_result_params: Default::default(),
	};
	let result = client.request(
		DocumentSymbolRequest::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	let names: Vec<_> = (result.as_array().unwrap().iter())
		.map(|symbol| symbol["name"].as_str().unwrap())
		.collect();
	assert_eq!(names, ["count", "bump"], "{result}");
}

/// A page from the preview server.
fn fetch(url: &str) -> String {
	use std::io::Read;
	use std::io::Write;
	let rest = url.strip_prefix("http://").unwrap();
	let (host, path) = rest.split_once('/').unwrap();
	let mut stream = std::net::TcpStream::connect(host).unwrap();
	write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
	let mut response = String::new();
	stream.read_to_string(&mut response).unwrap();
	assert!(response.starts_with("HTTP/1.1 200"), "{response}");
	response.split_once("\r\n\r\n").unwrap().1.to_string()
}

#[test]
fn preview() {
	let workspace = Workspace::new(
		"preview",
		&[
			("nml.toml", ""),
			("index.nml", "# Home\n"),
			("docs/a.nml", "# A\nSaved.\n"),
			("lib/part.nml", "x"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let command = |arguments: Vec<serde_json::Value>| {
		serde_json::to_value(lsp_types::ExecuteCommandParams {
			command: PREVIEW_COMMAND.into(),
			arguments,
			work_done_progress_params: Default::default(),
		})
		.unwrap()
	};
	let a = workspace.url("docs/a.nml");
	let url = client.request(ExecuteCommand::METHOD, command(vec![a.as_str().into()]));
	let url = url.as_str().unwrap().to_string();
	assert!(url.starts_with("http://127.0.0.1:"), "{url}");
	assert!(url.ends_with("/docs/a.html"), "{url}");
	assert!(fetch(&url).contains("Saved."));

	// Unsaved edits show.
	client.open(&a, "# A\nUnsaved.\n");
	client.diagnostics();
	client.change(&a, "# A\nEdited.\n");
	// Published once the preview has the edit.
	client.diagnostics();
	let page = fetch(&url);
	assert!(page.contains("Edited."), "{page}");
	assert!(page.contains("/__nml/preview.js"), "{page}");

	// The same server; the index without a page.
	let again = client.request(ExecuteCommand::METHOD, command(vec![a.as_str().into()]));
	assert_eq!(again.as_str(), Some(url.as_str()));
	let root = client.request(ExecuteCommand::METHOD, command(vec![]));
	let root = root.as_str().unwrap();
	assert!(url.starts_with(root), "{root}");
	assert!(fetch(root).contains("Home"));

	// A page the workspace does not have.
	let message = client.request_error(
		ExecuteCommand::METHOD,
		command(vec![workspace.url("nope.nml").as_str().into()]),
	);
	assert!(message.contains("not a page"), "{message}");
	let message = client.request_error(ExecuteCommand::METHOD, command(vec![1.into()]));
	assert!(message.contains("takes the URI"), "{message}");
}

#[test]
fn preview_needs_a_workspace() {
	let client = Client::start(None);
	let params = serde_json::to_value(lsp_types::ExecuteCommandParams {
		command: PREVIEW_COMMAND.into(),
		arguments: vec![],
		work_done_progress_params: Default::default(),
	})
	.unwrap();
	let message = client.request_error(ExecuteCommand::METHOD, params);
	assert!(message.contains("needs a workspace"), "{message}");
}

/// The events a browser receives from the preview, by name and data.
struct Events(std::io::BufReader<std::net::TcpStream>);

impl Events {
	fn open(page_url: &str, page: &str) -> Self {
		use std::io::BufRead;
		use std::io::Write;
		let host = page_url
			.strip_prefix("http://")
			.unwrap()
			.split('/')
			.next()
			.unwrap();
		let mut stream = std::net::TcpStream::connect(host).unwrap();
		stream
			.set_read_timeout(Some(Duration::from_secs(10)))
			.unwrap();
		write!(
			stream,
			"GET /__nml/events?page={page} HTTP/1.1\r\nHost: {host}\r\n\r\n"
		)
		.unwrap();
		let mut reader = std::io::BufReader::new(stream);
		let mut line = String::new();
		while line != "\r\n" {
			line.clear();
			reader.read_line(&mut line).unwrap();
		}
		Self(reader)
	}

	/// The data of the next event named `name`.
	fn next_named(&mut self, name: &str) -> String {
		use std::io::BufRead;
		let mut event = String::new();
		let mut data = Vec::new();
		loop {
			let mut line = String::new();
			assert!(self.0.read_line(&mut line).expect("an event in time") > 0);
			let line = line.trim_end_matches('\n');
			if let Some(value) = line.strip_prefix("event: ") {
				event = value.to_string();
			} else if let Some(value) = line.strip_prefix("data: ") {
				data.push(value.to_string());
			} else if line.is_empty() {
				if event == name {
					return data.join("\n");
				}
				event.clear();
				data.clear();
			}
		}
	}
}

#[test]
fn preview_follows_the_cursor() {
	let workspace = Workspace::new(
		"preview-cursor",
		&[("nml.toml", ""), ("a.nml", "# A\n"), ("b.nml", "# B\n")],
	);
	let client = Client::start(Some(&workspace.0));
	let a = workspace.url("a.nml");
	let params = serde_json::to_value(lsp_types::ExecuteCommandParams {
		command: PREVIEW_COMMAND.into(),
		arguments: vec![a.as_str().into()],
		work_done_progress_params: Default::default(),
	})
	.unwrap();
	let url = client.request(ExecuteCommand::METHOD, params);
	let url = url.as_str().unwrap();
	fetch(url);
	let mut events = Events::open(url, "a.nml");
	// Listening once an edit arrives.
	client.open(&a, "# A\nLine é x.\n");
	client.diagnostics();
	assert!(events.next_named("main").contains("Line é x."));

	let cursor = |url: &Url, line, character| {
		let params = TextDocumentPositionParams {
			text_document: TextDocumentIdentifier::new(uri(url)),
			position: position(line, character),
		};
		let notification = Notification::new(CURSOR.into(), params);
		client.connection.sender.send(notification.into()).unwrap();
	};
	// Positions count UTF-16 units, offsets bytes: `é` is one unit and two bytes.
	cursor(&a, 1, 7);
	assert_eq!(events.next_named("scroll"), "12");
	cursor(&a, 1, 0);
	assert_eq!(events.next_named("scroll"), "4");
	// Documents that are not open, or not shown, send nothing; the next one arrives.
	cursor(&workspace.url("b.nml"), 0, 0);
	cursor(&a, 1, 2);
	assert_eq!(events.next_named("scroll"), "6");
}

#[test]
fn std_modules_are_written() {
	let workspace = Workspace::new("std-written", &[("nml.toml", "")]);
	let client = Client::start(Some(&workspace.0));
	// Answered once the server is up.
	let uri = workspace.url("a.nml");
	client.request(
		SemanticTokensFullRequest::METHOD,
		serde_json::json!({ "textDocument": { "uri": uri.as_str() } }),
	);
	for (name, content) in nml_lua::STD {
		let path = workspace
			.0
			.join(nml_lua::STD_DIR)
			.join(format!("{name}.nml"));
		assert_eq!(fs::read_to_string(path).unwrap(), *content);
	}
}

#[test]
fn definition_of_syntax_and_modules() {
	let kbd = ":: Keys.\n:lua\n```\nnml.rule {\n\tname = \"kbd\",\n\tatoms = { \":kbd{\", nml.capture(\"keys\", nml.inline), \"}\" },\n\thandler = function(m, out) out:content(m, \"keys\") end,\n}\n```\n";
	let workspace = Workspace::new(
		"definition-syntax",
		&[
			(
				"nml.toml",
				"exclude = [\"lib/**\"]\n[[module]]\nname = \"lib\"\nroot = \"lib\"\n",
			),
			("lib/kbd.nml", kbd),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("a.nml");
	let text = ":lua\n```\nnml.rule { name = \"shout\", atoms = { \":shout\" }, handler = function() end }\n```\n:import std.toc\n:import lib.kbd\n\n:toc Contents\n\nPress :kbd{**X**} :shout.\n";
	client.open(&page, text);
	client.diagnostics();

	let definition = |line, character| -> Option<lsp_types::Location> {
		let result = client.request(
			GotoDefinition::METHOD,
			serde_json::to_value(lsp_types::GotoDefinitionParams {
				text_document_position_params: at(&page, line, character),
				work_done_progress_params: Default::default(),
				partial_result_params: Default::default(),
			})
			.unwrap(),
		);
		serde_json::from_value(result).unwrap()
	};
	let place = |location: lsp_types::Location| {
		(
			location.uri.as_str().to_string(),
			location.range.start.line,
			location.range.start.character,
		)
	};
	let std_toc = Url::from_file_path(workspace.0.join(nml_lua::STD_DIR).join("toc.nml")).unwrap();
	let rule_line = |source: &str| {
		source
			.lines()
			.position(|line| line.starts_with("nml.rule {"))
			.unwrap() as u32
	};
	let toc_source = nml_lua::STD.iter().find(|(n, _)| *n == "toc").unwrap().1;

	// `:toc`: the rule in the std module's copy.
	assert_eq!(
		place(definition(7, 2).unwrap()),
		(std_toc.to_string(), rule_line(toc_source), 0)
	);
	// `:kbd{`: in the workspace's module, on any of its markup.
	let lib = workspace.url("lib/kbd.nml").to_string();
	assert_eq!(place(definition(9, 7).unwrap()), (lib.clone(), 3, 0));
	assert_eq!(place(definition(9, 10).unwrap()), (lib.clone(), 3, 0));
	// In its content, the content's own syntax: bold is built in.
	assert_eq!(definition(9, 13), None);
	// A rule of the page's prologue.
	assert_eq!(place(definition(9, 20).unwrap()), (page.to_string(), 2, 0));
	// The imports: the modules' files, std's copy included.
	assert_eq!(
		place(definition(4, 10).unwrap()),
		(std_toc.to_string(), 0, 0)
	);
	assert_eq!(place(definition(5, 10).unwrap()), (lib, 0, 0));
	// Built-in syntax, and plain text.
	assert_eq!(definition(9, 11), None);
	assert_eq!(definition(9, 2), None);
}

#[test]
fn modules_are_documented() {
	let workspace = Workspace::new(
		"module-docs",
		&[
			(
				"nml.toml",
				"exclude = [\"lib/**\"]\n[[module]]\nname = \"lib\"\nroot = \"lib\"\n",
			),
			("lib/plain.nml", "No documentation.\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let page = workspace.url("a.nml");
	client.open(&page, ":import std.toc\n:import lib.plain\n\n:toc\n");
	client.diagnostics();
	let hover = |line, character| -> Option<String> {
		let result = client.request(
			HoverRequest::METHOD,
			serde_json::to_value(HoverParams {
				text_document_position_params: at(&page, line, character),
				work_done_progress_params: Default::default(),
			})
			.unwrap(),
		);
		let hover: Option<lsp_types::Hover> = serde_json::from_value(result).unwrap();
		hover.map(|hover| match hover.contents {
			lsp_types::HoverContents::Markup(markup) => markup.value,
			_ => unreachable!(),
		})
	};
	let toc = hover(0, 10).unwrap();
	let toc_source = nml_lua::STD.iter().find(|(n, _)| *n == "toc").unwrap().1;
	assert!(
		toc.starts_with(&format!(
			"**std.toc**\n\n`std/toc.nml`\n\n{}",
			nml_lang::module_doc(toc_source)
		)),
		"{toc}"
	);
	assert!(
		toc.ends_with("**Syntax**\n\n* `toc`: **Table of contents** of the document, with an optional title: `:toc Contents`."),
		"{toc}"
	);
	// Without documentation or syntax: where it is.
	assert_eq!(hover(1, 10).unwrap(), "**lib.plain**\n\n`lib/plain.nml`");
	// The rest of the import is the rule's own documentation.
	assert!(hover(0, 2).unwrap().contains("**Import**"));
	// The syntax a module adds is documented too.
	assert!(hover(3, 1).unwrap().starts_with("**Table of contents**"));

	// Completed modules carry their documentation.
	client.change(&page, ":import std.");
	client.diagnostics();
	let params = lsp_types::CompletionParams {
		text_document_position: at(&page, 0, 12),
		work_done_progress_params: Default::default(),
		partial_result_params: Default::default(),
		context: None,
	};
	let result = client.request(Completion::METHOD, serde_json::to_value(params).unwrap());
	let items: Vec<lsp_types::CompletionItem> = serde_json::from_value(result).unwrap();
	let toc = items.iter().find(|item| item.label == "std.toc").unwrap();
	let Some(lsp_types::Documentation::MarkupContent(doc)) = &toc.documentation else {
		panic!("{toc:?}");
	};
	assert_eq!(doc.value, nml_lang::module_doc(toc_source));
}

#[test]
fn run_blocks_on_request() {
	let workspace = Workspace::new(
		"runs",
		&[
			("nml.toml", "[run.sh]\ncommand = [\"sh\"]\n"),
			(
				"a.nml",
				"Intro.\n\n:run #plot\n```sh\necho hello\nprintf x > \"$NML_OUT/p.svg\"\n```\n\n\
				![Plot](run:plot)\n\n:run\n```sh\necho bad >&2\nexit 2\n```\n",
			),
		],
	);
	let client = Client::start_full(
		Some(&workspace.0),
		serde_json::json!({ "luals": false }),
		serde_json::json!({ "window": { "showDocument": { "support": true } } }),
	);
	let a = workspace.url("a.nml");
	// Saving builds, without running.
	client.save(&a);
	client.open(&a, &fs::read_to_string(workspace.0.join("a.nml")).unwrap());
	let diagnostics = client.diagnostics();
	assert!(diagnostics.diagnostics.is_empty(), "{diagnostics:?}");
	assert!(!workspace.0.join(".nml/runs").exists());

	let lenses = |client: &Client| -> Vec<(u32, String, String)> {
		let params = serde_json::json!({ "textDocument": { "uri": a.as_str() } });
		let result = client.request(lsp_types::request::CodeLensRequest::METHOD, params);
		let lenses: Vec<lsp_types::CodeLens> = serde_json::from_value(result).unwrap();
		(lenses.into_iter())
			.map(|lens| {
				let command = lens.command.unwrap();
				(lens.range.start.line, command.title, command.command)
			})
			.collect()
	};
	let shown = |lenses: Vec<(u32, String, String)>| -> Vec<(u32, String, String)> {
		// Durations vary.
		(lenses.into_iter())
			.map(|(line, title, command)| {
				let title = match title.split_once(" in ").or(title.split_once(" after ")) {
					Some((status, rest)) => {
						format!("{status} ·{}", rest.split_once(" ·").unwrap().1)
					}
					None => title,
				};
				(line, title, command)
			})
			.collect()
	};
	let lens =
		|line: u32, title: &str, command: &str| (line, title.to_string(), command.to_string());
	assert_eq!(
		lenses(&client),
		[
			lens(2, "▶ Run", "nml.run"),
			lens(2, "▶ Run all (2 not run)", "nml.runAll"),
			lens(10, "▶ Run", "nml.run"),
		]
	);

	// One block, then the document is diagnosed again with its result.
	let params = serde_json::json!({ "command": "nml.run", "arguments": [a.as_str(), 2] });
	client.request(ExecuteCommand::METHOD, params);
	let diagnostics = client.diagnostics();
	assert!(diagnostics.diagnostics.is_empty(), "{diagnostics:?}");
	assert_eq!(
		shown(lenses(&client)),
		[
			lens(2, "✓ Completed · ▶ Run again", "nml.run"),
			lens(2, "≡ Output", "nml.showRunOutput"),
			lens(2, "▶ Run all (1 not run)", "nml.runAll"),
			lens(10, "▶ Run", "nml.run"),
		]
	);
	let hover = |line, character| {
		let result = client.request(
			HoverRequest::METHOD,
			serde_json::to_value(lsp_types::HoverParams {
				text_document_position_params: at(&a, line, character),
				work_done_progress_params: Default::default(),
			})
			.unwrap(),
		);
		let hover: Option<lsp_types::Hover> = serde_json::from_value(result).unwrap();
		hover.map(|hover| {
			let lsp_types::HoverContents::Markup(markup) = hover.contents else {
				unreachable!()
			};
			markup.value
		})
	};
	let value = hover(2, 7).unwrap();
	assert!(
		value.starts_with("**Run** `#plot` with `sh`: completed in "),
		"{value}"
	);
	assert!(
		value.ends_with("\n\nFiles: `p.svg`\n\nOutput:\n```text\nhello\n```"),
		"{value}"
	);

	// The others: the failure is an error of the document.
	let params = serde_json::json!({ "command": "nml.runAll", "arguments": [a.as_str()] });
	client.request(ExecuteCommand::METHOD, params);
	let diagnostics = client.diagnostics();
	assert_eq!(diagnostics.diagnostics.len(), 1, "{diagnostics:?}");
	assert_eq!(
		diagnostics.diagnostics[0].code,
		Some(NumberOrString::String("NML3017".into()))
	);
	assert_eq!(diagnostics.diagnostics[0].message, "the run failed: bad");
	assert_eq!(
		shown(lenses(&client)),
		[
			lens(2, "✓ Completed · ▶ Run again", "nml.run"),
			lens(2, "≡ Output", "nml.showRunOutput"),
			lens(2, "▶ Run all (1 failed)", "nml.runAll"),
			lens(10, "✗ Failed · ▶ Run again", "nml.run"),
			lens(10, "≡ Output", "nml.showRunOutput"),
		]
	);
	let value = hover(10, 2).unwrap();
	assert!(
		value.starts_with("**Run** with `sh`: failed after "),
		"{value}"
	);
	assert!(value.ends_with("Errors:\n```text\nbad\n```"), "{value}");
	// Only on the first line of a block: the fence has the syntax's documentation.
	let value = hover(11, 2).unwrap();
	assert!(value.starts_with("**Run** code with a runner"), "{value}");

	// The whole output, for clients that show it themselves.
	let output = client.request(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.runOutput", "arguments": [a.as_str(), 10] }),
	);
	assert_eq!(output["status"], "failed");
	assert_eq!(output["runner"], "sh");
	assert_eq!(output["name"], serde_json::Value::Null);
	assert_eq!(output["stdout"], "");
	assert_eq!(output["stderr"], "bad\n");
	assert_eq!(output["message"], "bad");
	let stderr = Url::parse(output["stderr_uri"].as_str().unwrap()).unwrap();
	assert_eq!(
		fs::read_to_string(stderr.to_file_path().unwrap()).unwrap(),
		"bad\n"
	);
	let output = client.request(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.runOutput", "arguments": [a.as_str(), 2] }),
	);
	assert_eq!(output["status"], "completed");
	assert_eq!(output["name"], "plot");
	assert_eq!(output["stdout"], "hello\n");
	assert_eq!(output["files"], serde_json::json!(["p.svg"]));

	// Or the client opens the files: only those with something in them.
	client.request(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.showRunOutput", "arguments": [a.as_str(), 2] }),
	);
	let request = client.server_request("window/showDocument");
	let params: lsp_types::ShowDocumentParams = serde_json::from_value(request.params).unwrap();
	assert!(
		params.uri.as_str().ends_with("/stdout.txt"),
		"{:?}",
		params.uri
	);
	let stdout = Url::parse(params.uri.as_str())
		.unwrap()
		.to_file_path()
		.unwrap();
	assert_eq!(fs::read_to_string(stdout).unwrap(), "hello\n");

	let error = client.request_error(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.run", "arguments": [a.as_str(), 5] }),
	);
	assert_eq!(error, "no `:run` block starts on line 6");
	drop(client);

	// A client that cannot open documents is told to use `nml.runOutput`.
	let client = Client::start(Some(&workspace.0));
	client.open(&a, &fs::read_to_string(workspace.0.join("a.nml")).unwrap());
	client.diagnostics();
	let error = client.request_error(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.showRunOutput", "arguments": [a.as_str(), 2] }),
	);
	assert_eq!(
		error,
		"the editor cannot open documents: `nml.runOutput` gives the output"
	);
}

#[test]
fn workspace_symbols() {
	let workspace = Workspace::new(
		"symbols",
		&[
			("nml.toml", ""),
			(
				"guide.nml",
				"# Getting started {#start}\n\nText.\n\n:export version = 1.2\n",
			),
			(
				"lib/parts.nml",
				":set nml.reference_key = parts\n# Parts {#parts}\n\n:anchor here\n",
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let guide = workspace.url("guide.nml");
	client.save(&guide);
	// Unsaved: a new heading, and the old one renamed.
	client.open(
		&guide,
		"# Getting started {#begin}\n\n## Install {#install}\n\n:export version = 1.2\n",
	);
	client.diagnostics();
	let symbols = |query: &str| -> Vec<(String, lsp_types::SymbolKind, String, u32)> {
		let result = client.request(
			lsp_types::request::WorkspaceSymbolRequest::METHOD,
			serde_json::json!({ "query": query }),
		);
		let symbols: Vec<lsp_types::SymbolInformation> = serde_json::from_value(result).unwrap();
		(symbols.into_iter())
			.map(|symbol| {
				let uri = symbol.location.uri.as_str().to_string();
				let file = uri.rsplit('/').next().unwrap().to_string();
				(
					symbol.name,
					symbol.kind,
					file,
					symbol.location.range.start.line,
				)
			})
			.collect()
	};
	use lsp_types::SymbolKind as K;
	let symbol =
		|name: &str, kind, file: &str, line| (name.to_string(), kind, file.to_string(), line);
	assert_eq!(
		symbols(""),
		[
			symbol("guide.nml (Getting started)", K::FILE, "guide.nml", 0),
			symbol("lib/parts.nml (Parts)", K::FILE, "parts.nml", 0),
			symbol("Getting started (guide#begin)", K::STRING, "guide.nml", 0),
			symbol("Install (guide#install)", K::STRING, "guide.nml", 2),
			symbol("guide.version = 1.2", K::VARIABLE, "guide.nml", 4),
			symbol("Parts (parts#parts)", K::STRING, "parts.nml", 1),
			symbol("here (parts#here)", K::KEY, "parts.nml", 3),
		]
	);
	assert_eq!(
		symbols("install"),
		[symbol("Install (guide#install)", K::STRING, "guide.nml", 2)]
	);
	assert_eq!(
		symbols("parts.nml"),
		[symbol("lib/parts.nml (Parts)", K::FILE, "parts.nml", 0)]
	);
}

#[test]
fn folding_ranges() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/fold.nml").unwrap();
	client.open(
		&url,
		"# One\n\nText.\n\n## Two\n\n * a\n * b\n ** c\n\n:: x\n:: y\n\n\
		```rust\nfn f() {}\n```\n\n\
		> quoted\n> more\n\n\
		# Three\n\nA **bold\nline**.\n\n\n",
	);
	client.diagnostics();
	let result = client.request(
		lsp_types::request::FoldingRangeRequest::METHOD,
		serde_json::json!({ "textDocument": { "uri": url.as_str() } }),
	);
	let folds: Vec<lsp_types::FoldingRange> = serde_json::from_value(result).unwrap();
	let folds: Vec<_> = (folds.iter())
		.map(|fold| {
			let kind = match &fold.kind {
				Some(lsp_types::FoldingRangeKind::Region) => "section",
				Some(lsp_types::FoldingRangeKind::Comment) => "comment",
				_ => "block",
			};
			(fold.start_line, fold.end_line, kind)
		})
		.collect();
	assert_eq!(
		folds,
		[
			// Up to the next heading of its level, without the blank lines.
			(0, 18, "section"),
			(4, 18, "section"),
			(6, 8, "block"),
			(10, 11, "comment"),
			(13, 15, "block"),
			(17, 18, "block"),
			// To the last line with content; bold across lines does not fold.
			(20, 23, "section"),
		]
	);
}

/// Applies the edits of a `workspace/applyEdit` to an ASCII text.
fn apply_edits(text: &str, request: Request) -> String {
	let params: lsp_types::ApplyWorkspaceEditParams =
		serde_json::from_value(request.params).unwrap();
	let edits = params.edit.changes.unwrap().into_values().next().unwrap();
	let offset = |position: lsp_types::Position| {
		let start: usize = text
			.split_inclusive('\n')
			.take(position.line as usize)
			.map(str::len)
			.sum();
		start + position.character as usize
	};
	let mut edits: Vec<_> = (edits.into_iter())
		.map(|edit| {
			(
				offset(edit.range.start)..offset(edit.range.end),
				edit.new_text,
			)
		})
		.collect();
	edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
	let mut out = text.to_string();
	for (range, new) in edits {
		out.replace_range(range, &new);
	}
	out
}

#[test]
fn section_structure() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/outline.nml").unwrap();
	let text = "# A\n\na\n\n## A1\n\n```\n# not a heading\n```\n\n## A2\n\n### A2x\n\n# B\n\nb";
	client.open(&url, text);
	client.diagnostics();
	let run = |command: &str, line: u32| -> String {
		let params = serde_json::json!({ "command": command, "arguments": [url.as_str(), line] });
		client.request(ExecuteCommand::METHOD, params);
		apply_edits(text, client.server_request("workspace/applyEdit"))
	};
	// From inside a section: the heading above. The code block's `#` is not a heading.
	assert_eq!(
		run("nml.demote", 5),
		"# A\n\na\n\n### A1\n\n```\n# not a heading\n```\n\n## A2\n\n### A2x\n\n# B\n\nb"
	);
	assert_eq!(
		run("nml.promote", 10),
		"# A\n\na\n\n## A1\n\n```\n# not a heading\n```\n\n# A2\n\n## A2x\n\n# B\n\nb"
	);
	assert_eq!(
		run("nml.moveDown", 4),
		"# A\n\na\n\n## A2\n\n### A2x\n\n## A1\n\n```\n# not a heading\n```\n\n# B\n\nb"
	);
	assert_eq!(
		run("nml.moveUp", 10),
		"# A\n\na\n\n## A2\n\n### A2x\n\n## A1\n\n```\n# not a heading\n```\n\n# B\n\nb"
	);
	// The last section, without a final line break.
	// The last section, without a final line break: the blank lines between sections stay.
	assert_eq!(
		run("nml.moveUp", 14),
		"# B\n\nb\n\n# A\n\na\n\n## A1\n\n```\n# not a heading\n```\n\n## A2\n\n### A2x"
	);
	let error = |command: &str, line: u32| {
		let params = serde_json::json!({ "command": command, "arguments": [url.as_str(), line] });
		client.request_error(ExecuteCommand::METHOD, params)
	};
	assert_eq!(
		error("nml.promote", 0),
		"a level 1 heading cannot be promoted"
	);
	assert_eq!(
		error("nml.moveUp", 4),
		"no section of the same level before this one"
	);
	assert_eq!(
		error("nml.moveDown", 12),
		"no section of the same level after this one"
	);

	// Code actions on a heading's line, those that apply.
	let actions = |line: u32| -> Vec<String> {
		let result = client.request(
			CodeActionRequest::METHOD,
			serde_json::json!({
				"textDocument": { "uri": url.as_str() },
				"range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } },
				"context": { "diagnostics": [] },
			}),
		);
		let actions: Vec<lsp_types::CodeActionOrCommand> = serde_json::from_value(result).unwrap();
		(actions.into_iter())
			.map(|action| match action {
				lsp_types::CodeActionOrCommand::CodeAction(action) => action.title,
				lsp_types::CodeActionOrCommand::Command(command) => command.title,
			})
			.collect()
	};
	assert_eq!(
		actions(4),
		[
			"Promote the section",
			"Demote the section",
			"Move the section down"
		]
		.map(String::from)
	);
	assert!(actions(5).is_empty());
}

#[test]
fn tables_are_aligned() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/tables.nml").unwrap();
	let text = "Text | not a table.\n\n:table #t Prices\n|Tea|3|\n|Coffee|4|\n\n\
		| a |[hspan=2] b |\n| c | d | e |\n\n> quoted:\n> |x|yy|\n\n|done   |ok |\n";
	client.open(&url, text);
	client.diagnostics();
	let result = client.request(
		lsp_types::request::Formatting::METHOD,
		serde_json::json!({
			"textDocument": { "uri": url.as_str() },
			"options": { "tabSize": 4, "insertSpaces": false },
		}),
	);
	let edits: Vec<lsp_types::TextEdit> = serde_json::from_value(result).unwrap();
	let params = serde_json::json!({
		"edit": { "changes": { url.as_str(): edits } },
	});
	let formatted = apply_edits(
		text,
		Request::new(RequestId::from(0), String::new(), params),
	);
	assert_eq!(
		formatted,
		"Text | not a table.\n\n:table #t Prices\n| Tea    | 3   |\n| Coffee | 4   |\n\n\
		| a |[hspan=2] b |\n| c | d | e |\n\n> quoted:\n> | x   | yy  |\n\n| done | ok  |\n"
	);

	// Only the table in the range.
	let result = client.request(
		lsp_types::request::RangeFormatting::METHOD,
		serde_json::json!({
			"textDocument": { "uri": url.as_str() },
			"range": { "start": { "line": 12, "character": 0 }, "end": { "line": 12, "character": 2 } },
			"options": { "tabSize": 4, "insertSpaces": false },
		}),
	);
	let edits: Vec<lsp_types::TextEdit> = serde_json::from_value(result).unwrap();
	assert_eq!(edits.len(), 1);
	assert_eq!(edits[0].new_text, "| done | ok  |");
}

#[test]
fn progress_and_checkboxes() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/tasks.nml").unwrap();
	let text = "# Plan [%]\n\n * Ship [/]\n ** [x] a\n ** [ ] b\n ** [X] c\n";
	client.open(&url, text);
	client.diagnostics();
	let params = lsp_types::InlayHintParams {
		text_document: TextDocumentIdentifier::new(uri(&url)),
		range: lsp_types::Range::new(position(0, 0), position(9, 0)),
		work_done_progress_params: Default::default(),
	};
	let result = client.request(
		InlayHintRequest::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	let hints: Vec<lsp_types::InlayHint> = serde_json::from_value(result).unwrap();
	let hints: Vec<_> = (hints.into_iter())
		.map(|hint| {
			let lsp_types::InlayHintLabel::String(label) = hint.label else {
				unreachable!()
			};
			(hint.position, label)
		})
		.collect();
	assert_eq!(
		hints,
		[
			(position(0, 10), "[66%]".to_string()),
			(position(2, 11), "[2/3]".to_string())
		]
	);

	// Toggling a checkbox: done if it was not, not done if it was.
	let toggle = |line: u32| -> Vec<(lsp_types::Range, String)> {
		let result = client.request(
			CodeActionRequest::METHOD,
			serde_json::json!({
				"textDocument": { "uri": url.as_str() },
				"range": { "start": { "line": line, "character": 3 }, "end": { "line": line, "character": 3 } },
				"context": { "diagnostics": [] },
			}),
		);
		let actions: Vec<lsp_types::CodeActionOrCommand> = serde_json::from_value(result).unwrap();
		(actions.into_iter())
			.filter_map(|action| match action {
				lsp_types::CodeActionOrCommand::CodeAction(action)
					if action.title == "Toggle the checkbox" =>
				{
					let edits = action
						.edit
						.unwrap()
						.changes
						.unwrap()
						.into_values()
						.next()
						.unwrap();
					Some((edits[0].range, edits[0].new_text.clone()))
				}
				_ => None,
			})
			.collect()
	};
	let range = |line| lsp_types::Range::new(position(line, 4), position(line, 7));
	assert_eq!(toggle(3), [(range(3), "[ ]".to_string())]);
	assert_eq!(toggle(4), [(range(4), "[x]".to_string())]);
	assert_eq!(toggle(5), [(range(5), "[ ]".to_string())]);
	assert!(toggle(2).is_empty());
}

#[test]
fn footnotes_in_the_editor() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/notes.nml").unwrap();
	client.open(
		&url,
		"Text[^src] and [^\n\n[^src]: From *the* book.\n[^other]: Another.\n",
	);
	client.diagnostics();
	let result = client.request(
		HoverRequest::METHOD,
		serde_json::to_value(lsp_types::HoverParams {
			text_document_position_params: at(&url, 0, 7),
			work_done_progress_params: Default::default(),
		})
		.unwrap(),
	);
	let hover: lsp_types::Hover = serde_json::from_value(result).unwrap();
	let lsp_types::HoverContents::Markup(markup) = hover.contents else {
		unreachable!()
	};
	assert_eq!(markup.value, "**Note** `[^src]`\n\nFrom *the* book.");

	let result = client.request(
		GotoDefinition::METHOD,
		serde_json::to_value(GotoDefinitionParams {
			text_document_position_params: at(&url, 0, 7),
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		})
		.unwrap(),
	);
	let location: lsp_types::Location = serde_json::from_value(result).unwrap();
	assert_eq!(
		location.range,
		lsp_types::Range::new(position(2, 2), position(2, 5))
	);

	let result = client.request(
		Completion::METHOD,
		serde_json::json!({
			"textDocument": { "uri": url.as_str() },
			"position": { "line": 0, "character": 17 },
		}),
	);
	let items: Vec<lsp_types::CompletionItem> = serde_json::from_value(result).unwrap();
	let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
	assert_eq!(labels, ["other", "src"]);
}

#[test]
fn tangle_command() {
	let workspace = Workspace::new(
		"tangle",
		&[
			("nml.toml", ""),
			("a.nml", "```sh[tangle=out/run.sh]\necho hi\n```\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let result = client.request(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.tangle", "arguments": [] }),
	);
	assert_eq!(
		result,
		serde_json::json!({ "written": ["out/run.sh"], "unchanged": [] })
	);
	assert_eq!(
		fs::read_to_string(workspace.0.join("out/run.sh")).unwrap(),
		"echo hi\n"
	);
}

#[test]
fn agenda() {
	let workspace = Workspace::new(
		"agenda",
		&[
			("nml.toml", "exclude = [\"lib/**\"]\n"),
			(
				"plan.nml",
				"# TODO Release DEADLINE <2026-11-20>\n\n:include /lib/more\n",
			),
			("lib/more.nml", " * [x] Old <2026-01-01>\n"),
			("notes.nml", " * [ ] Saved\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let notes = workspace.url("notes.nml");
	client.save(&notes);
	// Unsaved: another task.
	client.open(
		&notes,
		" * [ ] Saved\n * [ ] Unsaved SCHEDULED <2026-11-02>\n",
	);
	client.diagnostics();
	let result = client.request("nml/agenda", serde_json::Value::Null);
	let tasks: Vec<_> = (result.as_array().unwrap().iter())
		.map(|task| {
			let file = task["uri"]
				.as_str()
				.unwrap()
				.rsplit('/')
				.next()
				.unwrap()
				.to_string();
			let line = task["range"]["start"]["line"].as_u64().unwrap();
			let when = (task["deadline"].as_str())
				.or(task["scheduled"].as_str())
				.or(task["date"].as_str())
				.unwrap_or("-")
				.to_string();
			(
				task["unit"].as_str().unwrap().to_string(),
				task["state"].as_str().unwrap().to_string(),
				task["title"].as_str().unwrap().to_string(),
				when,
				file,
				line,
			)
		})
		.collect();
	let task = |unit: &str, state: &str, title: &str, when: &str, file: &str, line| {
		(
			unit.to_string(),
			state.to_string(),
			title.to_string(),
			when.to_string(),
			file.to_string(),
			line,
		)
	};
	assert_eq!(
		tasks,
		[
			// The included file's task, once.
			task("lib/more.nml", "done", "Old", "2026-01-01", "more.nml", 0),
			task("notes.nml", "todo", "Saved", "-", "notes.nml", 0),
			task("notes.nml", "todo", "Unsaved", "2026-11-02", "notes.nml", 1),
			task("plan.nml", "TODO", "Release", "2026-11-20", "plan.nml", 0),
		]
	);

	// Toggling: a checkbox, and a heading's state.
	let toggle = |url: &Url, text: &str, line: u32| {
		let params =
			serde_json::json!({ "command": "nml.toggleTask", "arguments": [url.as_str(), line] });
		client.request(ExecuteCommand::METHOD, params);
		apply_edits(text, client.server_request("workspace/applyEdit"))
	};
	assert_eq!(
		toggle(
			&notes,
			" * [ ] Saved\n * [ ] Unsaved SCHEDULED <2026-11-02>\n",
			1
		),
		" * [ ] Saved\n * [x] Unsaved SCHEDULED <2026-11-02>\n"
	);
	let plan = workspace.url("plan.nml");
	let text = "# TODO Release DEADLINE <2026-11-20>\n\n:include /lib/more\n";
	client.open(&plan, text);
	client.diagnostics();
	assert_eq!(toggle(&plan, text, 0), text.replace("TODO", "DONE"));
	let error = client.request_error(
		ExecuteCommand::METHOD,
		serde_json::json!({ "command": "nml.toggleTask", "arguments": [plan.as_str(), 1] }),
	);
	assert_eq!(error, "no task on line 2");
}

#[test]
fn run_sessions_on_request() {
	let workspace = Workspace::new(
		"sessions",
		&[
			("nml.toml", "[run.sh]\ncommand = [\"sh\"]\n"),
			(
				"a.nml",
				":run[session=s]\n```sh\nx=5\necho one\n```\n\n:run[session=s]\n```sh\necho \"x is $x\"\n```\n",
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let a = workspace.url("a.nml");
	client.open(&a, &fs::read_to_string(workspace.0.join("a.nml")).unwrap());
	client.diagnostics();
	// The second block: the first runs before it, on the same thread.
	let params = serde_json::json!({ "command": "nml.run", "arguments": [a.as_str(), 6] });
	client.request(ExecuteCommand::METHOD, params);
	let output = |line: u32| loop {
		let output = client.request(
			ExecuteCommand::METHOD,
			serde_json::json!({ "command": "nml.runOutput", "arguments": [a.as_str(), line] }),
		);
		if output["status"] != "running" && output["status"] != "not run" {
			break output;
		}
		std::thread::sleep(Duration::from_millis(20));
	};
	assert_eq!(output(0)["stdout"], "one\n");
	let second = output(6);
	assert_eq!(second["status"], "completed");
	assert_eq!(second["stdout"], "x is 5\n");
}

impl Client {
	/// The next notification of the server with this method, among what it sent.
	fn notification(&self, method: &str) -> serde_json::Value {
		loop {
			let message = self.pending.borrow_mut().pop_front();
			let message = message.unwrap_or_else(|| self.receive());
			if let Message::Notification(notification) = message
				&& notification.method == method
			{
				return notification.params;
			}
		}
	}
}

#[test]
fn preview_lays_pages_out() {
	let workspace = Workspace::new(
		"screen",
		&[
			("nml.toml", ""),
			("a.nml", "# A\nSee [[b#]].\n\n![A pixel](pixel.png)\n"),
			("b.nml", "# B\n"),
		],
	);
	let pixel = image::RgbaImage::from_pixel(30, 20, image::Rgba([255, 0, 0, 255]));
	pixel.save(workspace.0.join("pixel.png")).unwrap();
	let client = Client::start(Some(&workspace.0));
	let url = workspace.url("a.nml");
	client.open(&url, "# Title\nSee [[b#]].\n\n![A pixel](pixel.png)\n");
	client.diagnostics();
	let screen = client.request(
		screen::PREVIEW,
		serde_json::json!({
			"textDocument": { "uri": url.as_str() },
			"width": 40,
			"cell": { "width": 10, "height": 10 },
		}),
	);
	assert_eq!(screen["title"], "Title");
	let lines: Vec<&str> = (screen["lines"].as_array().unwrap().iter())
		.map(|line| line.as_str().unwrap())
		.collect();
	assert_eq!(lines, ["1. Title", "━━━━━━━━", "", "See B.", "", "", ""]);
	assert!(
		(screen["highlights"].as_array().unwrap().iter())
			.any(|h| h == &serde_json::json!([3, 4, 5, "Link"])),
		"{screen}"
	);
	// With where the reference is written, for editors to go to its definition.
	assert_eq!(
		screen["links"][0].as_array().unwrap()[..4],
		serde_json::json!([3, 4, 5, "b.html"]).as_array().unwrap()[..]
	);
	assert_eq!(
		screen["links"][0][4],
		serde_json::json!({
			"uri": url.as_str(),
			"range": { "start": { "line": 1, "character": 4 }, "end": { "line": 1, "character": 10 } },
		})
	);
	let image = &screen["images"][0];
	assert_eq!(
		(&image["line"], &image["width"], &image["height"]),
		(&5.into(), &3.into(), &2.into())
	);
	assert_eq!(
		image["path"],
		workspace.0.join("pixel.png").to_str().unwrap()
	);
	// Without images, their text; taller than the most rows, scaled down.
	let screen_with = |extra: serde_json::Value| {
		let mut params = serde_json::json!({
			"textDocument": { "uri": url.as_str() },
			"width": 40,
			"cell": { "width": 10, "height": 10 },
		});
		params
			.as_object_mut()
			.unwrap()
			.extend(extra.as_object().unwrap().clone());
		client.request(screen::PREVIEW, params)
	};
	let text = screen_with(serde_json::json!({ "images": false }));
	assert_eq!(text["lines"][5], "[image: A pixel]");
	assert_eq!(text["images"], serde_json::json!([]));
	let small = screen_with(serde_json::json!({ "maxHeight": 1 }));
	let image = &small["images"][0];
	// 30 by 20 pixels in one row: 2 × 1 cells keep its proportions best.
	assert_eq!((&image["width"], &image["height"]), (&2.into(), &1.into()));
	// The heading's block is on the first line of the source, the paragraph's on the second.
	let blocks = screen["blocks"].as_array().unwrap();
	assert!(blocks.contains(&serde_json::json!([0, 0])), "{blocks:?}");
	assert!(blocks.contains(&serde_json::json!([3, 1])), "{blocks:?}");
}

#[test]
fn images_are_drawn_into_pngs() {
	if which("dot").is_none() {
		assert!(
			std::env::var_os("NML_REQUIRE_RENDERERS").is_none(),
			"no dot, but NML_REQUIRE_RENDERERS is set"
		);
		eprintln!("skipped: no dot");
		return;
	}
	let workspace = Workspace::new(
		"images",
		&[
			("nml.toml", ""),
			(
				"page.nml",
				"![A pixel](pixel.png)\n\n![A photo](photo.jpg)\n\n:graph\n```\ndigraph { a -> b }\n```\n\n![Elsewhere](https://example.org/a.png)\n",
			),
		],
	);
	let pixel = image::RgbaImage::from_pixel(3, 2, image::Rgba([255, 0, 0, 255]));
	pixel.save(workspace.0.join("pixel.png")).unwrap();
	let photo = image::RgbImage::from_pixel(5, 4, image::Rgb([0, 0, 255]));
	photo.save(workspace.0.join("photo.jpg")).unwrap();

	let client = Client::start(Some(&workspace.0));
	let url = workspace.url("page.nml");
	client.open(
		&url,
		&fs::read_to_string(workspace.0.join("page.nml")).unwrap(),
	);
	client.diagnostics();
	let params = serde_json::json!({
		"textDocument": { "uri": url.as_str() },
		"color": "#d0d0d0",
		"em": 20,
	});

	// The PNG is shown as it is; the others are drawn, and the client told when they are.
	let images = client.request(images::IMAGES, params.clone());
	let images = images.as_array().unwrap();
	assert_eq!(images.len(), 3, "{images:?}");
	assert_eq!(images[0]["kind"], "image");
	assert_eq!(images[0]["status"], "ready");
	assert_eq!(images[0]["range"]["start"]["line"], 0);
	assert_eq!(
		images[0]["path"],
		workspace.0.join("pixel.png").to_str().unwrap()
	);
	assert_eq!(
		(images[0]["width"].clone(), images[0]["height"].clone()),
		(3.into(), 2.into())
	);
	assert_eq!(images[1]["status"], "pending");
	assert_eq!(images[2]["kind"], "graph");
	assert_eq!(images[2]["block"], true);
	assert_eq!(images[2]["status"], "pending");

	let mut images = Vec::new();
	for _ in 0..10 {
		let changed = client.notification(images::IMAGES_CHANGED);
		assert_eq!(changed["uri"], url.as_str());
		images = client
			.request(images::IMAGES, params.clone())
			.as_array()
			.unwrap()
			.clone();
		if images.iter().all(|image| image["status"] == "ready") {
			break;
		}
	}
	assert_eq!(
		(images[1]["width"].clone(), images[1]["height"].clone()),
		(5.into(), 4.into())
	);
	for image in &images[1..] {
		let path = Path::new(image["path"].as_str().unwrap());
		assert!(
			path.starts_with(workspace.0.join(".nml/images")),
			"{path:?}"
		);
		let (width, height) = ::image::image_dimensions(path).unwrap();
		assert_eq!(
			(image["width"].clone(), image["height"].clone()),
			(width.into(), height.into())
		);
	}
}

/// A program on the `PATH`.
fn which(program: &str) -> Option<PathBuf> {
	let path = std::env::var_os("PATH")?;
	std::env::split_paths(&path)
		.map(|dir| dir.join(program))
		.find(|path| path.is_file())
}

#[test]
fn renders_are_drawn_at_the_text_size() {
	for program in ["latex", "dvisvgm", "typst", "dot"] {
		if which(program).is_none() {
			assert!(
				std::env::var_os("NML_REQUIRE_RENDERERS").is_none(),
				"no {program}, but NML_REQUIRE_RENDERERS is set"
			);
			eprintln!("skipped: no {program}");
			return;
		}
	}
	let text = "Inline $x^2$.\n\n$$\\int_0^1 f(x)\\,dx$$\n\n:tex\n```\n\\LaTeX\n```\n\n:typst\n```\n$ sum_(i=1)^n i $\n```\n\n:graph\n```\ndigraph { a -> b }\n```\n";
	let workspace = Workspace::new("renders", &[("nml.toml", ""), ("page.nml", text)]);
	let client = Client::start(Some(&workspace.0));
	let url = workspace.url("page.nml");
	client.open(&url, text);
	client.diagnostics();
	let params = serde_json::json!({
		"textDocument": { "uri": url.as_str() },
		"color": "#ffffff",
		"em": 20,
	});
	let mut images = client
		.request(images::IMAGES, params.clone())
		.as_array()
		.unwrap()
		.clone();
	while images.iter().any(|image| image["status"] == "pending") {
		client.notification(images::IMAGES_CHANGED);
		images = client
			.request(images::IMAGES, params.clone())
			.as_array()
			.unwrap()
			.clone();
	}
	let kinds: Vec<_> = images
		.iter()
		.map(|image| {
			(
				image["kind"].as_str().unwrap(),
				image["block"].as_bool().unwrap(),
			)
		})
		.collect();
	assert_eq!(
		kinds,
		[
			("math", false),
			("math", true),
			("tex", true),
			("typst", true),
			("graph", true)
		],
		"{images:?}"
	);
	for image in &images {
		assert_eq!(image["status"], "ready", "{image:?}");
		if let Some(out) = std::env::var_os("NML_IMAGES_OUT") {
			let name = format!(
				"{}-{}.png",
				image["kind"].as_str().unwrap(),
				image["range"]["start"]["line"]
			);
			fs::copy(image["path"].as_str().unwrap(), Path::new(&out).join(name)).unwrap();
		}
	}
	// Inline math is about as tall as the text: an em of 20 pixels.
	let height = images[0]["height"].as_u64().unwrap();
	assert!((10..=30).contains(&height), "{height}");
}

#[test]
fn spelling() {
	let workspace = Workspace::new(
		"spelling",
		&[
			("nml.toml", "[spell]\nchecker = \"harper\"\n"),
			("a.nml", ""),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let url = workspace.url("a.nml");
	client.open(&url, "A speling mistake, and `cdoe`.\n");
	// NML's diagnostics first, then the checker's.
	let mut published = client.diagnostics();
	while published.diagnostics.is_empty() {
		published = client.diagnostics();
	}
	let [diagnostic] = published.diagnostics.as_slice() else {
		panic!("{published:?}")
	};
	assert_eq!(diagnostic.source.as_deref(), Some("harper"));
	assert_eq!(
		diagnostic.severity,
		Some(lsp_types::DiagnosticSeverity::INFORMATION)
	);
	assert_eq!(
		diagnostic.range,
		lsp_types::Range::new(position(0, 2), position(0, 9))
	);

	let params = lsp_types::CodeActionParams {
		text_document: TextDocumentIdentifier::new(uri(&url)),
		range: lsp_types::Range::new(position(0, 4), position(0, 4)),
		context: Default::default(),
		work_done_progress_params: Default::default(),
		partial_result_params: Default::default(),
	};
	let result = client.request(
		CodeActionRequest::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	let actions: Vec<lsp_types::CodeActionOrCommand> = serde_json::from_value(result).unwrap();
	let titles: Vec<_> = (actions.iter())
		.map(|action| match action {
			lsp_types::CodeActionOrCommand::CodeAction(action) => action.title.clone(),
			lsp_types::CodeActionOrCommand::Command(command) => command.title.clone(),
		})
		.collect();
	assert!(
		titles.contains(&"Replace with “spelling”".to_string()),
		"{titles:?}"
	);
	assert_eq!(
		titles.last().unwrap(),
		"Add “speling” to the workspace's words"
	);

	// Adding the word checks again, without it.
	let params = lsp_types::ExecuteCommandParams {
		command: spell::ADD_WORD_COMMAND.into(),
		arguments: vec!["speling".into()],
		work_done_progress_params: Default::default(),
	};
	client.request(
		ExecuteCommand::METHOD,
		serde_json::to_value(params).unwrap(),
	);
	let config = fs::read_to_string(workspace.0.join("nml.toml")).unwrap();
	assert_eq!(
		config,
		"[spell]\nwords = [\"speling\"]\nchecker = \"harper\"\n"
	);
	let mut published = client.diagnostics();
	while !published.diagnostics.is_empty() {
		published = client.diagnostics();
	}
}

#[test]
fn spelling_checker_that_does_not_start() {
	let workspace = Workspace::new(
		"spelling-missing",
		&[(
			"nml.toml",
			"[spell]\nchecker = \"grammalecte\"\n\n[spell.grammalecte]\npython = \"nml-no-such-python\"\n",
		)],
	);
	let client = Client::start(Some(&workspace.0));
	let request = loop {
		let message = client.receive();
		if let Message::Notification(notification) = message
			&& notification.method == "window/showMessage"
		{
			break notification;
		}
	};
	let message = request.params["message"].as_str().unwrap();
	assert!(
		message.starts_with("spelling is not checked: cannot run"),
		"{message}"
	);
}

#[test]
fn footnotes_conceal_as_their_number() {
	let client = Client::start(None);
	let url = Url::parse("file:///tmp/nml-lsp-none/a.nml").unwrap();
	client.open(
		&url,
		"a[^x] b[^y] c[^x]\n\n[^y]: Why.\n[^x]: Ex.\n[^z]: Unused.\n",
	);
	client.diagnostics();
	let params = serde_json::json!({ "textDocument": { "uri": url.as_str() } });
	let result = client.request(display::CONCEAL, params);
	let conceals: Vec<display::ConcealInfo> = serde_json::from_value(result).unwrap();
	let found: Vec<_> = (conceals.iter())
		.map(|conceal| {
			let range = (
				conceal.range.start.line,
				conceal.range.start.character,
				conceal.range.end.character,
			);
			(range, serde_json::to_value(&conceal.conceal_text).unwrap())
		})
		.collect();
	let footnote = |number: u32, name: &str| serde_json::json!({ "token": { "token": "footnote", "params": { "number": number, "name": name } } });
	let hidden = serde_json::json!({ "text": "" });
	assert_eq!(
		found,
		[
			((0, 1, 5), footnote(1, "x")),
			((0, 7, 11), footnote(2, "y")),
			((0, 13, 17), footnote(1, "x")),
			((2, 0, 5), footnote(2, "y")),
			((3, 0, 5), footnote(1, "x")),
			// Nothing refers to it: its markers are hidden.
			((4, 0, 2), hidden.clone()),
			((4, 3, 5), hidden),
		]
	);
}

#[test]
fn search_finds_sections() {
	let workspace = Workspace::new(
		"search",
		&[
			("nml.toml", "exclude = [\"parts/**\"]\n"),
			(
				"guide.nml",
				"# Guide\nIntro.\n\n## Incremental builds\nOnly what changed.\n:include parts/more\n",
			),
			("parts/more.nml", "\n## More\nChanged elsewhere.\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let guide = workspace.url("guide.nml");
	// The build on save, before the request.
	client.save(&guide);
	let result = client.request(
		search::SEARCH,
		serde_json::json!({ "query": "chang", "markers": ["<", ">"] }),
	);
	let results: Vec<search::SearchResult> = serde_json::from_value(result).unwrap();
	let mut found: Vec<_> = (results.iter())
		.map(|result| {
			(
				result.uri.clone(),
				result.line,
				result.title.as_str(),
				result.snippet.as_str(),
			)
		})
		.collect();
	found.sort();
	assert_eq!(
		found,
		[
			(
				guide.to_string(),
				3,
				"Incremental builds",
				"Only what <changed>."
			),
			(
				workspace.url("parts/more.nml").to_string(),
				1,
				"More",
				"<Changed> elsewhere."
			),
		]
	);
	let builds = results.iter().find(|result| result.line == 3).unwrap();
	assert_eq!(builds.url, "guide.html#incremental-builds");
	assert_eq!(
		(builds.page.as_str(), builds.page_title.as_str()),
		("guide.nml", "Guide")
	);

	let result = client.request(search::SEARCH, serde_json::json!({ "query": "nowhere" }));
	assert_eq!(result, serde_json::json!([]));
}

#[test]
fn runs_the_apps_of_the_workspace() {
	let workspace = Workspace::new(
		"apps",
		&[
			(
				"nml.toml",
				"[apps]\nhello = \"apps/hello\"\nbroken = \"apps/missing.lua\"\n",
			),
			(
				"apps/hello/init.lua",
				"print('starting')\napp.timer(1, function() app.notify('hello from ' .. app.name, 'warn') end)\n",
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let (mut shown, mut logged) = (Vec::new(), Vec::new());
	while shown.len() < 2 || logged.is_empty() {
		let Message::Notification(notification) = client.next(|_| true) else {
			continue;
		};
		let message = notification.params["message"]
			.as_str()
			.unwrap_or_default()
			.to_string();
		match notification.method.as_str() {
			"window/showMessage" => shown.push(message),
			"window/logMessage" => logged.push(message),
			_ => {}
		}
	}
	shown.sort();
	assert_eq!(shown[0], "[hello] hello from hello");
	assert!(shown[1].starts_with("app broken ("), "{shown:?}");
	assert_eq!(logged, ["[hello] starting"]);
}

#[test]
fn apps_see_the_pages_and_their_changes() {
	let workspace = Workspace::new(
		"app-pages",
		&[
			("nml.toml", "[apps]\nmail = \"mail.lua\"\n"),
			(
				"accounts.nml",
				":export mail.host = imap.example.com\n\n# Accounts\n",
			),
			(
				"mail.lua",
				"app.on_workspace(function() app.notify(app.page('accounts.nml').variables['mail.host']) end)\n",
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	assert_eq!(client.shown_message(), "[mail] imap.example.com");
	fs::write(
		workspace.0.join("accounts.nml"),
		":export mail.host = imap.other.org\n\n# Accounts\n",
	)
	.unwrap();
	let url = Url::from_file_path(workspace.0.join("accounts.nml")).unwrap();
	client.notify::<DidSaveTextDocument>(
		serde_json::json!({ "textDocument": { "uri": url.as_str() } }),
	);
	assert_eq!(client.shown_message(), "[mail] imap.other.org");
}

#[test]
fn views_of_apps() {
	let workspace = Workspace::new(
		"app-views",
		&[
			("nml.toml", "[apps]\nmail = \"mail.lua\"\n"),
			(
				"mail.lua",
				r#"
				local messages = { { uid = 1, from = "Ann", subject = "Hello" } }
				app.view("inbox", function(args)
					local items = {}
					for _, m in ipairs(messages) do
						table.insert(items, app.el.list_item { data = { uid = m.uid }, app.el.bold { m.from }, " ", m.subject })
					end
					return { app.el.heading { level = 1, args.folder }, app.el.list(items) }
				end)
				app.view("bad", function() return app.parse("[[") end)
				app.notify("ready")
				app.timer(300, function()
					table.insert(messages, { uid = 2, from = "Bob", subject = "Hi" })
					app.refresh("inbox")
				end)
				"#,
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	assert_eq!(client.shown_message(), "[mail] ready");
	assert_eq!(
		client.request("nml/apps", serde_json::json!(null)),
		serde_json::json!([{ "name": "mail", "views": ["bad", "inbox"], "running": true }])
	);
	let view = |client: &Client| {
		client.request(
			"nml/view",
			serde_json::json!({ "uri": "nml-app://mail/inbox?folder=Work", "width": 40 }),
		)
	};
	let screen = view(&client);
	assert_eq!(screen["title"], "mail: inbox");
	assert_eq!(
		screen["lines"],
		serde_json::json!(["1. Work", "━━━━━━━", "", "• Ann Hello"])
	);
	let end = "• Ann Hello".len();
	assert_eq!(
		screen["regions"],
		serde_json::json!([{ "line": 3, "start": 0, "endLine": 3, "end": end, "data": { "uid": "1" } }])
	);
	assert_eq!(
		client.notification("nml/viewChanged")["uri"],
		"nml-app://mail/inbox"
	);
	assert_eq!(view(&client)["lines"][4], "• Bob Hi");
	let error = client.request_error(
		"nml/view",
		serde_json::json!({ "uri": "nml-app://mail/nothing", "width": 40 }),
	);
	assert_eq!(error, "no view \"nothing\"");
	let error = client.request_error(
		"nml/view",
		serde_json::json!({ "uri": "nml-app://other/inbox", "width": 40 }),
	);
	assert_eq!(error, "no app \"other\" is running");
}

#[test]
fn actions_of_views() {
	let workspace = Workspace::new(
		"app-actions",
		&[
			("nml.toml", "[apps]\nmail = \"mail.lua\"\n"),
			(
				"mail.lua",
				r#"
				app.view("inbox", function() return app.el.list { app.el.list_item { data = { uid = 7 }, "Hello" } } end)
				app.view("other", function() return "other" end)
				app.action { name = "open", keys = "<CR>", view = "inbox", when = "uid", desc = "Read it",
					run = function(ctx) app.open("message", { uid = ctx.data.uid, folder = ctx.args.folder }) end }
				app.action { name = "fetch", keys = "F", run = function() app.notify("fetching") end }
				app.notify("ready")
				"#,
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	assert_eq!(client.shown_message(), "[mail] ready");
	let screen = client.request(
		"nml/view",
		serde_json::json!({ "uri": "nml-app://mail/inbox?folder=Work", "width": 40 }),
	);
	assert_eq!(
		screen["actions"],
		serde_json::json!([
			{ "name": "open", "keys": ["<CR>"], "when": "uid", "description": "Read it" },
			{ "name": "fetch", "keys": ["F"], "when": null, "description": null },
		])
	);
	let other = client.request(
		"nml/view",
		serde_json::json!({ "uri": "nml-app://mail/other", "width": 40 }),
	);
	assert_eq!(other["actions"].as_array().unwrap().len(), 1);

	let run = serde_json::json!({ "uri": "nml-app://mail/inbox?folder=Work", "name": "open", "data": { "uid": "7" } });
	assert_eq!(client.request("nml/action", run), serde_json::Value::Null);
	let open = client.notification("nml/open");
	assert_eq!(open["uri"], "nml-app://mail/message?folder=Work&uid=7");
	let nowhere = serde_json::json!({ "uri": "nml-app://mail/inbox", "name": "open" });
	assert_eq!(
		client.request_error("nml/action", nowhere),
		"the action open does not apply here"
	);
	let fetch = serde_json::json!({ "uri": "nml-app://mail/other", "name": "fetch" });
	client.request("nml/action", fetch);
	assert_eq!(client.shown_message(), "[mail] fetching");
}

#[test]
fn forms_of_views() {
	let workspace = Workspace::new(
		"app-forms",
		&[
			("nml.toml", "[apps]\nmail = \"mail.lua\"\n"),
			(
				"mail.lua",
				r#"
				app.form("compose", {
					values = { to = "ann@example.com" },
					fields = {
						to = { label = "To", check = function(v) if not v:find("@") then return "not an address" end end,
							complete = function(p) return { p .. "@example.com" } end },
						body = { label = "Body", multiline = true },
					},
					on_submit = function(values) app.notify("sent: " .. values.body) end,
				})
				app.view("compose", function()
					return { app.el.heading { level = 1, "New" }, app.field("compose", "to"), app.field("compose", "body") }
				end)
				app.notify("ready")
				"#,
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	assert_eq!(client.shown_message(), "[mail] ready");
	let uri = "nml-app://mail/compose";
	client.request(
		"nml/field",
		serde_json::json!({ "uri": uri, "form": "compose", "name": "body", "value": "Hello\nthere" }),
	);
	let screen = client.request("nml/view", serde_json::json!({ "uri": uri, "width": 40 }));
	assert_eq!(
		screen["lines"],
		serde_json::json!([
			"1. New",
			"━━━━━━",
			"",
			"To: ann@example.com",
			"",
			"Body:",
			"Hello",
			"there"
		])
	);
	assert_eq!(
		screen["fields"],
		serde_json::json!([
			{ "form": "compose", "name": "to", "multiline": false, "line": 3, "start": 4, "endLine": 3, "end": 19 },
			{ "form": "compose", "name": "body", "multiline": true, "line": 6, "start": 0, "endLine": 7, "end": 5 },
		])
	);
	let answer = client.request(
		"nml/field",
		serde_json::json!({ "uri": uri, "form": "compose", "name": "to", "value": "ann" }),
	);
	assert_eq!(answer, serde_json::json!({ "message": "not an address" }));
	let completions = client.request(
		"nml/fieldComplete",
		serde_json::json!({ "uri": uri, "form": "compose", "name": "to", "value": "bob" }),
	);
	assert_eq!(completions, serde_json::json!(["bob@example.com"]));
	let submitted = client.request(
		"nml/submit",
		serde_json::json!({ "uri": uri, "form": "compose" }),
	);
	assert_eq!(
		submitted,
		serde_json::json!({ "message": "to: not an address" })
	);
	client.request(
		"nml/field",
		serde_json::json!({ "uri": uri, "form": "compose", "name": "to", "value": "bob@example.com" }),
	);
	let submitted = client.request(
		"nml/submit",
		serde_json::json!({ "uri": uri, "form": "compose" }),
	);
	assert_eq!(submitted, serde_json::json!({ "message": null }));
	assert_eq!(client.shown_message(), "[mail] sent: Hello\nthere");
}

/// The example app in `examples/todo`, driven as an editor would.
#[test]
fn the_example_todo_app() {
	let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/todo");
	let read = |path: &str| fs::read_to_string(example.join(path)).unwrap();
	let files = [
		"nml.toml",
		"index.nml",
		"app/init.lua",
		"app/store.lua",
		"app/todos.sample.txt",
	];
	let contents: Vec<(&str, String)> = files.iter().map(|path| (*path, read(path))).collect();
	let files: Vec<(&str, &str)> = contents
		.iter()
		.map(|(path, content)| (*path, content.as_str()))
		.collect();
	let workspace = Workspace::new("example-todo", &files);
	let client = Client::start(Some(&workspace.0));
	let uri = "nml-app://todo/list";
	let view = |client: &Client| {
		// The app may still be loading.
		for _ in 0..100 {
			let apps = client.request("nml/apps", serde_json::json!(null));
			if apps[0]["views"] == serde_json::json!(["list"]) {
				break;
			}
			std::thread::sleep(Duration::from_millis(20));
		}
		client.request("nml/view", serde_json::json!({ "uri": uri, "width": 40 }))
	};
	let screen = view(&client);
	assert_eq!(
		screen["lines"],
		serde_json::json!([
			"1. To-do",
			"━━━━━━━━",
			"",
			"1 to do, 1 done",
			"",
			"• ☐ Write the guide",
			"• ☑ Build forms",
			"",
			"New: "
		])
	);
	let names: Vec<&str> = (screen["actions"].as_array().unwrap().iter())
		.map(|action| action["name"].as_str().unwrap())
		.collect();
	assert_eq!(names, ["toggle", "remove", "clear"]);
	let first = &screen["regions"][0]["data"];

	let action = |name: &str, data: &serde_json::Value| {
		client.request(
			"nml/action",
			serde_json::json!({ "uri": uri, "name": name, "data": data }),
		)
	};
	action("toggle", first);
	assert_eq!(client.notification("nml/viewChanged")["uri"], uri);
	let field = |value: &str| {
		client.request(
			"nml/field",
			serde_json::json!({ "uri": uri, "form": "new", "name": "title", "value": value }),
		)
	};
	assert_eq!(field("  ")["message"], "type what to do");
	assert_eq!(
		client.request(
			"nml/fieldComplete",
			serde_json::json!({ "uri": uri, "form": "new", "name": "title", "value": "Wr" })
		),
		serde_json::json!(["Write the guide"])
	);
	field("Try it in Neovim");
	assert_eq!(
		client.request(
			"nml/submit",
			serde_json::json!({ "uri": uri, "form": "new" })
		)["message"],
		serde_json::Value::Null
	);
	action("clear", &serde_json::Value::Null);
	assert_eq!(
		fs::read_to_string(workspace.0.join("app/todos.txt")).unwrap(),
		"[ ] Try it in Neovim\n"
	);
	let lines = view(&client)["lines"].clone();
	assert_eq!(lines[3], "1 to do, 0 done");
	assert_eq!(lines[5], "• ☐ Try it in Neovim");
	// The form was emptied once submitted.
	assert_eq!(lines[7], "New: ");
}

/// The edits of a workspace edit, applied to the workspace's files as they are on disk: the
/// files' new contents by workspace path, and the files moved.
fn apply_edit(
	root: &Path,
	edit: &serde_json::Value,
) -> (
	std::collections::BTreeMap<String, String>,
	Vec<(String, String)>,
) {
	let path_of = |uri: &str| {
		let path = Url::parse(uri).unwrap().to_file_path().unwrap();
		path.strip_prefix(root)
			.unwrap()
			.to_string_lossy()
			.to_string()
	};
	let mut files = std::collections::BTreeMap::new();
	let mut moves = Vec::new();
	for operation in edit["documentChanges"].as_array().unwrap() {
		if operation["kind"] == "rename" {
			moves.push((
				path_of(operation["oldUri"].as_str().unwrap()),
				path_of(operation["newUri"].as_str().unwrap()),
			));
			continue;
		}
		let path = path_of(operation["textDocument"]["uri"].as_str().unwrap());
		let text = fs::read_to_string(root.join(&path)).unwrap();
		let source = Source::new(Url::parse("file:///x").unwrap(), text.clone(), 0);
		let mut edits: Vec<(usize, usize, String)> =
			(operation["edits"].as_array().unwrap().iter())
				.map(|edit| {
					let offset = |key: &str| {
						let p = &edit["range"][key];
						let position = nml_source::Position::new(
							p["line"].as_u64().unwrap() as usize,
							p["character"].as_u64().unwrap() as usize,
						);
						source.offset(position, Encoding::Utf16).unwrap()
					};
					(
						offset("start"),
						offset("end"),
						edit["newText"].as_str().unwrap().to_string(),
					)
				})
				.collect();
		edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
		let mut text = text;
		for (start, end, new) in edits {
			text.replace_range(start..end, &new);
		}
		files.insert(path, text);
	}
	(files, moves)
}

fn rename_request(
	client: &Client,
	url: &Url,
	line: u32,
	character: u32,
	name: &str,
) -> std::result::Result<serde_json::Value, String> {
	let params = lsp_types::RenameParams {
		text_document_position: at(url, line, character),
		new_name: name.into(),
		work_done_progress_params: Default::default(),
	};
	let request = Request::new(
		RequestId::from(7),
		Rename::METHOD.into(),
		serde_json::to_value(params).unwrap(),
	);
	client.connection.sender.send(request.into()).unwrap();
	let response = client
		.next(|message| matches!(message, Message::Response(r) if r.id == RequestId::from(7)));
	let Message::Response(response) = response else {
		unreachable!()
	};
	response.response_result.map_err(|error| error.message)
}

#[test]
fn renames_symbols_and_their_references() {
	let workspace = Workspace::new(
		"rename-symbol",
		&[
			("nml.toml", ""),
			("a.nml", "# Intro {#intro}\n\nSee [[intro]].\n"),
			(
				"b.nml",
				"# B\n\n[[a#intro]] and [[#intro]] and [[b#]].\n\n# Other {#other}\n",
			),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let b = Url::from_file_path(workspace.0.join("b.nml")).unwrap();
	client.open(&b, &fs::read_to_string(workspace.0.join("b.nml")).unwrap());
	let edit = rename_request(&client, &b, 2, 5, "start").unwrap();
	let (files, moves) = apply_edit(&workspace.0, &edit);
	assert!(moves.is_empty());
	assert_eq!(files["a.nml"], "# Intro {#start}\n\nSee [[start]].\n");
	assert_eq!(
		files["b.nml"],
		"# B\n\n[[a#start]] and [[#start]] and [[b#]].\n\n# Other {#other}\n"
	);

	// From its declaration too; a name taken is refused.
	let error = rename_request(&client, &b, 4, 11, "intro").unwrap_err();
	assert!(error.contains("already named `intro`"), "{error}");
	let error = rename_request(&client, &b, 4, 11, "two words").unwrap_err();
	assert!(error.contains("is not a name"), "{error}");
}

#[test]
fn renames_pages_with_their_files() {
	let workspace = Workspace::new(
		"rename-page",
		&[
			("nml.toml", ""),
			("notes/a.nml", "# A {#top}\n\n:include ../parts/p\n"),
			("parts/p.nml", "Part.\n"),
			("b.nml", "# B\n\n[[a#]] and [[a#top]].\n"),
			("c.nml", ":set nml.reference_key = see\n\n# C\n"),
			("d.nml", "# D\n\n[[see#]]\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let b = Url::from_file_path(workspace.0.join("b.nml")).unwrap();
	client.open(&b, &fs::read_to_string(workspace.0.join("b.nml")).unwrap());
	let edit = rename_request(&client, &b, 2, 3, "alpha").unwrap();
	let (files, moves) = apply_edit(&workspace.0, &edit);
	assert_eq!(
		moves,
		[("notes/a.nml".to_string(), "notes/alpha.nml".to_string())]
	);
	assert_eq!(files["b.nml"], "# B\n\n[[alpha#]] and [[alpha#top]].\n");

	let d = Url::from_file_path(workspace.0.join("d.nml")).unwrap();
	client.open(&d, &fs::read_to_string(workspace.0.join("d.nml")).unwrap());
	let error = rename_request(&client, &d, 2, 3, "other").unwrap_err();
	assert!(error.contains("nml.reference_key"), "{error}");
}

#[test]
fn moved_files_keep_their_references() {
	let workspace = Workspace::new(
		"rename-files",
		&[
			("nml.toml", "[[module]]\nname = \"lib\"\nroot = \"lib\"\n"),
			(
				"notes/a.nml",
				":import lib.util\n\n# A\n\n:include ../parts/p\n\n![Logo](../img/logo.png)\n",
			),
			("parts/p.nml", "Part.\n"),
			("img/logo.png", "png"),
			("lib/util.nml", "Util.\n"),
			("b.nml", "# B\n\n:include /parts/p.nml\n\n[[a#]]\n"),
		],
	);
	let client = Client::start(Some(&workspace.0));
	let file_uri = |path: &str| {
		Url::from_file_path(workspace.0.join(path))
			.unwrap()
			.to_string()
	};
	let will_rename = |moves: &[(&str, &str)]| {
		let files: Vec<_> = (moves.iter())
			.map(
				|(old, new)| serde_json::json!({ "oldUri": file_uri(old), "newUri": file_uri(new) }),
			)
			.collect();
		client.request(
			"workspace/willRenameFiles",
			serde_json::json!({ "files": files }),
		)
	};
	// An included file, an image, and a module move: the paths to them follow.
	let edit = will_rename(&[
		("parts/p.nml", "shared/part.nml"),
		("img", "media"),
		("lib/util.nml", "lib/tools/util.nml"),
	]);
	let (files, _) = apply_edit(&workspace.0, &edit);
	assert_eq!(
		files["notes/a.nml"],
		":import lib.tools.util\n\n# A\n\n:include ../shared/part\n\n![Logo](../media/logo.png)\n"
	);
	assert_eq!(
		files["b.nml"],
		"# B\n\n:include /shared/part.nml\n\n[[a#]]\n"
	);

	// A page moves: its name changes, and its own relative paths.
	let edit = will_rename(&[("notes/a.nml", "z.nml")]);
	let (files, _) = apply_edit(&workspace.0, &edit);
	assert_eq!(files["b.nml"], "# B\n\n:include /parts/p.nml\n\n[[z#]]\n");
	assert_eq!(
		files["notes/a.nml"],
		":import lib.util\n\n# A\n\n:include parts/p\n\n![Logo](img/logo.png)\n"
	);
}

#[test]
fn preview_shows_images_of_included_files() {
	let workspace = Workspace::new(
		"screen-include",
		&[
			("nml.toml", "exclude = [\"parts/**\"]\n"),
			("a.nml", ""),
			("parts/logo.nml", "![Logo](../pixel.png)\n"),
		],
	);
	let pixel = image::RgbaImage::from_pixel(30, 20, image::Rgba([255, 0, 0, 255]));
	pixel.save(workspace.0.join("pixel.png")).unwrap();
	let client = Client::start(Some(&workspace.0));
	let url = workspace.url("a.nml");
	client.open(&url, "# Title\n:include parts/logo\n");
	client.diagnostics();
	let screen = client.request(
		screen::PREVIEW,
		serde_json::json!({
			"textDocument": { "uri": url.as_str() },
			"width": 40,
			"cell": { "width": 10, "height": 10 },
		}),
	);
	let image = &screen["images"][0];
	assert_eq!(
		(&image["width"], &image["height"]),
		(&3.into(), &2.into()),
		"{screen}"
	);
}

#[test]
fn preview_scales_wide_images_into_proportional_boxes() {
	let workspace = Workspace::new("screen-wide", &[("nml.toml", ""), ("a.nml", "")]);
	let picture = image::RgbaImage::from_pixel(300, 200, image::Rgba([255, 0, 0, 255]));
	picture.save(workspace.0.join("wide.png")).unwrap();
	let client = Client::start(Some(&workspace.0));
	let url = workspace.url("a.nml");
	let request = |text: &str, width: usize| {
		client.open(&url, text);
		client.diagnostics();
		client.request(
			screen::PREVIEW,
			serde_json::json!({
				"textDocument": { "uri": url.as_str() },
				"width": width,
				"cell": { "width": 10, "height": 20 },
			}),
		)
	};
	// Wide enough: its own size, 30 columns and 10 rows.
	let screen = request("![W](wide.png)\n", 40);
	assert_eq!(screen["images"][0]["width"], 30);
	assert_eq!(screen["images"][0]["height"], 10);
	// In 20 columns, or in a list item's 18: scaled, its proportions kept (a column is half
	// as high as a row is wide: 3 columns for each row).
	for (text, width, rows) in [("![W](wide.png)\n", 20, 6), (" * ![W](wide.png)\n", 20, 6)] {
		let screen = request(text, width);
		let image = &screen["images"][0];
		let (columns, height) = (
			image["width"].as_u64().unwrap(),
			image["height"].as_u64().unwrap(),
		);
		assert!(columns <= width as u64, "{screen}");
		assert_eq!(height, rows, "{screen}");
		// 300 × 200 pixels in cells of 10 × 20: 3 columns per row.
		assert!(
			(columns as f32 / height as f32 - 3.0).abs() < 0.35,
			"{columns} × {height}"
		);
	}
}
