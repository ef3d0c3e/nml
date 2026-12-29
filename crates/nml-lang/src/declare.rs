//! `:declare name = kind`: the variables a module reads, which the pages that import it set.
//!
//! ```nml
//! :: Its tags, separated by commas.
//! :declare tags = list
//! ```
//!
//! A page that imports the module as `wiki` sets `wiki.tags`; the variable's own name, which
//! the workspace and scripts see, is the module's then the variable's: `std.wiki.tags`. The
//! `::` comment lines right above a declaration document it, for editors.

use std::sync::Arc;

use nml_diagnostics::Diagnostic;
use nml_diagnostics::DiagnosticKind;
use nml_diagnostics::DiagnosticMessage;
use nml_grammar::Atom;
use nml_grammar::Node;
use nml_grammar::Rule;
use nml_grammar::RuleError;
use nml_grammar::RuleMatch;
use nml_source::Source;
use nml_source::Token;

use crate::Language;
use crate::Lower;

/// What a declared variable holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableKind {
	/// Any text.
	Text,
	/// A number.
	Number,
	/// `true` or `false`.
	Boolean,
	/// Names separated by commas.
	List,
	/// Paths of names separated by `/`, separated by commas: `languages/rust, tools`.
	Paths,
	/// One of these words.
	Choice(Vec<String>),
}

impl VariableKind {
	/// The kind written in a declaration: `text`, `number`, `boolean`, `list`, `paths` or
	/// `one of a, b, c`.
	pub fn parse(text: &str) -> Option<Self> {
		let text = text.trim();
		if let Some(choices) = text.strip_prefix("one of ") {
			let choices: Vec<String> = (choices.split(','))
				.map(|choice| choice.trim().to_string())
				.collect();
			if choices.iter().any(String::is_empty) {
				return None;
			}
			return Some(Self::Choice(choices));
		}
		Some(match text {
			"text" => Self::Text,
			"number" => Self::Number,
			"boolean" => Self::Boolean,
			"list" => Self::List,
			"paths" => Self::Paths,
			_ => return None,
		})
	}

	/// Whether `value` is one this kind holds.
	pub fn accepts(&self, value: &str) -> bool {
		let value = value.trim();
		match self {
			Self::Text | Self::List | Self::Paths => true,
			Self::Number => value.parse::<f64>().is_ok(),
			Self::Boolean => value == "true" || value == "false",
			Self::Choice(choices) => choices.iter().any(|choice| choice == value),
		}
	}

	/// How it is written in a declaration.
	pub fn describe(&self) -> String {
		match self {
			Self::Text => "text".into(),
			Self::Number => "number".into(),
			Self::Boolean => "boolean".into(),
			Self::List => "list".into(),
			Self::Paths => "paths".into(),
			Self::Choice(choices) => format!("one of {}", choices.join(", ")),
		}
	}
}

/// A variable a module declares.
#[derive(Debug, Clone)]
pub struct Declaration {
	/// Its own name: the module's, then the variable's, `std.wiki.tags`.
	pub name: String,
	/// Its name in the module, `tags`.
	pub local: String,
	/// The module, `std.wiki`.
	pub module: String,
	pub kind: VariableKind,
	/// The variable whose values are also this one's, for editors to complete them: `like
	/// tags` in the declaration. Its own name.
	pub like: Option<String>,
	/// The `::` comment lines right above it, as Markdown.
	pub doc: String,
	/// Where it is declared, in the module.
	pub token: Token,
}

/// The kind, and the variable whose values it shares, written after `=`: `text like tags`.
fn parse_value(text: &str) -> Option<(VariableKind, Option<String>)> {
	let (kind, like) = match text.rsplit_once(" like ") {
		Some((kind, like)) if crate::variable::is_variable_name(like.trim()) => {
			(kind, Some(like.trim().to_string()))
		}
		_ => (text, None),
	};
	Some((VariableKind::parse(kind)?, like))
}

