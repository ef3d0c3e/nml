use nml_diagnostics::Diagnostic;
use nml_diagnostics::DiagnosticKind;
use nml_diagnostics::DiagnosticMessage;
use nml_document::ElementId;
use nml_document::ElementKind;
use nml_document::Export;
use nml_document::SymbolKind;
use nml_grammar::Atom;
use nml_grammar::Node;
use nml_grammar::Rule;
use nml_grammar::RuleError;
use nml_source::Token;

use crate::Language;
use crate::attributes;
use crate::language::plain_text;

/// The deepest heading level, as in HTML.
const MAX_LEVEL: usize = 6;

/// `# Title`, … `###### Title`, with optional attributes in braces: `{#ref}` exports the
/// heading under `ref`, and `.class` adds a class (`.unnumbered`, `.unlisted`, or any HTML
/// class): `# Title {#ref .unlisted}`.
pub(crate) fn add(language: &mut Language) -> Result<(), RuleError> {
	let rule = Rule::new(
		"heading",
		vec![
			Atom::LineStart,
			Atom::capture("level", Atom::run('#', 1)).with_class("operator"),
			Atom::literal(" "),
			Atom::capture("title", Atom::InlineContent),
			attributes::atoms(" {"),
			Atom::LineEnd,
		],
	)
	.with_doc(
		"**Heading**: `#` to `######` and a title, one `#` per level.\n\n\
		```nml\n## Installation {#install .unlisted}\n```\n\n\
		In braces, `#name` makes it referenceable as `[[name]]`, and `.class` gives it an HTML \
		class (`unlisted` keeps it out of the table of contents, `unnumbered` unnumbers it).",
	)
	.with_snippet("# ${1:Title}");
	language.add(rule, |lower, m| {
		let level_token = &m.capture("level").unwrap().token;
		let mut level = level_token.content().len();
		if level > MAX_LEVEL {
			let kind = DiagnosticKind::HeadingTooDeep {
				level,
				max: MAX_LEVEL,
			};
			let message = DiagnosticMessage::new(level_token.clone());
			lower.diagnostics.push(Diagnostic::new(kind, message));
			level = MAX_LEVEL;
		}
		let (attributes, reference) = attributes::lower(lower, m);

		let heading = ElementKind::Heading { level: level as u8 };
		lower
			.builder
			.open_with(heading, m.token.clone(), attributes);
		let title = match m.capture("title").map(|capture| &capture.value) {
			Some(nml_grammar::Value::Nodes(nodes)) => nodes.clone(),
			_ => Vec::new(),
		};
		// A task: the title starts with a state's keyword, which is shown apart.
		let title = task_state(lower, title);
		lower.nodes(&title);
		let element = lower.builder.close();

		if let Some(reference) = reference {
			let title = plain_text(&title);
			let export = heading_export(reference.content(), element, title);
			lower.export(export, reference);
		}
	})?;
	Ok(())
}

/// A title without the keyword of its task state, if it starts with one: the keyword is
/// written as a [`TaskState`](ElementKind::TaskState).
fn task_state(lower: &mut crate::Lower<'_, '_>, mut title: Vec<Node>) -> Vec<Node> {
	let Some(Node::Text(first)) = title.first() else {
		return title;
	};
	let content = first.content();
	let keyword = content.split([' ', '\t']).next().unwrap_or_default();
	let Some(done) = lower.resolver.task_states().get(keyword) else {
		return title;
	};
	let rest = &content[keyword.len()..];
	// The keyword alone, or before the rest of the title.
	if !(rest.is_empty() && title.len() == 1 || rest.starts_with([' ', '\t'])) {
		return title;
	}
	let start = first.start();
	let keyword_token = Token::new(first.source().clone(), start..start + keyword.len());
	let blanks = rest.len() - rest.trim_start().len();
	let rest_token = Token::new(
		first.source().clone(),
		start + keyword.len() + blanks..first.end(),
	);
	let kind = ElementKind::TaskState {
		keyword: keyword.into(),
		done,
	};
	lower.builder.leaf(kind, keyword_token);
	match rest_token.content().is_empty() {
		true => {
			title.remove(0);
		}
		false => title[0] = Node::Text(rest_token),
	}
	title
}

