//! Documents compiled from source text, laid out.

use std::collections::HashMap;
use std::sync::Arc;

use nml_document::Document;
use nml_document::ElementKind;
use nml_lang::Language;
use nml_lang::MemoryResolver;
use nml_source::Source;
use nml_source::Url;

use super::*;

fn document(text: &str) -> Document {
	let source = Source::new(Url::parse("file:///page.nml").unwrap(), text.into(), 0);
	let compiled = nml_lang::compile(
		&Language::builtin(),
		Arc::new(source),
		"page.nml",
		Arc::new(MemoryResolver::default()),
	);
	assert!(
		compiled.diagnostics.is_empty(),
		"{:?}",
		compiled.diagnostics
	);
	compiled.unit.document
}

thread_local! {
	/// The document last laid out, for tests that look at its elements.
	static REGION_DOCUMENT: std::cell::RefCell<Option<Document>> = const { std::cell::RefCell::new(None) };
}

fn screen_with(text: &str, width: usize, image: ImageSize<'_>) -> Screen {
	let document = document(text);
	let screen = layout(&document, &HashMap::new(), &Options { width, image });
	REGION_DOCUMENT.with(|kept| *kept.borrow_mut() = Some(document));
	screen
}

fn screen(text: &str, width: usize) -> Screen {
	screen_with(text, width, &|_, _, _| None)
}

fn lines(text: &str, width: usize) -> Vec<String> {
	screen(text, width).lines
}

/// The text of each highlight of a group.
fn highlighted(screen: &Screen, group: &str) -> Vec<String> {
	(screen.highlights.iter())
		.filter(|h| h.group == group)
		.map(|h| screen.lines[h.line][h.start..h.end].to_string())
		.collect()
}

#[test]
fn paragraphs() {
	assert_eq!(
		lines("one two three four\n\nfive", 9),
		["one two", "three", "four", "", "five"]
	);
	let screen = screen("a *b* **c d** e", 80);
	assert_eq!(screen.lines, ["a b c d e"]);
	assert_eq!(highlighted(&screen, "Italic"), ["b"]);
	assert_eq!(highlighted(&screen, "Bold"), ["c d"]);
}

#[test]
fn headings() {
	let screen = screen("# Title\ntext\n## Sub\n### Deep", 80);
	assert_eq!(
		screen.lines,
		[
			"1. Title",
			"━━━━━━━━",
			"",
			"text",
			"",
			"1.1. Sub",
			"────────",
			"",
			"1.1.1. Deep"
		]
	);
	assert_eq!(highlighted(&screen, "Heading1"), ["1. Title", "━━━━━━━━"]);
	assert_eq!(
		highlighted(&screen, "HeadingNumber"),
		["1.", "1.1.", "1.1.1."]
	);
}

#[test]
fn lists() {
	assert_eq!(
		lines(" * a\n * b long words\n ** nested\n\ntext", 12),
		["• a", "• b long", "  words", "  • nested", "", "text"]
	);
	let numbered = lines(
		" - a\n - b\n - c\n - d\n - e\n - f\n - g\n - h\n - i\n - j",
		80,
	);
	assert_eq!(numbered[0], "1.  a");
	assert_eq!(numbered[9], "10. j");
	assert_eq!(lines(" -[bullet=i] a\n - b", 80), ["i.  a", "ii. b"]);
	assert_eq!(lines(" * [ ] a\n * [x] b", 80), ["• ☐ a", "• ☑ b"]);
}

#[test]
fn quotes() {
	let screen = screen("> a\n> b\n", 80);
	assert_eq!(screen.lines, ["│ a b"]);
	assert_eq!(highlighted(&screen, "Quote"), ["│ "]);
}

#[test]
fn code_blocks() {
	let screen = screen("```rust[numbers=false]\nfn main() {}\nlet x;\n```", 80);
	assert_eq!(screen.lines, ["fn main() {}", "let x;"]);
	assert_eq!(
		screen.code.clone(),
		[Code {
			language: Some("rust".into()),
			line: 0,
			columns: vec![0, 0],
		}]
	);
	let listed = self::screen(" * a\n\n```[line_offset=9]\na\nb\n```", 80);
	assert_eq!(listed.lines, ["• a", "", " 9 │ a", "10 │ b"]);
	assert_eq!(listed.code[0].columns, [" 9 │ ".len(); 2]);
	assert_eq!(highlighted(&listed, "LineNumber"), [" 9 │ ", "10 │ "]);
}

#[test]
fn links() {
	let screen = screen("see [the site](https://x.y) now", 80);
	assert_eq!(screen.lines, ["see the site now"]);
	assert_eq!(
		screen.links,
		[Link {
			line: 0,
			start: 4,
			end: 12,
			target: "https://x.y".into(),
			reference: None,
		}]
	);
}

#[test]
fn tables() {
	let lines = lines("| a | bb |\n|---|---:|\n| ccc | d |", 80);
	assert_eq!(
		lines,
		[
			"┌─────┬────┐",
			"│ a   │ bb │",
			"╞═════╪════╡",
			"│ ccc │  d │",
			"└─────┴────┘",
		]
	);
}

#[test]
fn images() {
	let text = "a\n\n![cat](https://x.y/cat.png)\n\nb";
	assert_eq!(lines(text, 80), ["a", "", "[image: cat]", "", "b"]);
	let screen = screen_with(text, 80, &|_, element, _| {
		matches!(element.kind, ElementKind::Media { .. }).then_some((10, 3))
	});
	assert_eq!(screen.lines, ["a", "", "", "", "", "", "b"]);
	assert_eq!(screen.images.len(), 1);
	let image = &screen.images[0];
	assert_eq!(
		(image.line, image.col, image.width, image.height),
		(2, 0, 10, 3)
	);
	// Wider than the lines: scaled down.
	let screen = screen_with(text, 5, &|_, _, _| Some((10, 3)));
	let image = &screen.images[0];
	assert_eq!((image.width, image.height), (5, 2));
}

