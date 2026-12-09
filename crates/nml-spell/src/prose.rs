//! The prose of a document: the text a checker reads, mapped back to the source.

use std::ops::Range;
use std::sync::Arc;

use nml_document::Document;
use nml_document::ElementId;
use nml_document::ElementKind;
use nml_source::Token;

/// A run of prose: the text of a paragraph, a heading, a caption or a table cell. Its
/// opaque parts, such as inline code or math, stand in the sentence but are not checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Segment {
	text: String,
	pieces: Vec<Piece>,
	opaque: Vec<Range<usize>>,
}

/// A part of a segment's text, and where it is written.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Piece {
	text: Range<usize>,
	token: Token,
	/// The offsets in the piece's text before which the source has an escaping `\`, if the
	/// text is written as is. Without them, only the piece's ends map to the source.
	escapes: Option<Vec<usize>>,
}

impl Segment {
	/// The text to check.
	pub fn text(&self) -> &str {
		&self.text
	}

	/// The ranges of the text that are not prose: code, math, URLs. A checker reads them as
	/// a word, and reports nothing in them.
	pub fn opaque(&self) -> &[Range<usize>] {
		&self.opaque
	}

	/// Whether `range` of the text touches an opaque range.
	pub fn touches_opaque(&self, range: &Range<usize>) -> bool {
		self.opaque
			.iter()
			.any(|opaque| opaque.start < range.end.max(range.start + 1) && range.start < opaque.end)
	}

	/// Where `range` of the text is written. A range across sources is cut at the end of the
	/// first one.
	pub fn locate(&self, range: Range<usize>) -> Option<Token> {
		let first = self.piece_at(range.start)?;
		let last = match range.end > range.start {
			true => self.piece_at(range.end - 1)?,
			false => first,
		};
		let start = first.source_start(range.start);
		let end = match Arc::ptr_eq(first.token.source(), last.token.source()) {
			true => last.source_end(range.end.max(range.start)),
			false => first.token.end(),
		};
		Some(Token::new(
			first.token.source().clone(),
			start..end.max(start),
		))
	}

	/// Whether `range` of the text is written as is, in one place: a replacement of the
	/// text there is one of the source.
	pub fn is_verbatim(&self, range: Range<usize>) -> bool {
		self.locate(range.clone())
			.is_some_and(|token| token.content() == &self.text[range])
	}

	fn piece_at(&self, offset: usize) -> Option<&Piece> {
		let index = self
			.pieces
			.partition_point(|piece| piece.text.end <= offset);
		self.pieces.get(index).or(self.pieces.last())
	}

	/// Whether the segment has prose outside its opaque ranges.
	fn has_prose(&self) -> bool {
		let mut last = 0;
		let mut gaps = self.opaque.iter().map(|range| {
			let gap = &self.text[last..range.start];
			last = range.end;
			gap
		});
		let prose = |text: &str| text.chars().any(char::is_alphabetic);
		gaps.any(prose) || prose(&self.text[last..])
	}
}

impl Piece {
	fn source_start(&self, offset: usize) -> usize {
		let relative = offset.saturating_sub(self.text.start).min(self.text.len());
		match &self.escapes {
			Some(escapes) => {
				self.token.start() + relative + escapes.iter().filter(|&&e| e < relative).count()
			}
			None => self.token.start(),
		}
	}

	fn source_end(&self, offset: usize) -> usize {
		let relative = offset.saturating_sub(self.text.start).min(self.text.len());
		match &self.escapes {
			Some(escapes) => {
				self.token.start() + relative + escapes.iter().filter(|&&e| e < relative).count()
			}
			None => self.token.end(),
		}
	}
}

/// The prose of a document, in order.
pub fn segments(document: &Document) -> Vec<Segment> {
	let mut walker = Walker {
		document,
		current: Segment::default(),
		segments: Vec::new(),
	};
	walker.block(document.root());
	walker.segments
}

struct Walker<'d> {
	document: &'d Document,
	current: Segment,
	segments: Vec<Segment>,
}

