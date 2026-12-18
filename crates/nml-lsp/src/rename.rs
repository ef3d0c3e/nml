//! Renaming: a symbol (a heading's name, an anchor, a figure's), a page's name, or a file
//! moved by the editor, with every reference to it written again.
//!
//! - `textDocument/rename` on a symbol's declaration or a reference to it renames the symbol:
//!   its declaration and every `[[…]]` that targets it.
//! - On a reference to a page, `[[page#]]`, it renames the page: the references that name it,
//!   and its file, unless the page names itself with `nml.reference_key`.
//! - `workspace/willRenameFiles`, before an editor moves files (a file explorer such as
//!   oil.nvim), writes again the references that name a moved page, the `:include`,
//!   `:import` and media paths to moved files, and the relative paths of the moved files.
//!
//! The references come from the index, which is updated first. A reference whose text is
//! not what the index says (a buffer changed since it was saved) stops the rename.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use lsp_types::DocumentChangeOperation;
use lsp_types::DocumentChanges;
use lsp_types::OneOf;
use lsp_types::OptionalVersionedTextDocumentIdentifier;
use lsp_types::RenameFile;
use lsp_types::RenameFilesParams;
use lsp_types::RenameParams;
use lsp_types::ResourceOp;
use lsp_types::TextDocumentEdit;
use lsp_types::TextEdit;
use lsp_types::Uri;
use lsp_types::WorkspaceEdit;
use nml_build::Target;
use nml_document::Dependency;
use nml_document::Scope;
use nml_document::SymbolRef;
use nml_source::Source;
use nml_source::Token;
use nml_source::Url;

use crate::Result;
use crate::Server;
use crate::convert;

/// Edits by workspace path: a range of the file, and its new text.
type Edits = BTreeMap<String, Vec<(Range<usize>, String)>>;

/// Why a rename cannot be done, for the user.
fn refuse(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
	message.into().into()
}

/// A path relative to the directory of `from`, to the workspace path `to`.
fn relative(from: &str, to: &str) -> String {
	let mut dir: Vec<&str> = from.split('/').collect();
	dir.pop();
	let target: Vec<&str> = to.split('/').collect();
	let common = dir.iter().zip(&target).take_while(|(a, b)| a == b).count();
	let mut parts: Vec<&str> = vec![".."; dir.len() - common];
	parts.extend(&target[common..]);
	parts.join("/")
}

/// The stem of a workspace path: `writing/lists.nml` is `lists`.
fn stem(path: &str) -> &str {
	let name = path.rsplit('/').next().unwrap_or(path);
	name.strip_suffix(".nml").unwrap_or(name)
}

impl Server {
	/// `textDocument/rename`.
	pub(crate) fn rename(&mut self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
		let position = params.text_document_position;
		let new_name = params.new_name.trim().to_string();
		// The index has every reference as the files are saved.
		self.build()?;
		let Some(subject) = self.subject(&position)? else {
			return Err(refuse(
				"nothing to rename here: a name, a reference, or a page",
			));
		};
		let analysis = self.analysis(&position)?.unwrap().0;
		let (key, name, declared) = match subject {
			crate::navigate::Subject::Declaration(name, token) => {
				let declared = (analysis.path.clone(), token.root().range());
				(analysis.key.clone(), name, Some(declared))
			}
			crate::navigate::Subject::Reference(target, _) => {
				match self.resolve_for(analysis, &target) {
					Some(Target {
						unit,
						export: Some(export),
					}) => (unit.name, export.name, export.declared),
					Some(Target { unit, export: None }) => {
						return self
							.rename_page(&unit.path, &unit.name, &new_name)
							.map(Some);
					}
					None => {
						return Err(refuse(format!(
							"`{target}` does not resolve: nothing to rename"
						)));
					}
				}
			}
			crate::navigate::Subject::File(path) => {
				let unit = self
					.index()
					.and_then(|index| index.unit(&path).ok().flatten());
				let Some(unit) = unit else {
					return Err(refuse(format!("{path} is not built yet")));
				};
				return self
					.rename_page(&unit.path, &unit.name, &new_name)
					.map(Some);
			}
		};
		if new_name == name {
			return Ok(None);
		}
		let valid = SymbolRef::parse(&new_name)
			.is_some_and(|s| s.scope == Scope::Local && s.name == new_name);
		if !valid {
			return Err(refuse(format!(
				"`{new_name}` is not a name: no spaces, `#` or `|`"
			)));
		}
		let index = self
			.index()
			.ok_or_else(|| refuse("the workspace is not built"))?;
		if !index.exporters(&new_name)?.is_empty()
			|| analysis.exports.iter().any(|e| e.name == new_name)
		{
			return Err(refuse(format!(
				"a symbol is already named `{new_name}`: references to it would be ambiguous"
			)));
		}
		let mut edits = Edits::new();
		if let Some((path, range)) = declared {
			self.edit(&mut edits, &path, range, |text| {
				(text == name).then(|| new_name.clone())
			})?;
		}
		for (path, range) in index.uses_of(&key, &name)? {
			self.edit(&mut edits, &path, range, |text| {
				let target = SymbolRef::parse(text)?;
				(target.name == name).then(|| {
					SymbolRef {
						scope: target.scope,
						name: new_name.clone(),
					}
					.to_string()
				})
			})?;
		}
		Ok(Some(self.workspace_edit(edits, Vec::new())?))
	}