pub(crate) fn add(language: &mut Language) -> Result<(), RuleError> {
	let rule = Rule::new(
		"declare",
		vec![
			Atom::LineStart,
			Atom::capture("command", Atom::literal(":declare ")).with_class("keyword"),
			Atom::capture("name", Atom::Text).with_class("variable"),
			Atom::literal(" = "),
			Atom::capture("kind", Atom::RestOfLine).with_class("type"),
			Atom::LineEnd,
		],
	)
	.with_doc(
		"**Variable declaration**, in a module: `:declare name = kind`.\n\n\
		A variable the module reads, which the pages that import it set as \
		`namespace.name`. Its kind is `text`, `number`, `boolean`, `list`, `paths` or \
		`one of a, b, c`; `like other` after it shares the values of another variable for \
		completion. The `::` comment lines right above it document it.",
	)
	.with_snippet(":declare ${1:name} = ${0:text}");
	language.add_prologue(rule, |lower, m| {
		let name = m.capture("name").unwrap().token.clone();
		let kind = m.capture("kind").unwrap().token.clone();
		if !crate::variable::is_variable_name(name.content()) {
			let kind = DiagnosticKind::InvalidVariableName {
				name: name.content().into(),
			};
			lower
				.diagnostics
				.push(Diagnostic::new(kind, DiagnosticMessage::new(name)));
		} else if parse_value(strip_comment(kind.content())).is_none() {
			let diagnostic = DiagnosticKind::InvalidVariableKind {
				kind: strip_comment(kind.content()).trim().into(),
			};
			lower
				.diagnostics
				.push(Diagnostic::new(diagnostic, DiagnosticMessage::new(kind)));
		}
	})?;
	Ok(())
}

/// `text` without the `::` comment that may end it.
fn strip_comment(text: &str) -> &str {
	match text.find(" ::") {
		Some(at) => &text[..at],
		None => text,
	}
}

/// The variables the module `module`, whose file's source is `source`, declares, in order.
/// Its declarations that are not valid are left out: they are the module's errors.
pub fn declarations(language: &Language, module: &str, source: &Arc<Source>) -> Vec<Declaration> {
	let rules = language.rules();
	let parsed = nml_grammar::parse(rules, source.clone());
	let mut declarations = Vec::new();
	for node in &parsed.nodes {
		let Node::Match(m) = node else { continue };
		if !m.complete || rules.get(m.rule).map(|rule| rule.name.as_str()) != Some("declare") {
			continue;
		}
		if let Some(declaration) = declaration(module, m, source.content()) {
			declarations.push(declaration);
		}
	}
	declarations
}

fn declaration(module: &str, m: &RuleMatch, content: &str) -> Option<Declaration> {
	let name = m.capture("name")?.token.clone();
	let local = name.content().to_string();
	if !crate::variable::is_variable_name(&local) {
		return None;
	}
	let (kind, like) = parse_value(strip_comment(m.capture("kind")?.token.content()))?;
	Some(Declaration {
		name: format!("{module}.{local}"),
		like: like.map(|like| format!("{module}.{like}")),
		doc: doc_above(content, m.token.start()),
		local,
		module: module.to_string(),
		kind,
		token: name,
	})
}

/// The `::` comment lines right above the line that starts at `start`, as Markdown.
fn doc_above(content: &str, start: usize) -> String {
	let mut lines = Vec::new();
	for line in content[..start].lines().rev() {
		let Some(comment) = line.trim_start().strip_prefix("::") else {
			break;
		};
		lines.push(comment.strip_prefix(' ').unwrap_or(comment));
	}
	lines.reverse();
	lines.join("\n").trim().to_string()
}

/// How a variable's name written in a unit is understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
	/// Its own name: `std.wiki.tags` for `wiki.tags` when `std.wiki` is imported as `wiki`.
	pub name: String,
	/// The module it belongs to, if any.
	pub module: Option<String>,
	/// Whether it belongs to a module of the standard library that the unit does not import,
	/// under the module's last name: `nav.category` without `:import std.nav`.
	pub implicit: bool,
}

/// How the variable `name` is understood in the unit being lowered: under the namespace of
/// an imported module, it is that module's; `std.…` names a module in full; and the last
/// name of a module of the standard library that is not imported stands for it too, for the
/// pages written before modules declared their variables.
pub(crate) fn resolve(lower: &Lower<'_, '_>, name: &str) -> Resolved {
	let plain = |name: &str| Resolved {
		name: name.to_string(),
		module: None,
		implicit: false,
	};
	let Some((first, rest)) = name.split_once('.') else {
		return plain(name);
	};
	if first == "nml" {
		return plain(name);
	}
	if let Some((_, module)) = lower
		.modules
		.iter()
		.find(|(namespace, _)| namespace == first)
	{
		return Resolved {
			name: format!("{module}.{rest}"),
			module: Some(module.clone()),
			implicit: false,
		};
	}
	// A module named in full, the longest that exists.
	let parts: Vec<&str> = name.split('.').collect();
	for end in (2..parts.len()).rev() {
		let module = parts[..end].join(".");
		if lower
			.modules
			.iter()
			.any(|(_, imported)| *imported == module)
			|| (module.starts_with("std.") && lower.resolver.module(&module).is_ok())
		{
			return Resolved {
				name: name.to_string(),
				module: Some(module),
				implicit: false,
			};
		}
	}
	let module = format!("std.{first}");
	if lower.resolver.module(&module).is_ok() {
		return Resolved {
			name: format!("{module}.{rest}"),
			module: Some(module),
			implicit: true,
		};
	}
	plain(name)
}