impl Walker<'_> {
	/// A block ends the prose before it, and its own ends where it does.
	fn block(&mut self, id: ElementId) {
		self.flush();
		self.children(id);
		self.flush();
	}

	fn children(&mut self, id: ElementId) {
		let children: Vec<_> = self.document.children(id).map(|(id, _)| id).collect();
		for child in children {
			self.element(child);
		}
	}

	fn element(&mut self, id: ElementId) {
		let element = self.document.get(id);
		let token = element.token.clone();
		match &element.kind {
			ElementKind::Text(text) => match escapes(text, token.content()) {
				Some(escapes) => self.push(text, token, Some(escapes), false),
				// Text that is not written there, such as Lua's.
				None => self.push(text, token, None, true),
			},
			ElementKind::LineBreak => self.push("\n", token, None, false),
			ElementKind::Style(_) => self.children(id),
			ElementKind::Link { url } => match self.document.text(id) == *url {
				// It shows its URL.
				true => self.push(url, token, None, true),
				false => self.children(id),
			},
			ElementKind::Code { code, .. } => self.push(code, token, None, true),
			ElementKind::Rendered { block: false, .. }
			| ElementKind::Raw { block: false, .. }
			| ElementKind::Slot(_)
			| ElementKind::Reference { .. }
			| ElementKind::Media { .. } => {
				let text = token.content().replace(['\n', '\r'], " ");
				self.push(&text, token, None, true);
			}
			// Marks that are not words of the sentence.
			ElementKind::FootnoteRef { .. }
			| ElementKind::Anchor
			| ElementKind::TaskState { .. }
			| ElementKind::Progress { .. }
			| ElementKind::Timestamp { .. } => {}
			ElementKind::CodeBlock { .. }
			| ElementKind::Rendered { .. }
			| ElementKind::Raw { .. } => self.flush(),
			_ => self.block(id),
		}
	}

	fn push(&mut self, text: &str, token: Token, escapes: Option<Vec<usize>>, opaque: bool) {
		if text.is_empty() {
			return;
		}
		let start = self.current.text.len();
		self.current.text.push_str(text);
		let range = start..self.current.text.len();
		if opaque {
			self.current.opaque.push(range.clone());
		}
		self.current.pieces.push(Piece {
			text: range,
			token,
			escapes,
		});
	}

	fn flush(&mut self) {
		let segment = std::mem::take(&mut self.current);
		if segment.has_prose() {
			self.segments.push(segment.trim());
		}
	}
}

impl Segment {
	/// The segment without the white space at its ends, such as the padding of a table cell.
	fn trim(self) -> Self {
		let start = self.text.len() - self.text.trim_start().len();
		let end = self.text.trim_end().len().max(start);
		let clamp = |range: &Range<usize>| range.start.max(start)..range.end.min(end);
		let shift = |range: Range<usize>| range.start - start..range.end - start;
		let mut pieces = Vec::new();
		for piece in &self.pieces {
			let text = clamp(&piece.text);
			if text.is_empty() {
				continue;
			}
			let token = match &piece.escapes {
				Some(_) => {
					let range = piece.source_start(text.start)..piece.source_end(text.end);
					Token::new(piece.token.source().clone(), range)
				}
				None => piece.token.clone(),
			};
			// White space has no escapes: those that are left move with the start.
			let cut = text.start - piece.text.start;
			let escapes = (piece.escapes.as_ref()).map(|escapes| {
				escapes
					.iter()
					.filter(|&&e| e >= cut)
					.map(|e| e - cut)
					.collect()
			});
			pieces.push(Piece {
				text: shift(text),
				token,
				escapes,
			});
		}
		let opaque = (self.opaque.iter())
			.map(clamp)
			.filter(|range| !range.is_empty())
			.map(shift)
			.collect();
		Self {
			text: self.text[start..end].to_string(),
			pieces,
			opaque,
		}
	}
}

/// Where `text` is `source` with its escaping backslashes removed: the offsets in the text
/// before which the source has one. `None` if it is not.
fn escapes(text: &str, source: &str) -> Option<Vec<usize>> {
	let (text, source) = (text.as_bytes(), source.as_bytes());
	let mut escapes = Vec::new();
	let (mut i, mut j) = (0, 0);
	while j < source.len() {
		if source[j] == b'\\' && source.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
			escapes.push(i);
			j += 1;
		}
		if text.get(i) != Some(&source[j]) {
			return None;
		}
		i += 1;
		j += 1;
	}
	(i == text.len()).then_some(escapes)
}

