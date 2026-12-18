//! Spelling and grammar: open documents are checked on a worker thread, with the checker
//! `[spell]` configures, and its issues are published with NML's diagnostics.

use std::collections::HashMap;

use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use lsp_types::CodeAction;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionOrCommand;
use lsp_types::Command;
use nml_diagnostics::Diagnostic;
use nml_diagnostics::DiagnosticKind;
use nml_source::Url;
use nml_spell::CheckError;
use nml_spell::Issue;
use nml_spell::Segment;
use nml_workspace::CONFIG_FILE;

use crate::Result;
use crate::Server;
use crate::convert;

/// Adds a word to `[spell]`'s `words` in `nml.toml`: the argument is the word.
pub(crate) const ADD_WORD_COMMAND: &str = "nml.addWord";

/// A document to check: its segments, at a version of its analysis.
struct Job {
	url: Url,
	version: u64,
	segments: Vec<Segment>,
}

/// The issues of a document's segments, or why it could not be checked.
pub(crate) struct SpellDone {
	url: Url,
	version: u64,
	issues: std::result::Result<Vec<Vec<Issue>>, CheckError>,
}

/// The thread that checks: it owns the checker, which may not be sent between threads.
pub(crate) struct SpellWorker {
	name: &'static str,
	jobs: Sender<Job>,
	pub(crate) done: Receiver<SpellDone>,
}

impl std::fmt::Debug for SpellWorker {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("SpellWorker")
			.field("name", &self.name)
			.finish()
	}
}

impl SpellWorker {
	/// Starts the checker of `[spell]`, if prose is checked: an error if it does not start.
	fn start(
		config: &nml_workspace::SpellConfig,
		root: &std::path::Path,
	) -> Option<std::result::Result<Self, CheckError>> {
		config.checker?;
		let (jobs, receiver) = crossbeam_channel::unbounded::<Job>();
		let (sender, done) = crossbeam_channel::unbounded();
		let (started, start) = crossbeam_channel::bounded(1);
		let (config, root) = (config.clone(), root.to_path_buf());
		std::thread::spawn(move || {
			let mut checker = match nml_spell::checker(&config, &root)? {
				Ok(checker) => {
					let _ = started.send(Ok(checker.name()));
					checker
				}
				Err(error) => {
					let _ = started.send(Err(error));
					return None;
				}
			};
			let mut caches: HashMap<Url, nml_spell::Cache> = HashMap::new();
			while let Ok(first) = receiver.recv() {
				// Only the last version of each document is checked.
				let mut latest: Vec<Job> = Vec::new();
				for job in std::iter::once(first).chain(receiver.try_iter()) {
					latest.retain(|other| other.url != job.url);
					latest.push(job);
				}
				for job in latest {
					let cache = caches.entry(job.url.clone()).or_default();
					let issues = cache.check(checker.as_mut(), &job.segments);
					let done = SpellDone {
						url: job.url,
						version: job.version,
						issues,
					};
					if sender.send(done).is_err() {
						return Some(());
					}
				}
			}
			Some(())
		});
		match start.recv() {
			Ok(Ok(name)) => Some(Ok(Self { name, jobs, done })),
			Ok(Err(error)) => Some(Err(error)),
			Err(_) => None,
		}
	}
}

impl Server {
	/// Starts the checker `[spell]` configures, if any. The client is told if it does not
	/// start.
	pub(crate) fn start_spell(&mut self) {
		self.spell = None;
		let (Some(config), Some(root)) = (&self.config, &self.root) else {
			return;
		};
		match SpellWorker::start(&config.spell, root) {
			None => {}
			Some(Ok(worker)) => self.spell = Some(worker),
			Some(Err(error)) => {
				let message = format!("spelling is not checked: {error}");
				self.show_message(lsp_types::MessageType::WARNING, message);
			}
		}
	}

	/// Sends an open document's prose to the checker.
	pub(crate) fn check_spelling(&mut self, url: &Url) {
		let (Some(worker), Some(analysis)) = (&self.spell, self.analyses.get(url)) else {
			return;
		};
		self.spell_version += 1;
		let segments = nml_spell::segments(&analysis.document);
		let job = Job {
			url: url.clone(),
			version: self.spell_version,
			segments: segments.clone(),
		};
		self.spell_segments
			.insert(url.clone(), (self.spell_version, segments));
		let _ = worker.jobs.send(job);
	}