	/// Resolves a reference, as navigation does.
	fn resolve_for(&self, analysis: &crate::Analysis, target: &SymbolRef) -> Option<Target> {
		self.resolve(analysis, target).ok()
	}

	/// Renames a page: the references that name it, and its file, unless it names itself
	/// with `nml.reference_key`, which is then for the user to change.
	fn rename_page(&mut self, path: &str, key: &str, new_key: &str) -> Result<WorkspaceEdit> {
		if new_key == key {
			return Ok(WorkspaceEdit::default());
		}
		let valid = SymbolRef::parse(&format!("{new_key}#"))
			.is_some_and(|s| s.scope == Scope::Unit(new_key.to_string()));
		if !valid || new_key.contains('/') {
			return Err(refuse(format!(
				"`{new_key}` is not a page's name: no spaces, `/`, `#` or `|`"
			)));
		}
		if stem(path) != key {
			return Err(refuse(format!(
				"{path} is named `{key}` by its `nml.reference_key`: change it there"
			)));
		}
		let new_path = match path.rsplit_once('/') {
			Some((dir, _)) => format!("{dir}/{new_key}.nml"),
			None => format!("{new_key}.nml"),
		};
		let root = self.root.clone().ok_or_else(|| refuse("no workspace"))?;
		if root.join(&new_path).exists() {
			return Err(refuse(format!("{new_path} exists already")));
		}
		let edits = self.moved_edits(&[(path.to_string(), new_path.clone())])?;
		self.workspace_edit(edits, vec![(path.to_string(), new_path)])
	}

	/// `workspace/willRenameFiles`: the edits for files the editor is about to move. Moves
	/// out of the workspace, or of files it does not know, need none.
	pub(crate) fn will_rename_files(
		&mut self,
		params: RenameFilesParams,
	) -> Result<Option<WorkspaceEdit>> {
		let Some(root) = self.root.clone() else {
			return Ok(None);
		};
		let workspace_path = |uri: &str| -> Option<String> {
			let path = Url::parse(uri).ok()?.to_file_path().ok()?;
			let path = path.strip_prefix(&root).ok()?;
			Some(path.to_string_lossy().replace('\\', "/"))
		};
		let mut moves = Vec::new();
		for file in &params.files {
			let (Some(old), Some(new)) =
				(workspace_path(&file.old_uri), workspace_path(&file.new_uri))
			else {
				continue;
			};
			let absolute = root.join(&old);
			if absolute.is_dir() {
				// A directory: each of its files.
				for path in files_under(&absolute) {
					let Ok(rest) = path.strip_prefix(&absolute) else {
						continue;
					};
					let rest = rest.to_string_lossy().replace('\\', "/");
					moves.push((format!("{old}/{rest}"), format!("{new}/{rest}")));
				}
			} else {
				moves.push((old, new));
			}
		}
		if moves.is_empty() {
			return Ok(None);
		}
		self.build()?;
		let edits = self.moved_edits(&moves)?;
		if edits.is_empty() {
			return Ok(None);
		}
		Ok(Some(self.workspace_edit(edits, Vec::new())?))
	}