/// The key of the variable `name` in [`Lower::variables`]: under the namespace an imported
/// module has in the unit, if it names it in full. `std.wiki.tags` is `wiki.tags` when
/// `std.wiki` is imported as `wiki`.
pub fn local_key(modules: &[(String, String)], name: &str) -> String {
	for (namespace, module) in modules {
		if let Some(rest) = name
			.strip_prefix(module.as_str())
			.and_then(|r| r.strip_prefix('.'))
		{
			return format!("{namespace}.{rest}");
		}
	}
	name.to_string()
}

/// The variables `module` declares: those of the imported modules are known, the others are
/// read from the module's file.
pub(crate) fn declarations_of(lower: &mut Lower<'_, '_>, module: &str) -> Vec<Declaration> {
	if lower.modules.iter().any(|(_, imported)| imported == module) {
		return (lower.declarations.iter())
			.filter(|declaration| declaration.module == module)
			.cloned()
			.collect();
	}
	match lower.resolver.module(module) {
		Ok((_, source)) => declarations(lower.language(), module, &source),
		Err(_) => Vec::new(),
	}
}

/// Checks the variable `written` (its name where it is set) that resolves to `resolved`, set
/// to `value`: warns if it belongs to a module that does not declare it or is not imported,
/// or if its value is not of its kind.
pub(crate) fn check(
	lower: &mut Lower<'_, '_>,
	written: &Token,
	resolved: &Resolved,
	value: &Token,
) {
	let Some(module) = &resolved.module else {
		return;
	};
	let declarations = declarations_of(lower, module);
	let warn = |kind| Diagnostic::new(kind, DiagnosticMessage::new(written.clone()));
	let Some(declaration) = declarations.iter().find(|d| d.name == resolved.name) else {
		let local = &resolved.name[module.len() + 1..];
		// The name as written, with the declared one in place of its last part.
		let prefix = &written.content()[..written.content().len().saturating_sub(local.len())];
		let suggestion = closest(local, declarations.iter().map(|d| d.local.as_str()))
			.map(|suggestion| format!("{prefix}{suggestion}"));
		let kind = DiagnosticKind::UndeclaredVariable {
			module: module.clone(),
			suggestion: suggestion.clone().unwrap_or_default(),
		};
		let mut diagnostic = warn(kind);
		if suggestion.is_some() {
			diagnostic = diagnostic.with(DiagnosticMessage::fluent(written.clone(), "suggestion"));
		}
		lower.diagnostics.push(diagnostic);
		return;
	};
	if resolved.implicit {
		let kind = DiagnosticKind::ImplicitModuleVariable {
			name: written.content().into(),
			module: module.clone(),
		};
		lower.diagnostics.push(warn(kind));
	}
	if !declaration.kind.accepts(value.content()) {
		let kind = DiagnosticKind::InvalidVariableValue {
			name: written.content().into(),
			kind: declaration.kind.describe(),
		};
		lower
			.diagnostics
			.push(Diagnostic::new(kind, DiagnosticMessage::new(value.clone())));
	}
}

/// The name of `names` closest to `name`, if one is close enough to be a typo of it.
fn closest<'a>(name: &str, names: impl Iterator<Item = &'a str>) -> Option<String> {
	names
		.map(|candidate| (distance(name, candidate), candidate))
		.filter(|(distance, candidate)| *distance <= (candidate.chars().count() / 3).max(1))
		.min()
		.map(|(_, candidate)| candidate.to_string())
}

/// How many characters to insert, delete or replace to make `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
	let b: Vec<char> = b.chars().collect();
	let mut row: Vec<usize> = (0..=b.len()).collect();
	for (i, ca) in a.chars().enumerate() {
		let mut previous = row[0];
		row[0] = i + 1;
		for (j, cb) in b.iter().enumerate() {
			let replaced = previous + usize::from(ca != *cb);
			previous = row[j + 1];
			row[j + 1] = replaced.min(row[j] + 1).min(previous + 1);
		}
	}
	row[b.len()]
}

#[cfg(test)]
mod tests {
	use nml_diagnostics::DiagnosticKind;
	use nml_diagnostics::assert_diagnostics;

	use super::VariableKind;
	use crate::tests::compile_with;

	const WIKI: &str =
		":: The module.\n\n:: Its tags.\n:declare tags = list\n:declare order = number\n";