	/// The checker checked a document: its issues are published, if the document did not
	/// change since.
	pub(crate) fn spell_done(&mut self, done: SpellDone) -> Result<()> {
		let Some((version, segments)) = self.spell_segments.get(&done.url) else {
			return Ok(());
		};
		if *version != done.version || !self.buffers.contains_key(&done.url) {
			return Ok(());
		}
		let issues = match done.issues {
			Ok(issues) => issues,
			Err(error) => {
				// The checker stopped: it is not asked again.
				self.spell = None;
				self.spell_diagnostics.clear();
				let message = format!("spelling is no longer checked: {error}");
				self.show_message(lsp_types::MessageType::WARNING, message);
				return self.publish_document(&done.url);
			}
		};
		let diagnostics: Vec<Diagnostic> = nml_spell::diagnostics(segments, &issues)
			.into_iter()
			.filter(|diagnostic| convert::file(diagnostic) == done.url)
			.collect();
		self.spell_diagnostics.insert(done.url.clone(), diagnostics);
		self.publish_document(&done.url)
	}

	/// The spelling diagnostics of a document, for the protocol: their source is the checker,
	/// and they are information or hints rather than warnings.
	pub(crate) fn spell_lsp_diagnostics(&self, url: &Url) -> Vec<lsp_types::Diagnostic> {
		let (Some(worker), Some(diagnostics)) = (&self.spell, self.spell_diagnostics.get(url))
		else {
			return Vec::new();
		};
		(diagnostics.iter())
			.map(|diagnostic| {
				let mut converted = convert::diagnostic(diagnostic, &self.localizer);
				converted.source = Some(worker.name.into());
				converted.severity = Some(match diagnostic.kind {
					DiagnosticKind::Style { .. } => lsp_types::DiagnosticSeverity::HINT,
					_ => lsp_types::DiagnosticSeverity::INFORMATION,
				});
				converted
			})
			.collect()
	}

	/// The spelling diagnostics of a document, for its code actions.
	pub(crate) fn spell_diagnostics_of(&self, url: &Url) -> &[Diagnostic] {
		self.spell_diagnostics.get(url).map_or(&[], Vec::as_slice)
	}

	/// The action that adds the word of a spelling diagnostic to the workspace's words.
	pub(crate) fn add_word_action(&self, diagnostic: &Diagnostic) -> Option<CodeActionOrCommand> {
		if !matches!(diagnostic.kind, DiagnosticKind::Spelling { .. }) || self.config.is_none() {
			return None;
		}
		let written = diagnostic.primary().location.content();
		let word: String = written.chars().filter(|c| *c != '\\').collect();
		let title = format!("Add “{word}” to the workspace's words");
		Some(CodeActionOrCommand::CodeAction(CodeAction {
			title: title.clone(),
			kind: Some(CodeActionKind::QUICKFIX),
			command: Some(Command::new(
				title,
				ADD_WORD_COMMAND.into(),
				Some(vec![word.into()]),
			)),
			..CodeAction::default()
		}))
	}

	/// Adds a word to `[spell]`'s `words` in `nml.toml`, and checks the open documents
	/// again.
	pub(crate) fn add_word(&mut self, arguments: &[serde_json::Value]) -> Result<()> {
		let word = (arguments.first())
			.and_then(serde_json::Value::as_str)
			.ok_or("`nml.addWord` takes a word")?;
		let (Some(root), Some(config)) = (&self.root, &self.config) else {
			return Err("adding a word needs a workspace with an `nml.toml`".into());
		};
		let path = root.join(CONFIG_FILE);
		let text = std::fs::read_to_string(&path)?;
		std::fs::write(&path, config.spell.with_word(&text, word))?;
		self.reload_config();
		Ok(())
	}

	/// Reads `nml.toml` again if it changed since it was read: the checker is started again
	/// and the open documents checked again.
	pub(crate) fn reload_config_if_changed(&mut self) {
		if self.config_modified() != self.config_mtime {
			self.reload_config();
		}
	}

	pub(crate) fn config_modified(&self) -> Option<std::time::SystemTime> {
		let path = self.root.as_ref()?.join(CONFIG_FILE);
		std::fs::metadata(path).ok()?.modified().ok()
	}

	fn reload_config(&mut self) {
		self.config_mtime = self.config_modified();
		self.config = crate::read_config(self.root.as_deref());
		self.spell_diagnostics.clear();
		self.spell_segments.clear();
		self.start_spell();
		self.start_apps();
		let urls: Vec<Url> = self.analyses.keys().cloned().collect();
		for url in urls {
			self.check_spelling(&url);
			let _ = self.publish_document(&url);
		}
	}
}
