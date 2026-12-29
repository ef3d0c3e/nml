//! Styled text, and its wrapping into lines.

use std::rc::Rc;

use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

/// How text looks: its highlight groups, innermost last, and the link it is part of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Style {
	pub groups: Vec<&'static str>,
	pub link: Option<Rc<str>>,
	/// The image drawn over the text, one row high: inline math.
	pub image: Option<nml_document::ElementId>,
	/// The innermost element with data the text is part of.
	pub data: Option<nml_document::ElementId>,
	/// The reference the text is the link of: where it is written, for editors to follow it.
	pub reference: Option<nml_document::ElementId>,
}

impl Style {
	pub fn with(&self, group: &'static str) -> Style {
		let mut style = self.clone();
		style.groups.push(group);
		style
	}

	pub fn with_image(&self, image: nml_document::ElementId) -> Style {
		let mut style = self.clone();
		style.image = Some(image);
		style
	}

	pub fn with_data(&self, element: nml_document::ElementId) -> Style {
		let mut style = self.clone();
		style.data = Some(element);
		style
	}

	pub fn with_link(&self, link: Option<Rc<str>>) -> Style {
		let mut style = self.clone();
		if link.is_some() {
			style.link = link;
		}
		style
	}
}

/// Text in one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
	pub text: String,
	pub style: Style,
}

impl Segment {
	pub fn new(text: impl Into<String>, style: Style) -> Self {
		Self {
			text: text.into(),
			style,
		}
	}

	pub fn plain(text: impl Into<String>) -> Self {
		Self::new(text, Style::default())
	}
}

/// A line of styled text.
pub(crate) type Line = Vec<Segment>;

/// The display width of a line.
pub(crate) fn line_width(line: &[Segment]) -> usize {
	line.iter().map(|segment| segment.text.width()).sum()
}

/// Inline content: text, where blanks are spaces between words, and forced line breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Inline {
	Text(Segment),
	/// Verbatim text, whose blanks are kept: inline code.
	Verbatim(Segment),
	Break,
}

/// A word: the segments between two blanks.
type Word = Vec<Segment>;

/// The spaces lines do not break at, and that are kept as they are: no-break space, narrow
/// no-break space, figure space.
const NO_BREAK: [char; 3] = ['\u{A0}', '\u{202F}', '\u{2007}'];

/// The lines of `inline` wrapped at `width` columns. Blanks between words become one space,
/// but no-break spaces, which are kept, and not broken at (columns of an app's view);
/// words longer than a line are cut. Empty content is no line.
pub(crate) fn wrap(inline: &[Inline], width: usize) -> Vec<Line> {
	let mut wrapper = Wrapper {
		width: width.max(1),
		lines: Vec::new(),
		line: Vec::new(),
		used: 0,
	};
	// The word being read, and whether a blank came before it.
	let mut word: Word = Vec::new();
	let mut blank = false;
	for item in inline {
		match item {
			Inline::Text(segment) => {
				// No-break spaces are part of their word: kept, and not broken at.
				let breaks = |c: char| c.is_whitespace() && !NO_BREAK.contains(&c);
				for (i, piece) in segment.text.split(breaks).enumerate() {
					if i > 0 {
						wrapper.place(&mut word, blank);
						blank = true;
					}
					if !piece.is_empty() {
						push(&mut word, Segment::new(piece, segment.style.clone()));
					}
				}
			}
			Inline::Verbatim(segment) => push(&mut word, segment.clone()),
			Inline::Break => {
				wrapper.place(&mut word, blank);
				wrapper.break_line();
				blank = false;
			}
		}
		// A blank only separates words: one at the start of a line is dropped.
		if word.is_empty() && wrapper.line.is_empty() {
			blank = false;
		}
	}
	wrapper.place(&mut word, blank);
	if !wrapper.line.is_empty() {
		wrapper.break_line();
	}
	wrapper.lines
}

struct Wrapper {
	width: usize,
	lines: Vec<Line>,
	/// The line being filled, and its width.
	line: Line,
	used: usize,
}

impl Wrapper {
	fn break_line(&mut self) {
		self.lines.push(std::mem::take(&mut self.line));
		self.used = 0;
	}