/// The symbol of a named heading.
pub fn heading_export(name: &str, element: ElementId, title: String) -> Export {
	Export::new(name, SymbolKind::Heading, Some(element)).with("title", title)
}

#[cfg(test)]
mod tests {
	use nml_diagnostics::assert_diagnostics;

	use crate::tests::check;

	#[test]
	fn headings() {
		let compiled = check(
			"# Title\n## Incremental **builds** {#builds}\ntext\n###### Deep",
			r#"document[h1["Title"] h2#builds["Incremental " Bold["builds"]] paragraph["text"] h6["Deep"]]"#,
		);
		assert_diagnostics!(compiled.diagnostics, []);
		let export = &compiled.unit.exports[0];
		assert_eq!(export.name, "builds");
		assert_eq!(export.property("title"), Some("Incremental builds"));
		let (file, range) = export.declared.clone().unwrap();
		assert_eq!(file, "page.nml");
		assert_eq!(&compiled.unit.document.source().content()[range], "builds");
	}

	#[test]
	fn attributes() {
		let compiled = check(
			"# A {.unnumbered .unlisted}\n## B {#b .x .unlisted .x}\n### C {.y #c}\n# D {x}",
			r#"document[h1["A"] h2#b["B"] h3#c["C"] h1["D {x}"]]"#,
		);
		assert_diagnostics!(compiled.diagnostics, []);
		let document = &compiled.unit.document;
		let classes: Vec<_> = document
			.children(document.root())
			.map(|(_, heading)| heading.attributes.classes.join(" "))
			.collect();
		assert_eq!(classes, ["unnumbered unlisted", "x unlisted", "y", ""]);
		assert_eq!(compiled.unit.exports.len(), 2);

		let compiled = compile_text("# A {#a #b}");
		assert_diagnostics!(compiled.diagnostics, [2011 @ 9..10]);
		let compiled = compile_text("# A {#a .}");
		assert_diagnostics!(compiled.diagnostics, [1003]);
		let compiled = compile_text("# A {#a}x");
		assert_diagnostics!(compiled.diagnostics, [1003]);
	}

	#[test]
	fn heading_errors() {
		let compiled = check("####### Too deep", r#"document[h6["Too deep"]]"#);
		assert_diagnostics!(compiled.diagnostics, [2001 @ 0..7]);

		let compiled = check("# A {#x}\n# B {#x}", r#"document[h1#x["A"] h1#x["B"]]"#);
		assert_diagnostics!(compiled.diagnostics, [2002 @ 15..16]);
		assert_eq!(compiled.unit.exports.len(), 1);

		// `#` at the start of a line is always a heading marker.
		let compiled = compile_text("#hashtag");
		assert_diagnostics!(compiled.diagnostics, [1001 @ 1..2]);
	}

	use crate::tests::compile_text;

	#[test]
	fn sections() {
		let compiled = compile_text(concat!(
			"Intro *with* `code`.\n\n",
			"# Title\n",
			"First\nparagraph.\n\n",
			" * one\n",
			" * two\n\n",
			"## Deeper **part**\n",
			"```rust\nfn main() {}\n```\n",
			"# Empty\n",
		));
		assert_diagnostics!(compiled.diagnostics, []);
		let document = &compiled.unit.document;
		let sections: Vec<_> = (document.sections().into_iter())
			.map(|section| (section.heading.is_some(), section.title, section.text))
			.collect();
		assert_eq!(
			sections,
			[
				(false, "".into(), "Intro with code.".into()),
				(true, "Title".into(), "First paragraph. one two".into()),
				(true, "Deeper part".into(), "fn main() {}".into()),
				(true, "Empty".into(), "".into()),
			]
		);

		// Nothing before the first heading: no section for it.
		let compiled = compile_text("# Only\ntext\n");
		let sections = compiled.unit.document.sections();
		assert_eq!(sections.len(), 1);
		assert_eq!(sections[0].token.start(), 0);
	}
}