#[cfg(test)]
pub(crate) mod tests {
	use std::sync::Arc;

	use nml_lang::MemoryResolver;
	use nml_source::Source;
	use nml_source::Url;

	use super::*;

	pub(crate) fn segments_of(text: &str) -> Vec<Segment> {
		let language = nml_lang::Language::builtin();
		let source = Source::new(Url::parse("file:///page.nml").unwrap(), text.into(), 0);
		let mut resolver = MemoryResolver::default();
		resolver.files.insert("page.nml".into(), text.into());
		let compiled =
			nml_lang::compile(&language, Arc::new(source), "page.nml", Arc::new(resolver));
		segments(&compiled.unit.document)
	}

	/// Each segment's text, with its opaque ranges in `{}`.
	fn show(text: &str) -> Vec<String> {
		segments_of(text)
			.iter()
			.map(|segment| {
				let mut shown = String::new();
				let mut last = 0;
				for range in segment.opaque() {
					shown.push_str(&segment.text[last..range.start]);
					shown.push_str(&format!("{{{}}}", &segment.text[range.clone()]));
					last = range.end;
				}
				shown.push_str(&segment.text[last..]);
				shown
			})
			.collect()
	}

	#[test]
	fn blocks_are_segments() {
		assert_eq!(
			show("# A title\n\nSome *bold* text\non two lines.\n\n * an item\n * another"),
			[
				"A title",
				"Some bold text\non two lines.",
				"an item",
				"another"
			]
		);
	}

	#[test]
	fn code_math_and_urls_are_opaque() {
		assert_eq!(
			show("Use `x + 1` with $a^2$, see [](https://a.b) and [the docs](https://c.d)."),
			["Use {x + 1} with {$a^2$}, see {https://a.b} and the docs."]
		);
		// Code blocks are not prose.
		assert_eq!(
			show("Before.\n\n```rust\nlet x;\n```\n\nAfter."),
			["Before.", "After."]
		);
	}

	#[test]
	fn offsets_map_to_the_source() {
		let source = "Some \\*escaped\\* *wrods* here.";
		let segments = segments_of(source);
		let segment = &segments[0];
		assert_eq!(segment.text(), "Some *escaped* wrods here.");
		let find = |word: &str| {
			let start = segment.text().find(word).unwrap();
			start..start + word.len()
		};
		let locate = |word: &str| segment.locate(find(word)).unwrap().range();
		assert_eq!(&source[locate("wrods")], "wrods");
		assert_eq!(&source[locate("escaped")], "escaped");
		assert_eq!(&source[locate("here")], "here");
		assert_eq!(&source[locate("*escaped*")], "\\*escaped\\*");
		assert!(segment.is_verbatim(find("wrods")));
		assert!(!segment.is_verbatim(find("*escaped*")));
		// Across markup, a range is not verbatim.
		assert!(!segment.is_verbatim(find("escaped* wrods")));
	}

	#[test]
	fn ends_are_trimmed() {
		let source = "| a  | \\*b  c\\* |\n|----|----|\n|  d |    |";
		let segments = segments_of(source);
		let texts: Vec<_> = segments.iter().map(Segment::text).collect();
		assert_eq!(texts, ["a", "*b  c*", "d"]);
		let locate = |segment: &Segment, range| &source[segment.locate(range).unwrap().range()];
		assert_eq!(locate(&segments[1], 0..6), "\\*b  c\\*");
		assert_eq!(locate(&segments[1], 1..2), "b");
		assert_eq!(locate(&segments[2], 0..1), "d");
	}

	#[test]
	fn escapes_are_found() {
		assert_eq!(escapes("a*b", "a\\*b"), Some(vec![1]));
		assert_eq!(escapes("a\\b", "a\\\\b"), Some(vec![1]));
		assert_eq!(escapes("a \\ b", "a \\ b"), Some(vec![]));
		assert_eq!(escapes("ab", "a b"), None);
	}
}