	/// Places a word, after a space if `blank`, on this line or the next.
	fn place(&mut self, word: &mut Word, blank: bool) {
		if word.is_empty() {
			return;
		}
		let word_width = line_width(word);
		let space = usize::from(blank && !self.line.is_empty());
		if !self.line.is_empty() && self.used + space + word_width > self.width {
			self.break_line();
		} else if space == 1 {
			// The space takes the style the words share, so that a link stays whole.
			let style = shared(
				self.line.last().map(|s| &s.style),
				word.first().map(|s| &s.style),
			);
			push(&mut self.line, Segment::new(" ", style));
			self.used += 1;
		}
		for segment in word.drain(..) {
			if self.used + segment.text.width() <= self.width {
				self.used += segment.text.width();
				push(&mut self.line, segment);
				continue;
			}
			// Longer than what is left: cut it.
			let mut part = String::new();
			for c in segment.text.chars() {
				let w = c.width().unwrap_or(0);
				if self.used + w > self.width && self.used > 0 {
					if !part.is_empty() {
						let cut = Segment::new(std::mem::take(&mut part), segment.style.clone());
						push(&mut self.line, cut);
					}
					self.break_line();
				}
				part.push(c);
				self.used += w;
			}
			if !part.is_empty() {
				push(&mut self.line, Segment::new(part, segment.style.clone()));
			}
		}
	}
}

/// Appends a segment, merged with the last one if they look the same.
fn push(line: &mut Line, segment: Segment) {
	match line.last_mut() {
		Some(last) if last.style == segment.style => last.text.push_str(&segment.text),
		_ => line.push(segment),
	}
}

/// The style of the space between two segments: what they have in common.
fn shared(before: Option<&Style>, after: Option<&Style>) -> Style {
	let (Some(before), Some(after)) = (before, after) else {
		return Style::default();
	};
	let groups = before
		.groups
		.iter()
		.zip(&after.groups)
		.take_while(|(a, b)| a == b)
		.map(|(a, _)| *a)
		.collect();
	Style {
		groups,
		link: (before.link == after.link)
			.then(|| before.link.clone())
			.flatten(),
		// A blank is not part of an image.
		image: None,
		data: (before.data == after.data).then_some(before.data).flatten(),
		reference: (before.reference == after.reference)
			.then_some(before.reference)
			.flatten(),
	}
}

/// Pads a line to `width` columns, aligned left, centered or right.
pub(crate) fn align(mut line: Line, width: usize, alignment: Alignment) -> Line {
	let free = width.saturating_sub(line_width(&line));
	let (left, right) = match alignment {
		Alignment::Left => (0, free),
		Alignment::Center => (free / 2, free - free / 2),
		Alignment::Right => (free, 0),
	};
	if left > 0 {
		line.insert(0, Segment::plain(" ".repeat(left)));
	}
	if right > 0 {
		line.push(Segment::plain(" ".repeat(right)));
	}
	line
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alignment {
	Left,
	Center,
	Right,
}

#[cfg(test)]
mod tests {
	use super::*;

	fn text(text: &str) -> Inline {
		Inline::Text(Segment::plain(text))
	}

	fn plain(lines: &[Line]) -> Vec<String> {
		lines
			.iter()
			.map(|line| line.iter().map(|s| s.text.as_str()).collect())
			.collect()
	}

	#[test]
	fn wraps_words() {
		let lines = wrap(&[text("one two  three\nfour five")], 9);
		assert_eq!(plain(&lines), ["one two", "three", "four five"]);
	}

	#[test]
	fn styles_inside_words() {
		let bold = Style::default().with("Bold");
		let lines = wrap(
			&[
				text("a "),
				Inline::Text(Segment::new("b", bold.clone())),
				text(". c"),
			],
			80,
		);
		assert_eq!(plain(&lines), ["a b. c"]);
		assert_eq!(lines[0][1], Segment::new("b", bold));
	}

	#[test]
	fn cuts_long_words() {
		assert_eq!(
			plain(&wrap(&[text("abcdefgh ij")], 3)),
			["abc", "def", "gh", "ij"]
		);
	}

	#[test]
	fn breaks() {
		let lines = wrap(&[text("a"), Inline::Break, text(" b")], 80);
		assert_eq!(plain(&lines), ["a", "b"]);
		assert!(wrap(&[text("  ")], 80).is_empty());
	}

	#[test]
	fn wide_characters() {
		assert_eq!(plain(&wrap(&[text("日本 語")], 4)), ["日本", "語"]);
	}

	#[test]
	fn links_keep_their_spaces() {
		let link = Style::default().with_link(Some("u".into())).with("Link");
		let lines = wrap(&[Inline::Text(Segment::new("a b", link.clone()))], 80);
		assert_eq!(lines[0], [Segment::new("a b", link)]);
	}

	#[test]
	fn alignment() {
		let line = align(vec![Segment::plain("ab")], 5, Alignment::Center);
		assert_eq!(plain(&[line]), [" ab  "]);
	}
}