	/// The edits for files moved from their first path to their second: the references
	/// that name a page whose name changes, the paths to the moved files, and the moved
	/// files' own relative paths.
	fn moved_edits(&self, moves: &[(String, String)]) -> Result<Edits> {
		let index = self
			.index()
			.ok_or_else(|| refuse("the workspace is not built"))?;
		let moved: BTreeMap<&str, &str> = moves
			.iter()
			.map(|(a, b)| (a.as_str(), b.as_str()))
			.collect();
		let new_of = |path: &str| {
			moved
				.get(path)
				.map_or(path.to_string(), |new| new.to_string())
		};
		let mut edits = Edits::new();

		for (old, new) in moves {
			// A page named by its file's name gets the new one.
			if let Some(unit) = index.unit(old)? {
				let (old_key, new_key) = (stem(old), stem(new));
				if unit.name == old_key && new.ends_with(".nml") && old_key != new_key {
					let others = index.units_named(new_key)?;
					if others.iter().any(|other| other.path != *old) {
						return Err(refuse(format!(
							"a page is already named `{new_key}`: references to it would be ambiguous"
						)));
					}
					for (path, range, _) in index.uses_of_unit(old_key)? {
						self.edit(&mut edits, &path, range, |text| {
							let target = SymbolRef::parse(text)?;
							(target.scope == Scope::Unit(old_key.to_string())).then(|| {
								SymbolRef {
									scope: Scope::Unit(new_key.to_string()),
									name: target.name,
								}
								.to_string()
							})
						})?;
					}
				}
			}
			// The files that include, import or show it.
			let mut users: Vec<String> = index.dependents(&Dependency::Include(old.clone()))?;
			if let Some(module) = self
				.config
				.as_ref()
				.and_then(|config| config.module_path(old))
			{
				users.extend(index.dependents(&Dependency::Import(module))?);
			}
			users.extend(index.asset_users(old)?);
			users.sort();
			users.dedup();
			for user in users {
				self.path_edits(&mut edits, &user, &moved, &new_of)?;
			}
		}
		// The moved files' own relative paths, from where they go.
		for (old, _) in moves {
			if old.ends_with(".nml") {
				self.path_edits(&mut edits, old, &moved, &new_of)?;
			}
		}
		for edits in edits.values_mut() {
			edits.sort_by_key(|(range, _)| range.start);
			edits.dedup();
		}
		Ok(edits)
	}

	/// Writes again the `:include`, `:import` and media paths of a file that name a moved
	/// file, or that the file's own move changes.
	fn path_edits(
		&self,
		edits: &mut Edits,
		path: &str,
		moved: &BTreeMap<&str, &str>,
		new_of: &dyn Fn(&str) -> String,
	) -> Result<()> {
		let Some(source) = self.file(path) else {
			return Ok(());
		};
		let new_path = new_of(path);
		for (rule, token) in path_tokens(&self.language, &source) {
			let text = token.content().trim_end();
			let range = token.start()..token.start() + text.len();
			let replacement = match rule {
				"include" => {
					let Some(target) = nml_lang::resolve_path(path, text) else {
						continue;
					};
					let new_target = new_of(&target);
					if new_target == target && new_path == path {
						continue;
					}
					let mut written = match text.starts_with('/') {
						true => format!("/{new_target}"),
						false => relative(&new_path, &new_target),
					};
					if !text.ends_with(".nml") {
						written = written.strip_suffix(".nml").unwrap_or(&written).to_string();
					}
					written
				}
				"media" => {
					if text.contains("://") {
						continue;
					}
					let Some(target) = nml_lang::resolve_file(path, text) else {
						continue;
					};
					let new_target = new_of(&target);
					if new_target == target && new_path == path {
						continue;
					}
					match text.starts_with('/') {
						true => format!("/{new_target}"),
						false => relative(&new_path, &new_target),
					}
				}
				"import" => {
					let Some(config) = &self.config else {
						continue;
					};
					let resolver = self.resolver();
					let Ok((target, _)) = nml_lang::Resolver::module(&resolver, text) else {
						continue;
					};
					if !moved.contains_key(target.as_str()) {
						continue;
					}
					match config.module_path(&new_of(&target)) {
						Some(module) => module,
						None => {
							return Err(refuse(format!(
								"{} would be outside its module's root: `:import {text}` in {path} could not find it",
								new_of(&target)
							)));
						}
					}
				}
				_ => continue,
			};
			if replacement != text {
				edits
					.entry(path.to_string())
					.or_default()
					.push((range, replacement));
			}
		}
		Ok(())
	}