	/// The names and values the unit exports.
	fn exported(compiled: &crate::Compiled) -> Vec<(String, String)> {
		(compiled.unit.exports.iter())
			.map(|e| {
				(
					e.name.clone(),
					e.property("value").unwrap_or_default().to_string(),
				)
			})
			.collect()
	}

	#[test]
	fn names_under_a_namespace_are_the_modules() {
		let files = [("modules/std/wiki.nml", WIKI)];
		let compiled = compile_with(
			":import std.wiki\n:export wiki.tags = a, b\n\n%wiki.tags% %std.wiki.tags%\n",
			&files,
		);
		assert_diagnostics!(compiled.diagnostics, []);
		assert_eq!(
			exported(&compiled),
			[("std.wiki.tags".into(), "a, b".into())]
		);
		assert_eq!(compiled.declarations.len(), 2);
		assert_eq!(compiled.declarations[0].name, "std.wiki.tags");
		assert_eq!(compiled.declarations[0].doc, "Its tags.");
		// Another namespace.
		let compiled = compile_with(":import std.wiki as w\n:export w.tags = a\n", &files);
		assert_diagnostics!(compiled.diagnostics, []);
		assert_eq!(exported(&compiled), [("std.wiki.tags".into(), "a".into())]);
		// In full, without the import.
		let compiled = compile_with(":export std.wiki.tags = a\n", &files);
		assert_diagnostics!(compiled.diagnostics, []);
		assert_eq!(exported(&compiled), [("std.wiki.tags".into(), "a".into())]);
		// Set twice, by both names.
		let compiled = compile_with(
			":import std.wiki\n:export wiki.tags = a\n:export std.wiki.tags = b\n",
			&files,
		);
		assert_diagnostics!(compiled.diagnostics, [2006]);
	}

	#[test]
	fn names_of_modules_warn() {
		let files = [("modules/std/wiki.nml", WIKI)];
		// Without the import: still the module's, with a warning.
		let compiled = compile_with(":export wiki.tags = a\n", &files);
		assert_diagnostics!(compiled.diagnostics, [2041 @ 8..17]);
		assert_eq!(exported(&compiled), [("std.wiki.tags".into(), "a".into())]);
		// Not declared: the closest name is suggested.
		let compiled = compile_with(":import std.wiki\n:export wiki.tag = a\n", &files);
		assert_diagnostics!(compiled.diagnostics, [2040 @ 25..33]);
		assert!(matches!(
			&compiled.diagnostics[0].kind,
			DiagnosticKind::UndeclaredVariable { suggestion, .. } if suggestion == "wiki.tags"
		));
		// Not of its kind.
		let compiled = compile_with(":import std.wiki\n:set wiki.order = first\n", &files);
		assert_diagnostics!(compiled.diagnostics, [2042 @ 35..40]);
		// Other names are the page's own.
		let compiled = compile_with(":set title = A\n:set site.name = B\n", &files);
		assert_diagnostics!(compiled.diagnostics, []);
	}

	#[test]
	fn invalid_declarations() {
		let compiled = compile_with(":declare a = words\n:declare b = text like a\n", &[]);
		assert_diagnostics!(compiled.diagnostics, [2039 @ 13..18]);
	}

	#[test]
	fn kinds() {
		assert_eq!(VariableKind::parse(" list "), Some(VariableKind::List));
		assert_eq!(
			VariableKind::parse("one of a, b"),
			Some(VariableKind::Choice(vec!["a".into(), "b".into()]))
		);
		assert_eq!(VariableKind::parse("one of a,"), None);
		assert_eq!(VariableKind::parse("words"), None);
		assert!(VariableKind::Number.accepts(" 2.5 "));
		assert!(!VariableKind::Number.accepts("two"));
		assert!(VariableKind::Boolean.accepts("true"));
		assert!(!VariableKind::Boolean.accepts("yes"));
		assert_eq!(
			super::parse_value("text like tags"),
			Some((VariableKind::Text, Some("tags".into())))
		);
	}

	#[test]
	fn closest() {
		let names = ["tags", "category", "tag_page"];
		assert_eq!(
			super::closest("tag", names.into_iter()),
			Some("tags".into())
		);
		assert_eq!(
			super::closest("categroy", names.into_iter()),
			Some("category".into())
		);
		assert_eq!(super::closest("foo", names.into_iter()), None);
	}

	#[test]
	fn docs_above() {
		let content = ":: Module.\n\n:: Its tags,\n:: by commas.\n:declare tags = list\n";
		let start = content.find(":declare").unwrap();
		assert_eq!(super::doc_above(content, start), "Its tags,\nby commas.");
		assert_eq!(super::doc_above(":declare a = text\n", 0), "");
	}
}