#[test]
fn blocks_follow_the_source() {
	let screen = screen("# A\n\npara\n\n * item", 80);
	let offsets: Vec<(usize, usize)> = (screen.blocks.iter())
		.map(|block| (block.line, block.offset))
		.collect();
	assert!(offsets.contains(&(0, 0)), "{offsets:?}");
	assert!(offsets.contains(&(3, 5)), "{offsets:?}");
	assert!(offsets.iter().any(|&(line, _)| line == 5), "{offsets:?}");
}

#[test]
fn footnotes() {
	let lines = lines("a[^n]\n\n[^n]: note", 80);
	assert_eq!(lines[0], "a¹");
	assert!(lines.contains(&"1. note".to_string()), "{lines:?}");
}

#[test]
fn numbers() {
	assert_eq!(alphabetic(1), "a");
	assert_eq!(alphabetic(27), "aa");
	assert_eq!(roman(1994), "MCMXCIV");
	assert_eq!(superscript(12), "¹²");
}

#[test]
fn sidebars_are_left_out() {
	assert_eq!(
		lines(":layout sidebar\n * [A](#a)\n:end\n\ntext", 80),
		["text"]
	);
}

#[test]
fn inline_math_in_its_line() {
	let text = "Euler: $e^{i\\pi} + 1 = 0$ and $x$, wrapped.";
	assert_eq!(
		lines(text, 80),
		["Euler: e^{i\\pi} + 1 = 0 and x, wrapped."]
	);
	let screen = screen_with(text, 20, &|_, element, _| {
		matches!(element.kind, ElementKind::Rendered { block: false, .. }).then_some((6, 1))
	});
	// Blanks keep each formula's place; the second goes to the next line with its word.
	assert_eq!(screen.lines, ["Euler:        and", "      , wrapped."]);
	let places: Vec<_> = (screen.images.iter())
		.map(|image| (image.line, image.col, image.width, image.height))
		.collect();
	assert_eq!(places, [(0, 7, 6, 1), (1, 0, 6, 1)]);

	// Wider than a line: its source.
	let screen = screen_with("$x$", 10, &|_, _, _| Some((20, 1)));
	assert_eq!(screen.lines, ["x"]);
	assert!(screen.images.is_empty());
}

#[test]
fn regions_of_elements_with_data() {
	use nml_document::Attributes;
	use nml_document::DocumentBuilder;
	use nml_document::ListKind;
	use nml_document::Style as TextStyle;
	use nml_source::Token;

	let source = Arc::new(Source::new(
		Url::parse("file:///view").unwrap(),
		String::new(),
		0,
	));
	let token = Token::new(source.clone(), 0..0);
	let with = |name: &str, value: &str| Attributes {
		data: vec![(name.into(), value.into())],
		..Attributes::default()
	};
	let mut builder = DocumentBuilder::new(source);
	let text = |builder: &mut DocumentBuilder, text: &str| {
		builder.leaf(ElementKind::Text(text.into()), token.clone());
	};
	builder.open(
		ElementKind::List(ListKind::Bullet { style: None }),
		token.clone(),
	);
	builder.open_with(
		ElementKind::ListItem {
			checkbox: None,
			value: None,
		},
		token.clone(),
		with("uid", "1"),
	);
	builder.open(ElementKind::Paragraph, token.clone());
	text(&mut builder, "First message");
	builder.close();
	builder.close();
	builder.open(
		ElementKind::ListItem {
			checkbox: None,
			value: None,
		},
		token.clone(),
	);
	builder.open(ElementKind::Paragraph, token.clone());
	text(&mut builder, "No data, but ");
	builder.open_with(
		ElementKind::Style(TextStyle::Bold),
		token.clone(),
		with("uid", "3"),
	);
	text(&mut builder, "this");
	builder.close();
	text(&mut builder, " has");
	builder.close();
	builder.close();
	builder.close();
	let document = builder.finish();
	let screen = layout(
		&document,
		&HashMap::new(),
		&Options {
			width: 40,
			image: &|_, _, _| None,
		},
	);

	let found: Vec<(String, String)> = (screen.regions.iter())
		.map(|region| {
			let (name, value) = &document.get(region.element).attributes.data[0];
			let text = &screen.lines[region.line][region.start..region.end];
			(format!("{name}={value}"), text.to_string())
		})
		.collect();
	assert_eq!(
		found,
		[
			("uid=1".to_string(), "• First message".to_string()),
			("uid=3".to_string(), "this".to_string()),
		],
		"{:#?}",
		screen.lines
	);
	let item = screen.regions[0];
	assert!(item.contains(item.line, 0));
	assert!(!item.contains(item.line + 1, 0));
}

#[test]
fn no_break_spaces_are_kept() {
	// Columns made with no-break spaces stay aligned; other blanks are one space.
	assert_eq!(
		lines("a\u{A0}\u{A0}\u{A0}b   c\u{202F}d", 40),
		["a\u{A0}\u{A0}\u{A0}b c\u{202F}d"]
	);
	// Nor is a line broken at one.
	assert_eq!(lines("xxxx\u{A0}yyyy zzzz", 9), ["xxxx\u{A0}yyyy", "zzzz"]);
}