	/// Adds an edit of `range` in a file, whose text `replace` maps to its new text. A text
	/// that is not what the index says stops the rename: the file changed since it was
	/// saved.
	fn edit(
		&self,
		edits: &mut Edits,
		path: &str,
		range: Range<usize>,
		replace: impl Fn(&str) -> Option<String>,
	) -> Result<()> {
		let source = self
			.file(path)
			.ok_or_else(|| refuse(format!("cannot read {path}")))?;
		let text = source.content().get(range.clone()).unwrap_or_default();
		match replace(text) {
			Some(new) => {
				if new != text {
					edits
						.entry(path.to_string())
						.or_default()
						.push((range, new));
				}
				Ok(())
			}
			None => Err(refuse(format!(
				"{path} changed since it was saved: save it, then rename again"
			))),
		}
	}

	/// The edits as the editor applies them: text edits, then files moved.
	fn workspace_edit(&self, edits: Edits, moves: Vec<(String, String)>) -> Result<WorkspaceEdit> {
		let root = self.root.clone().ok_or_else(|| refuse("no workspace"))?;
		let uri = |path: &str| -> Result<Uri> {
			let url = Url::from_file_path(root.join(path))
				.map_err(|()| refuse(format!("{path} is not a path")))?;
			Ok(Uri::from_str(url.as_str())?)
		};
		let mut operations = Vec::new();
		for (path, edits) in edits {
			let source = self
				.file(&path)
				.ok_or_else(|| refuse(format!("cannot read {path}")))?;
			let edits = edits
				.into_iter()
				.map(|(range, new_text)| {
					let token = Token::new(source.clone(), range);
					OneOf::Left(TextEdit {
						range: convert::range(&token),
						new_text,
					})
				})
				.collect();
			operations.push(DocumentChangeOperation::Edit(TextDocumentEdit {
				text_document: OptionalVersionedTextDocumentIdentifier {
					uri: uri(&path)?,
					version: None,
				},
				edits,
			}));
		}
		for (old, new) in moves {
			operations.push(DocumentChangeOperation::Op(ResourceOp::Rename(
				RenameFile {
					old_uri: uri(&old)?,
					new_uri: uri(&new)?,
					options: None,
					annotation_id: None,
				},
			)));
		}
		Ok(WorkspaceEdit {
			document_changes: Some(DocumentChanges::Operations(operations)),
			..WorkspaceEdit::default()
		})
	}
}

/// The files under a directory, hidden ones left out.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
	let mut files = Vec::new();
	let mut dirs = vec![dir.to_path_buf()];
	while let Some(dir) = dirs.pop() {
		let Ok(entries) = std::fs::read_dir(&dir) else {
			continue;
		};
		for entry in entries.flatten() {
			if entry.file_name().to_string_lossy().starts_with('.') {
				continue;
			}
			let path = entry.path();
			match entry.file_type() {
				Ok(kind) if kind.is_dir() => dirs.push(path),
				Ok(kind) if kind.is_file() => files.push(path),
				_ => {}
			}
		}
	}
	files
}

/// The paths a file writes: `:include`'s, `:import`'s module and media's, with their rule.
fn path_tokens(language: &nml_lang::Language, source: &Arc<Source>) -> Vec<(&'static str, Token)> {
	let parsed = nml_grammar::parse(language.rules(), source.clone());
	let mut out = Vec::new();
	collect(&parsed.nodes, language, &mut out);
	out
}

fn collect(
	nodes: &[nml_grammar::Node],
	language: &nml_lang::Language,
	out: &mut Vec<(&'static str, Token)>,
) {
	for node in nodes {
		match node {
			nml_grammar::Node::Paragraph { children, .. } => collect(children, language, out),
			nml_grammar::Node::Match(m) => {
				let rule = language.rules().get(m.rule).map(|rule| rule.name.as_str());
				let found = match rule {
					Some("include") => Some(("include", "path")),
					Some("import") => Some(("import", "module")),
					Some("media") => Some(("media", "url")),
					_ => None,
				};
				if let Some((rule, capture)) = found
					&& let Some(capture) = m.capture(capture)
				{
					out.push((rule, capture.token.clone()));
				}
				for capture in &m.captures {
					if let nml_grammar::Value::Nodes(nodes) = &capture.value {
						collect(nodes, language, out);
					}
				}
			}
			_ => {}
		}
	}
}
