//! The variables modules declare, in editors: their names and values completed where a page
//! sets them, and their documentation on hover.

use std::collections::BTreeMap;

use lsp_types::CompletionItemKind;
use nml_lang::Declaration;
use nml_lang::Resolver;
use nml_lang::VariableKind;

use crate::Analysis;
use crate::Server;
use crate::completion::Candidate;
use crate::completion::candidate;

impl Server {
	/// The declaration of the variable `name` as written in the unit of `analysis`: under
	/// the namespace of a module it imports, by the full name of a module, or under the last
	/// name of a module of the standard library it does not import.
	pub(crate) fn declaration(&self, analysis: &Analysis, name: &str) -> Option<Declaration> {
		let (first, rest) = name.split_once('.')?;
		if let Some((_, module)) =
			(analysis.modules.iter()).find(|(namespace, _)| namespace == first)
		{
			let full = format!("{module}.{rest}");
			return (analysis.declarations.iter())
				.find(|declaration| declaration.name == full)
				.cloned();
		}
		let resolver = self.resolver();
		let parts: Vec<&str> = name.split('.').collect();
		let modules = (2..parts.len())
			.rev()
			.map(|end| parts[..end].join("."))
			.chain(std::iter::once(format!("std.{first}")));
		for module in modules {
			if let Ok((_, source)) = resolver.module(&module) {
				let full = match name.starts_with(&format!("{module}.")) {
					true => name.to_string(),
					false => format!("{module}.{rest}"),
				};
				return nml_lang::declarations(&self.language, &module, &source)
					.into_iter()
					.find(|declaration| declaration.name == full);
			}
		}
		None
	}

	/// The names of the variables the modules of `analysis` declare, under their namespaces.
	pub(crate) fn variable_name_candidates(&self, analysis: &Analysis) -> Vec<Candidate> {
		let mut candidates = Vec::new();
		for declaration in &analysis.declarations {
			let Some((namespace, _)) =
				(analysis.modules.iter()).find(|(_, module)| *module == declaration.module)
			else {
				continue;
			};
			let name = format!("{namespace}.{}", declaration.local);
			let detail = Some(declaration.kind.describe());
			let doc = declaration_doc(declaration, &name);
			candidates.push(candidate(name, detail, CompletionItemKind::VARIABLE).documented(doc));
		}
		candidates
	}

	/// The values of the variable `name`, `value` being written so far: the words of its kind,
	/// or the values the workspace's pages give it (item by item for a list, part by part
	/// for paths).
	pub(crate) fn variable_value_candidates(
		&self,
		analysis: &Analysis,
		name: &str,
		value: &str,
	) -> Vec<Candidate> {
		let Some(declaration) = self.declaration(analysis, name) else {
			return Vec::new();
		};
		let words = |words: &[String]| -> Vec<Candidate> {
			(words.iter())
				.map(|word| candidate(word.clone(), None, CompletionItemKind::ENUM_MEMBER))
				.collect()
		};
		let source = declaration.like.as_deref().unwrap_or(&declaration.name);
		let source_kind = match &declaration.like {
			Some(like) => (analysis.declarations.iter())
				.find(|d| d.name == *like)
				.map_or(declaration.kind.clone(), |d| d.kind.clone()),
			None => declaration.kind.clone(),
		};
		match &declaration.kind {
			VariableKind::Choice(choices) => return words(choices),
			VariableKind::Boolean => return words(&["true".into(), "false".into()]),
			VariableKind::Number => return Vec::new(),
			_ => {}
		}
		let used = self.used_values(source, &source_kind);
		match &declaration.kind {
			VariableKind::List | VariableKind::Paths => {
				// The items written before the one being written.
				let done_len = value.rfind(',').map_or(0, |at| {
					at + 1 + (value[at + 1..].len() - value[at + 1..].trim_start().len())
				});
				let (done, current) = value.split_at(done_len);
				let given: Vec<String> = (done.split(','))
					.map(|item| nml_workspace::wiki::fold(item.trim()))
					.collect();
				let (lead, items) = match (&declaration.kind, current.rfind('/')) {
					// A path: the parts under what is written of it.
					(VariableKind::Paths, Some(at)) => {
						let parent = nml_workspace::wiki::fold(current[..at].trim());
						let parts = (used.iter()).filter_map(|path| {
							let rest = path.get(parent.len()..)?.strip_prefix('/')?;
							(nml_workspace::wiki::fold(&path[..parent.len()]) == parent)
								.then(|| rest.split('/').next().unwrap_or(rest).to_string())
						});
						(&value[..done_len + at + 1], dedupe(parts))
					}
					(VariableKind::Paths, None) => (
						done,
						dedupe(
							used.iter()
								.map(|path| path.split('/').next().unwrap_or(path).to_string()),
						),
					),
					_ => (
						done,
						(used.into_iter())
							.filter(|item| !given.contains(&nml_workspace::wiki::fold(item)))
							.collect(),
					),
				};
				let typed = &value[..lead.len()];
				items
					.into_iter()
					.map(|item| {
						candidate(item, None, CompletionItemKind::VALUE).led_by(typed, lead)
					})
					.collect()
			}
			_ => used
				.into_iter()
				.map(|item| candidate(item, None, CompletionItemKind::VALUE))
				.collect(),
		}
	}

	/// The tags, or the categories, of the workspace's pages, as they are spelled, with how
	/// many pages each holds; the closing backtick too if `suffix` does not start with one.
	pub(crate) fn filed_candidates(&self, category: bool, suffix: &str) -> Vec<Candidate> {
		let Some(index) = self.index() else {
			return Vec::new();
		};
		let kind = match category {
			true => nml_workspace::wiki::TagKind::Category,
			false => nml_workspace::wiki::TagKind::Tag,
		};
		let close = if suffix.starts_with('`') { "" } else { "`" };
		(index.tag_counts(kind).unwrap_or_default().into_iter())
			.map(|(name, count)| {
				let detail = Some(format!("{count} page{}", if count == 1 { "" } else { "s" }));
				let text = format!("{name}{close}");
				candidate(name, detail, CompletionItemKind::VALUE).inserting(text)
			})
			.collect()
	}

	/// The values the workspace's pages give the variable `name` (its full name): a list's
	/// and paths' items, once each whatever their case, spelled as most pages spell them.
	fn used_values(&self, name: &str, kind: &VariableKind) -> Vec<String> {
		let Some(index) = self.index() else {
			return Vec::new();
		};
		let values = index.variable_values(name).unwrap_or_default();
		let items = values.iter().flat_map(|(_, value)| match kind {
			VariableKind::List | VariableKind::Paths => {
				let kind = match kind {
					VariableKind::List => nml_workspace::wiki::TagKind::Tag,
					_ => nml_workspace::wiki::TagKind::Category,
				};
				nml_workspace::wiki::parse(kind, value)
			}
			_ => vec![value.trim().to_string()],
		});
		// The most used spelling of each.
		let mut counts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
		for item in items.filter(|item| !item.is_empty()) {
			let spellings = counts.entry(nml_workspace::wiki::fold(&item)).or_default();
			*spellings.entry(item).or_default() += 1;
		}
		counts
			.into_values()
			.filter_map(|spellings| {
				(spellings.into_iter())
					.max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
					.map(|(spelling, _)| spelling)
			})
			.collect()
	}
}

/// `items` once each, whatever their case, in order.
fn dedupe(items: impl Iterator<Item = String>) -> Vec<String> {
	let mut seen = std::collections::HashSet::new();
	items
		.filter(|item| !item.is_empty() && seen.insert(nml_workspace::wiki::fold(item)))
		.collect()
}

/// The documentation of a declared variable, written as `written`.
pub(crate) fn declaration_doc(declaration: &Declaration, written: &str) -> String {
	let mut doc = format!("**`{written}`**: {}", declaration.kind.describe());
	if !declaration.doc.is_empty() {
		doc.push_str("\n\n");
		doc.push_str(&declaration.doc);
	}
	doc.push_str(&format!(
		"\n\nA variable of `{}`: `{}`.",
		declaration.module, declaration.name
	));
	doc
}
