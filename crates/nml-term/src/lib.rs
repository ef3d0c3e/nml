//! The terminal backend: lays a document out as lines of styled text at a width, for an
//! editor to show (nml-nvim's preview). Images (media, math, graphs, …) get rows of their
//! own, which the editor draws them over; code blocks say where their code is, for the
//! editor to highlight. The sidebars of the page, beside its content in HTML, are left out.

mod markup;
mod text;

use std::collections::HashMap;
use std::rc::Rc;

use nml_document::Alignment as ColumnAlignment;
use nml_document::BulletStyle;
use nml_document::CalloutKind;
use nml_document::Checkbox;
use nml_document::Document;
use nml_document::Element;
use nml_document::ElementId;
use nml_document::ElementKind;
use nml_document::LayoutKind;
use nml_document::ListKind;
use nml_document::MediaKind;
use nml_document::NumberStyle;
use nml_document::OutputContext;
use nml_document::Slot;
use nml_document::SlotId;
use nml_document::Style as TextStyle;
use nml_html::Resolved;
use unicode_width::UnicodeWidthStr;

use crate::text::Alignment;
use crate::text::Inline;
use crate::text::Line;
use crate::text::Segment;
use crate::text::Style;
use crate::text::align;
use crate::text::line_width;
use crate::text::wrap;

/// The size, in cells (columns, rows), an image element is drawn at, if it can be, given the
/// columns available where it is.
pub type ImageSize<'a> = &'a dyn Fn(ElementId, &Element, usize) -> Option<(usize, usize)>;

/// How a document is laid out.
pub struct Options<'a> {
	/// The width of the lines, in columns.
	pub width: usize,
	/// The size, in cells (columns, rows), an image element is drawn at, if it can be:
	/// images, and rendered blocks (displayed math, graphs, …). Without one, the element shows
	/// its text. Inline math is drawn in its line, one row high: its size is the columns it
	/// takes at that height, and its rows are not used. A size wider than the columns
	/// available is scaled down to them.
	pub image: ImageSize<'a>,
}

impl std::fmt::Debug for Options<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Options")
			.field("width", &self.width)
			.finish_non_exhaustive()
	}
}

/// A document laid out. Lines and columns count from 0; columns are byte offsets in their
/// line, except for images, whose column is a display column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Screen {
	pub lines: Vec<String>,
	pub highlights: Vec<Highlight>,
	pub images: Vec<Image>,
	/// Where the blocks of the page's own source start, in the order of the document.
	pub blocks: Vec<Block>,
	pub links: Vec<Link>,
	pub code: Vec<Code>,
	/// Where the elements with data are, innermost first where they nest.
	pub regions: Vec<Region>,
	/// The fields of forms, in order.
	pub fields: Vec<Field>,
}

/// A field of a form: its value is shown as it is, from `line` and `start` to `end_line` and
/// `end` (a byte column of that line, excluded), for the editor to edit it there. A
/// multiline field's lines start at the start of a line, after its label's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
	pub form: String,
	pub name: String,
	pub multiline: bool,
	pub line: usize,
	pub start: usize,
	pub end_line: usize,
	pub end: usize,
}

/// Where an element with data (`Attributes::data`) is shown: from `line` and `start` to
/// `end_line` and `end`, a byte column of that line. A block takes whole lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
	pub element: ElementId,
	pub line: usize,
	pub start: usize,
	pub end_line: usize,
	pub end: usize,
}

impl Region {
	/// Whether the position is in the region.
	pub fn contains(&self, line: usize, column: usize) -> bool {
		(line, column) >= (self.line, self.start) && (line, column) < (self.end_line, self.end)
	}
}

/// Text in a highlight group: `Heading1`, `Bold`, `Link`, `CalloutNote`, …
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Highlight {
	pub line: usize,
	pub start: usize,
	pub end: usize,
	pub group: &'static str,
}

/// An image drawn over blank rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
	pub element: ElementId,
	/// Its first row.
	pub line: usize,
	/// Its first display column.
	pub col: usize,
	/// In cells.
	pub width: usize,
	pub height: usize,
}

/// Where a block that starts at `offset` in the page's source is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
	pub line: usize,
	pub offset: usize,
}

/// Text that links to `target`: a URL, relative to the page or absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
	pub line: usize,
	pub start: usize,
	pub end: usize,
	pub target: String,
	/// The reference that makes it, if a reference does: where it is written.
	pub reference: Option<ElementId>,
}

/// The code of a code block: its lines are consecutive, from `line`, each starting at its
/// column of `columns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
	pub language: Option<String>,
	pub line: usize,
	pub columns: Vec<usize>,
}

/// Lays a document out. `slots` are the values of its slots, as the preview resolves them.
pub fn layout(
	document: &Document,
	slots: &HashMap<SlotId, Resolved>,
	options: &Options<'_>,
) -> Screen {
	let mut writer = Writer {
		document,
		slots,
		options,
		screen: Screen::default(),
		prefixes: Vec::new(),
		gap: false,
		sections: Vec::new(),
	};
	writer.block(document.root());
	writer.screen
}

const HEADINGS: [&str; 6] = [
	"Heading1", "Heading2", "Heading3", "Heading4", "Heading5", "Heading6",
];

/// What starts the lines of a container: a list item's bullet, a quote's bar.
struct Prefix {
	/// On its first line.
	first: Line,
	/// On the others; as wide as `first`.
	rest: Line,
	/// Whether no line was written in it yet.
	fresh: bool,
}

/// Content of a paragraph: inline content, or what interrupts it.
enum Item {
	Inline(Inline),
	/// An image, on rows of its own.
	Image(ElementId),
	/// A block inside inline content, such as the output of a script.
	Block(ElementId),
}

struct Writer<'a> {
	document: &'a Document,
	slots: &'a HashMap<SlotId, Resolved>,
	options: &'a Options<'a>,
	screen: Screen,
	prefixes: Vec<Prefix>,
	/// Whether the next block is separated from the one before by a blank line.
	gap: bool,
	/// The numbers of the enclosing sections, outermost first.
	sections: Vec<u32>,
}

impl Writer<'_> {
	/// The columns left after the prefixes.
	fn available(&self) -> usize {
		let used: usize = self.prefixes.iter().map(|p| line_width(&p.rest)).sum();
		self.options.width.saturating_sub(used).max(1)
	}

	/// Writes a line after the prefixes. Returns the byte column the line's content starts at.
	fn emit(&mut self, line: Line) -> usize {
		let mut full: Line = Vec::new();
		for prefix in &mut self.prefixes {
			if prefix.fresh {
				prefix.fresh = false;
				full.extend(prefix.first.iter().cloned());
			} else {
				full.extend(prefix.rest.iter().cloned());
			}
		}
		let content = full.iter().map(|s| s.text.len()).sum();
		full.extend(line);
		self.write(full);
		content
	}

	/// Writes a blank line, with the prefixes' bars.
	fn blank(&mut self) {
		let line = self.screen.lines.len();
		self.emit(Vec::new());
		let text = &mut self.screen.lines[line];
		let trimmed = text.trim_end().len();
		text.truncate(trimmed);
		for highlight in &mut self.screen.highlights {
			if highlight.line == line {
				highlight.end = highlight.end.min(trimmed);
			}
		}
		self.screen
			.highlights
			.retain(|h| h.line != line || h.start < h.end);
	}

	/// Writes a line as is.
	fn write(&mut self, line: Line) {
		let number = self.screen.lines.len();
		let mut text = String::new();
		// The highlight each group of the line is in, to extend it.
		let mut open: HashMap<&'static str, usize> = HashMap::new();
		let mut link: Option<(usize, Rc<str>)> = None;
		let mut data: Option<(usize, ElementId)> = None;
		for segment in line {
			let start = text.len();
			text.push_str(&segment.text);
			let end = text.len();
			if start == end {
				continue;
			}
			if let Some(element) = segment.style.image {
				self.screen.images.push(Image {
					element,
					line: number,
					col: text[..start].width(),
					width: segment.text.width(),
					height: 1,
				});
			}
			for &group in &segment.style.groups {
				match open.get(group) {
					Some(&index) if self.screen.highlights[index].end == start => {
						self.screen.highlights[index].end = end;
					}
					_ => {
						open.insert(group, self.screen.highlights.len());
						self.screen.highlights.push(Highlight {
							line: number,
							start,
							end,
							group,
						});
					}
				}
			}
			match (segment.style.data, &mut data) {
				(Some(element), Some((index, open))) if element == *open => {
					self.screen.regions[*index].end = end;
				}
				(Some(element), _) => {
					data = Some((self.screen.regions.len(), element));
					self.screen.regions.push(Region {
						element,
						line: number,
						start,
						end_line: number,
						end,
					});
				}
				(None, _) => data = None,
			}
			match (&segment.style.link, &link) {
				(Some(target), Some((index, open))) if target == open => {
					self.screen.links[*index].end = end;
				}
				(Some(target), _) => {
					link = Some((self.screen.links.len(), target.clone()));
					self.screen.links.push(Link {
						line: number,
						start,
						end,
						target: target.to_string(),
						reference: segment.style.reference,
					});
				}
				(None, _) => link = None,
			}
		}
		self.screen.lines.push(text);
	}

	fn push_prefix(&mut self, first: Line, rest: Line) {
		self.prefixes.push(Prefix {
			first,
			rest,
			fresh: true,
		});
		self.gap = false;
	}

	/// Ends a container: one with no line yet gets one, for its bullet.
	fn pop_prefix(&mut self) {
		if self.prefixes.last().is_some_and(|p| p.fresh) {
			self.emit(Vec::new());
		}
		self.prefixes.pop();
	}

	/// Writes inline content, wrapped.
	fn text(&mut self, inline: &[Inline]) {
		for line in wrap(inline, self.available()) {
			self.emit(line);
		}
	}

	/// Writes inline content and what interrupts it.
	fn flow(&mut self, items: Vec<Item>) {
		let mut inline = Vec::new();
		for item in items {
			match item {
				Item::Inline(item) => inline.push(item),
				Item::Image(id) => {
					self.text(&std::mem::take(&mut inline));
					self.image(id);
				}
				Item::Block(id) => {
					self.text(&std::mem::take(&mut inline));
					self.block(id);
					self.gap = false;
				}
			}
		}
		self.text(&inline);
	}

	fn block(&mut self, id: ElementId) {
		let start = self.screen.lines.len();
		self.block_content(id);
		self.region(id, start);
	}

	/// Records where an element with data was laid out: the lines from `start`.
	fn region(&mut self, id: ElementId, start: usize) {
		let end = self.screen.lines.len();
		if self.document.get(id).attributes.data.is_empty() || end == start {
			return;
		}
		// Up to the end of its last line, blank lines it ends with left out.
		let mut last = end - 1;
		while last > start && self.screen.lines[last].trim().is_empty() {
			last -= 1;
		}
		self.screen.regions.push(Region {
			element: id,
			line: start,
			start: 0,
			end_line: last,
			end: self.screen.lines[last].len().max(1),
		});
	}

	fn block_content(&mut self, id: ElementId) {
		let document = self.document;
		let element = document.get(id);
		// A list in a list item follows the item's text.
		let nested_list = matches!(element.kind, ElementKind::List(_))
			&& (element.parent()).is_some_and(|parent| {
				matches!(document.get(parent).kind, ElementKind::ListItem { .. })
			});
		if self.gap && !nested_list && element.kind != ElementKind::Document {
			self.blank();
		}
		self.gap = false;
		let token = element.token.root();
		if token.source().location() == document.source().location()
			&& element.kind != ElementKind::Document
		{
			self.screen.blocks.push(Block {
				line: self.screen.lines.len(),
				offset: token.start(),
			});
		}
		match &element.kind {
			// Without its sidebars: the page shell's, beside its content (a site's menu).
			ElementKind::Document => {
				for (child, element) in document.children(id) {
					if element.kind != ElementKind::Layout(LayoutKind::Sidebar) {
						self.block(child);
					}
				}
			}
			ElementKind::LayoutPart => self.blocks(id),
			ElementKind::Paragraph
				if document
					.children(id)
					.all(|(_, child)| child.kind.is_block()) =>
			{
				self.blocks(id);
			}
			ElementKind::Paragraph => {
				let items = self.inline(id, &Style::default());
				self.flow(items);
			}
			ElementKind::Heading { level } => self.heading(id, *level),
			ElementKind::CodeBlock {
				language,
				code,
				first_line,
				number,
				..
			} => self.code_block(id, language.as_deref(), code, *first_line, *number),
			ElementKind::Media { .. } => self.image(id),
			ElementKind::Rendered { block: true, .. } => self.image(id),
			ElementKind::Figure { number } => self.figure(id, *number),
			ElementKind::Caption => {
				let items = self.inline(id, &Style::default().with("Caption"));
				self.flow(items);
			}
			ElementKind::Quote { author, cite, .. } => {
				self.push_prefix(bar("│ ", "Quote"), bar("│ ", "Quote"));
				self.blocks(id);
				self.pop_prefix();
				let source = match (author, cite) {
					(Some(author), Some(cite)) => format!("— {author}, {cite}"),
					(Some(author), None) => format!("— {author}"),
					(None, Some(cite)) => format!("— {cite}"),
					(None, None) => String::new(),
				};
				if !source.is_empty() {
					let style = Style::default().with("QuoteSource");
					self.text(&[Inline::Text(Segment::new(source, style))]);
				}
			}
			ElementKind::Callout(kind) => self.callout(id, *kind),
			ElementKind::Layout(kind) => self.layout_block(id, *kind),
			ElementKind::Table {
				alignments,
				header_rows,
				number,
			} => self.table(id, alignments, *header_rows, *number),
			ElementKind::List(kind) => self.list(id, *kind),
			ElementKind::Footnotes => self.footnotes(id),
			ElementKind::Field {
				form,
				name,
				label,
				multiline,
				value,
			} => self.field(form, name, label.as_deref(), *multiline, value),
			ElementKind::Raw {
				content,
				block: true,
			} => {
				let inline = markup::inline(content, &Style::default());
				self.text(&inline);
			}
			_ => {
				let mut items = Vec::new();
				self.inline_element(id, &Style::default(), &mut items);
				self.flow(items);
			}
		}
		self.gap = true;
	}

	/// The children of a block, one after the other. Inline children between blocks, which
	/// scripts' elements can have (a list item of text), flow together as a paragraph.
	fn blocks(&mut self, id: ElementId) {
		let document = self.document;
		let mut inline: Vec<ElementId> = Vec::new();
		let flush = |writer: &mut Self, inline: &mut Vec<ElementId>| {
			if inline.is_empty() {
				return;
			}
			if writer.gap {
				writer.blank();
			}
			writer.gap = false;
			let mut items = Vec::new();
			for child in inline.drain(..) {
				writer.inline_element(child, &Style::default(), &mut items);
			}
			writer.flow(items);
			writer.gap = true;
		};
		for (child, element) in document.children(id) {
			if element.kind.is_block() {
				flush(self, &mut inline);
				self.block(child);
			} else {
				inline.push(child);
			}
		}
		flush(self, &mut inline);
	}

	/// The inline content of an element's children.
	fn inline(&self, id: ElementId, style: &Style) -> Vec<Item> {
		let mut items = Vec::new();
		for (child, _) in self.document.children(id) {
			self.inline_element(child, style, &mut items);
		}
		items
	}

	fn inline_element(&self, id: ElementId, style: &Style, out: &mut Vec<Item>) {
		let document = self.document;
		let text = |text: &str, style: Style| Item::Inline(Inline::Text(Segment::new(text, style)));
		let verbatim =
			|text: &str, style: Style| Item::Inline(Inline::Verbatim(Segment::new(text, style)));
		let children = |out: &mut Vec<Item>, style: &Style| {
			for (child, _) in document.children(id) {
				self.inline_element(child, style, out);
			}
		};
		let data_style;
		let style = if document.get(id).attributes.data.is_empty() {
			style
		} else {
			data_style = style.with_data(id);
			&data_style
		};
		match &document.get(id).kind {
			ElementKind::Text(content) => out.push(text(content, style.clone())),
			ElementKind::LineBreak => out.push(Item::Inline(Inline::Break)),
			ElementKind::Style(kind) => {
				let group = match kind {
					TextStyle::Bold => "Bold",
					TextStyle::Italic => "Italic",
					TextStyle::Underline => "Underline",
					TextStyle::Highlight => "Highlight",
					TextStyle::Strikethrough => "Strikethrough",
				};
				children(out, &style.with(group));
			}
			ElementKind::Slot(slot) => self.slot(*slot, style, out),
			ElementKind::Reference { href } => {
				let target = match self.slots.get(href) {
					Some(Resolved::Value(url)) => Some(Rc::from(url.as_str())),
					// Not written yet: no URL, but where it is written.
					_ => Some(Rc::from("")),
				};
				let mut style = style.with_link(target).with("Link");
				style.reference = Some(id);
				children(out, &style);
			}
			ElementKind::Code { code, .. } => {
				let code = code.replace(['\n', '\t'], " ");
				out.push(verbatim(&code, style.with("Code")));
			}
			ElementKind::Link { url } => {
				children(
					out,
					&style.with_link(Some(Rc::from(url.as_str()))).with("Link"),
				);
			}
			ElementKind::Media {
				kind: MediaKind::Image,
				..
			} => out.push(Item::Image(id)),
			ElementKind::Media { kind, url, alt, .. } => {
				let label = match alt.is_empty() {
					true => format!("▶ {}", kind.name()),
					false => format!("▶ {alt}"),
				};
				let style = style.with_link(Some(Rc::from(url.as_str()))).with("Media");
				out.push(verbatim(&label, style));
			}
			ElementKind::Rendered { block: true, .. } => out.push(Item::Image(id)),
			ElementKind::Rendered { source, .. } => {
				let element = document.get(id);
				match (self.options.image)(id, element, self.available()) {
					// Drawn over blanks that keep its place in the line.
					Some((columns, _)) if columns >= 1 && columns <= self.available() => {
						let style = style.with("Math").with_image(id);
						out.push(verbatim(&" ".repeat(columns), style));
					}
					_ => out.push(verbatim(&source.replace('\n', " "), style.with("Math"))),
				}
			}
			ElementKind::Raw {
				content,
				block: false,
			} => out.extend(markup::inline(content, style).into_iter().map(Item::Inline)),
			ElementKind::FootnoteRef { number, .. } => {
				out.push(verbatim(&superscript(*number), style.with("FootnoteRef")));
			}
			ElementKind::TaskState { keyword, done } => {
				let group = if *done { "TaskDone" } else { "TaskTodo" };
				out.push(verbatim(keyword, style.with(group)));
				out.push(text(" ", style.clone()));
			}
			ElementKind::Timestamp {
				kind,
				date,
				weekday,
				time,
			} => {
				let label = match kind {
					nml_document::TimestampKind::Date => "",
					nml_document::TimestampKind::Deadline => "Deadline ",
					nml_document::TimestampKind::Scheduled => "Scheduled ",
				};
				let time = time.as_deref().map(|t| format!(" {t}")).unwrap_or_default();
				let label = format!("{label}<{date} {weekday}{time}>");
				out.push(verbatim(&label, style.with("Timestamp")));
			}
			ElementKind::Progress { percent } => {
				let (done, total) = document.progress(id).unwrap_or((0, 0));
				let label = nml_document::progress_label(done, total, *percent);
				let group = if total > 0 && done == total {
					"ProgressDone"
				} else {
					"Progress"
				};
				out.push(verbatim(&label, style.with(group)));
			}
			kind if kind.is_block() => out.push(Item::Block(id)),
			_ => children(out, style),
		}
	}

	/// The value of a slot, as text.
	fn slot(&self, slot: SlotId, style: &Style, out: &mut Vec<Item>) {
		let markup = match self.document.slot(slot) {
			Slot::Link(link) => link.context == OutputContext::Markup,
			_ => true,
		};
		match self.slots.get(&slot) {
			Some(Resolved::Value(value)) if markup => {
				out.extend(markup::inline(value, style).into_iter().map(Item::Inline));
			}
			Some(Resolved::Value(value)) => {
				out.push(Item::Inline(Inline::Text(Segment::new(
					value,
					style.clone(),
				))));
			}
			Some(Resolved::Missing(_)) | None => {
				let segment = Segment::new("??", style.with("Unresolved"));
				out.push(Item::Inline(Inline::Verbatim(segment)));
			}
			// A page to write later: its name.
			Some(Resolved::Wanted { name, .. }) => {
				let segment = Segment::new(name, style.with("Unresolved"));
				out.push(Item::Inline(Inline::Text(segment)));
			}
		}
	}

	/// Inline content without images or blocks, for a table cell: images show their text,
	/// and blocks their content, on lines of their own.
	fn flat(&self, items: Vec<Item>, out: &mut Vec<Inline>) {
		for item in items {
			match item {
				Item::Inline(inline) => out.push(inline),
				Item::Image(id) => out.push(Inline::Verbatim(self.placeholder(id))),
				Item::Block(id) => {
					if !matches!(out.last(), None | Some(Inline::Break)) {
						out.push(Inline::Break);
					}
					let items = match &self.document.get(id).kind {
						ElementKind::Raw { content, .. } => {
							markup::inline(content, &Style::default())
								.into_iter()
								.map(Item::Inline)
								.collect()
						}
						ElementKind::Rendered { .. } => vec![Item::Image(id)],
						_ => self.inline(id, &Style::default()),
					};
					self.flat(items, out);
					out.push(Inline::Break);
				}
			}
		}
	}

	/// What an image shows when it is not drawn.
	fn placeholder(&self, id: ElementId) -> Segment {
		let style = Style::default().with("Placeholder");
		match &self.document.get(id).kind {
			ElementKind::Media { alt, url, .. } => {
				let label = match alt.is_empty() {
					true => "[image]".to_string(),
					false => format!("[image: {alt}]"),
				};
				Segment::new(label, style.with_link(Some(Rc::from(url.as_str()))))
			}
			ElementKind::Rendered { source, .. } => {
				Segment::new(source.replace('\n', " "), style.with("Math"))
			}
			_ => Segment::new("[image]", style),
		}
	}

	/// An image on rows of its own, or its text.
	fn image(&mut self, id: ElementId) {
		let element = self.document.get(id);
		let available = self.available();
		let Some((width, height)) = (self.options.image)(id, element, available) else {
			match &element.kind {
				// Displayed math, a graph: its source, line by line.
				ElementKind::Rendered { source, .. } => {
					let style = Style::default().with("Math");
					for line in source.trim_matches('\n').lines() {
						self.emit(vec![Segment::new(line, style.clone())]);
					}
				}
				_ => {
					let placeholder = self.placeholder(id);
					self.text(&[Inline::Verbatim(placeholder)]);
				}
			}
			return;
		};
		let (width, height) = match width > available {
			true => (
				available,
				(height * available).div_ceil(width.max(1)).max(1),
			),
			false => (width.max(1), height.max(1)),
		};
		let col = self.prefixes.iter().map(|p| line_width(&p.rest)).sum();
		let line = self.screen.lines.len();
		for _ in 0..height {
			self.emit(Vec::new());
		}
		self.screen.images.push(Image {
			element: id,
			line,
			col,
			width,
			height,
		});
	}

	/// The number of the next section at `level`, `1.2.`, as the HTML backend numbers them.
	fn section_number(&mut self, level: usize) -> String {
		if self.sections.len() >= level {
			self.sections.truncate(level);
			*self.sections.last_mut().unwrap() += 1;
		} else {
			self.sections.resize(level, 1);
		}
		self.sections.iter().map(|n| format!("{n}.")).collect()
	}

	fn heading(&mut self, id: ElementId, level: u8) {
		let element = self.document.get(id);
		let numbered = !element.attributes.classes.iter().any(|c| c == "unnumbered");
		let group = HEADINGS[usize::from(level.clamp(1, 6)) - 1];
		let style = Style::default().with(group);
		let mut inline = Vec::new();
		if numbered {
			let number = self.section_number(usize::from(level.max(1)));
			inline.push(Inline::Verbatim(Segment::new(
				number,
				style.with("HeadingNumber"),
			)));
			inline.push(Inline::Text(Segment::new(" ", style.clone())));
		}
		self.flat(self.inline(id, &style), &mut inline);
		let lines = wrap(&inline, self.available());
		let width = lines.iter().map(|l| line_width(l)).max().unwrap_or(0);
		for line in lines {
			self.emit(line);
		}
		let rule = match level {
			1 => "━",
			2 => "─",
			_ => return,
		};
		self.emit(vec![Segment::new(rule.repeat(width), style)]);
	}

	fn code_block(
		&mut self,
		id: ElementId,
		language: Option<&str>,
		code: &str,
		first_line: Option<i64>,
		number: Option<u32>,
	) {
		if !self.document.get(id).children().is_empty() {
			let style = Style::default().with("CodeTitle");
			let mut inline = Vec::new();
			if let Some(number) = number {
				inline.push(Inline::Verbatim(Segment::new(
					format!("Listing {number}:"),
					style.clone(),
				)));
				inline.push(Inline::Text(Segment::new(" ", style.clone())));
			}
			self.flat(self.inline(id, &style), &mut inline);
			self.text(&inline);
		}
		let lines: Vec<&str> = code
			.strip_suffix('\n')
			.unwrap_or(code)
			.split('\n')
			.collect();
		let last = first_line.map(|first| first.saturating_add(lines.len() as i64 - 1));
		let digits = last.map(|last| {
			last.to_string()
				.len()
				.max(first_line.unwrap().to_string().len())
		});
		let start = self.screen.lines.len();
		let mut columns = Vec::new();
		for (i, line) in lines.iter().enumerate() {
			let mut segments = Vec::new();
			let mut gutter = 0;
			if let (Some(first), Some(digits)) = (first_line, digits) {
				let number = first.saturating_add(i as i64);
				let text = format!("{number:>digits$} │ ");
				gutter = text.len();
				segments.push(Segment::new(text, Style::default().with("LineNumber")));
			}
			segments.push(Segment::plain(line.replace('\t', "    ")));
			let content = self.emit(segments);
			columns.push(content + gutter);
		}
		self.screen.code.push(Code {
			language: language.map(String::from),
			line: start,
			columns,
		});
	}

	fn figure(&mut self, id: ElementId, number: u32) {
		for (child, element) in self.document.children(id) {
			match &element.kind {
				ElementKind::Paragraph => {
					let items = self.inline(child, &Style::default());
					self.flow(items);
				}
				ElementKind::Caption => {
					let style = Style::default().with("Caption");
					let mut inline = vec![
						Inline::Verbatim(Segment::new(
							format!("Figure {number}:"),
							style.with("CaptionNumber"),
						)),
						Inline::Text(Segment::new(" ", style.clone())),
					];
					self.flat(self.inline(child, &style), &mut inline);
					self.text(&inline);
				}
				_ => {
					self.block(child);
					self.gap = false;
				}
			}
		}
	}

	fn callout(&mut self, id: ElementId, kind: CalloutKind) {
		let group = match kind {
			CalloutKind::Note => "CalloutNote",
			CalloutKind::Tip => "CalloutTip",
			CalloutKind::Important => "CalloutImportant",
			CalloutKind::Warning => "CalloutWarning",
			CalloutKind::Caution => "CalloutCaution",
			CalloutKind::Todo => "CalloutTodo",
		};
		self.push_prefix(bar("┃ ", group), bar("┃ ", group));
		let style = Style::default().with(group).with("CalloutTitle");
		let mut children = self.document.children(id).peekable();
		let mut inline = Vec::new();
		match children.peek() {
			Some((title, element)) if element.kind == ElementKind::Caption => {
				let title = *title;
				children.next();
				self.flat(self.inline(title, &style), &mut inline);
			}
			_ => {
				let name = kind.name();
				let name = format!("{}{}", name[..1].to_uppercase(), &name[1..]);
				inline.push(Inline::Text(Segment::new(name, style)));
			}
		}
		self.text(&inline);
		for (child, _) in children {
			self.block(child);
		}
		self.pop_prefix();
	}

	fn layout_block(&mut self, id: ElementId, kind: LayoutKind) {
		let mut children = self.document.children(id).peekable();
		let title = children
			.next_if(|(_, element)| element.kind == ElementKind::Caption)
			.map(|(title, _)| title);
		if kind == LayoutKind::Spoiler {
			let style = Style::default().with("Spoiler");
			let mut inline = vec![Inline::Verbatim(Segment::new("▸", style.clone()))];
			inline.push(Inline::Text(Segment::new(" ", style.clone())));
			match title {
				Some(title) => self.flat(self.inline(title, &style), &mut inline),
				None => inline.push(Inline::Text(Segment::new("Spoiler", style))),
			}
			self.text(&inline);
			self.gap = true;
		}
		let parts: Vec<ElementId> = children.map(|(part, _)| part).collect();
		for (i, part) in parts.iter().enumerate() {
			if i > 0 {
				if self.gap {
					self.blank();
				}
				let rule = "┄".repeat(self.available());
				self.emit(vec![Segment::new(rule, Style::default().with("Rule"))]);
				self.gap = false;
			}
			self.block(*part);
		}
	}

	fn list(&mut self, id: ElementId, kind: ListKind) {
		let items: Vec<(ElementId, Option<Checkbox>, Option<u64>)> = (self.document.children(id))
			.filter_map(|(item, element)| match element.kind {
				ElementKind::ListItem { checkbox, value } => Some((item, checkbox, value)),
				_ => None,
			})
			.collect();
		let mut number = match kind {
			ListKind::Numbered { start, .. } => start,
			ListKind::Bullet { .. } => 1,
		};
		let mut markers = Vec::new();
		for &(_, _, value) in &items {
			if let Some(value) = value {
				number = value;
			}
			markers.push(match kind {
				ListKind::Bullet { style } => match style.unwrap_or(BulletStyle::Disc) {
					BulletStyle::Disc => "•".to_string(),
					BulletStyle::Circle => "◦".to_string(),
					BulletStyle::Square => "▪".to_string(),
					BulletStyle::None => String::new(),
				},
				ListKind::Numbered { style, .. } => {
					format!("{}.", count(number, style.unwrap_or(NumberStyle::Decimal)))
				}
			});
			number += 1;
		}
		let width = markers.iter().map(|m| m.width()).max().unwrap_or(0);
		for ((item, checkbox, _), marker) in items.into_iter().zip(markers) {
			let mut first = Vec::new();
			if width > 0 {
				let padded = format!("{marker:<width$} ");
				first.push(Segment::new(padded, Style::default().with("ListMarker")));
			}
			if let Some(checkbox) = checkbox {
				let (text, group) = match checkbox {
					Checkbox::Unchecked => ("☐", "Checkbox"),
					Checkbox::Partial => ("◩", "Checkbox"),
					Checkbox::Checked => ("☑", "CheckboxDone"),
				};
				first.push(Segment::new(text, Style::default().with(group)));
				first.push(Segment::plain(" "));
			}
			let rest = vec![Segment::plain(" ".repeat(line_width(&first)))];
			let start = self.screen.lines.len();
			self.push_prefix(first, rest);
			self.blocks(item);
			self.pop_prefix();
			self.region(item, start);
			self.gap = false;
		}
	}

	/// A field: `label: value` on a line, or its label, then its value's lines. The value is
	/// written as it is, not wrapped, for the editor to edit it in place.
	fn field(&mut self, form: &str, name: &str, label: Option<&str>, multiline: bool, value: &str) {
		let label_style = Style::default().with("FieldLabel");
		let value_style = Style::default().with("Field");
		let label = label.map(|label| format!("{label}:"));
		let mut field = Field {
			form: form.to_string(),
			name: name.to_string(),
			multiline,
			line: 0,
			start: 0,
			end_line: 0,
			end: 0,
		};
		if multiline {
			if let Some(label) = label {
				self.emit(vec![Segment::new(label, label_style)]);
			}
			// The value's lines, from the start of the line: no prefix of a container.
			field.line = self.screen.lines.len();
			for line in value.split('\n') {
				self.raw_line(line, &value_style);
			}
		} else {
			let mut segments = Vec::new();
			if let Some(label) = label {
				segments.push(Segment::new(label, label_style));
				segments.push(Segment::plain(" "));
			}
			let value = value.replace('\n', " ");
			segments.push(Segment::new(value, value_style));
			self.emit(segments);
			field.line = self.screen.lines.len() - 1;
			let line = &self.screen.lines[field.line];
			let value_start = (self.screen.highlights.iter().rev())
				.find(|h| h.line == field.line && h.group == "Field")
				.map_or(line.len(), |h| h.start);
			field.start = value_start;
		}
		field.end_line = self.screen.lines.len() - 1;
		field.end = self.screen.lines[field.end_line].len();
		self.screen.fields.push(field);
	}

	/// A line written as it is, from the start of the line, highlighted with `style`.
	fn raw_line(&mut self, text: &str, style: &Style) {
		let number = self.screen.lines.len();
		if !text.is_empty() {
			for &group in &style.groups {
				self.screen.highlights.push(Highlight {
					line: number,
					start: 0,
					end: text.len(),
					group,
				});
			}
		}
		self.screen.lines.push(text.to_string());
	}

	fn footnotes(&mut self, id: ElementId) {
		let rule = "─".repeat(self.available().min(20));
		self.emit(vec![Segment::new(rule, Style::default().with("Rule"))]);
		let notes: Vec<(ElementId, u32)> = (self.document.children(id))
			.filter_map(|(note, element)| match element.kind {
				ElementKind::Footnote { number, .. } => Some((note, number)),
				_ => None,
			})
			.collect();
		let width = (notes.iter())
			.map(|(_, number)| number.to_string().len() + 1)
			.max()
			.unwrap_or(0);
		for (note, number) in notes {
			let marker = format!("{:<width$} ", format!("{number}."));
			let first = vec![Segment::new(
				marker,
				Style::default().with("FootnoteNumber"),
			)];
			let rest = vec![Segment::plain(" ".repeat(width + 1))];
			self.push_prefix(first, rest);
			self.blocks(note);
			self.pop_prefix();
			self.gap = false;
		}
	}

	fn table(
		&mut self,
		id: ElementId,
		alignments: &[ColumnAlignment],
		header_rows: usize,
		number: Option<u32>,
	) {
		struct Cell {
			column: usize,
			span: usize,
			alignment: Alignment,
			inline: Vec<Inline>,
		}
		let document = self.document;
		let mut rows: Vec<Vec<Cell>> = Vec::new();
		// For each column, how many more rows a cell above still covers.
		let mut covered: Vec<u32> = Vec::new();
		for (child, element) in document.children(id) {
			if element.kind == ElementKind::Caption {
				let style = Style::default().with("Caption");
				let mut inline = Vec::new();
				if let Some(number) = number {
					inline.push(Inline::Verbatim(Segment::new(
						format!("Table {number}:"),
						style.with("CaptionNumber"),
					)));
					inline.push(Inline::Text(Segment::new(" ", style.clone())));
				}
				self.flat(self.inline(child, &style), &mut inline);
				self.text(&inline);
				continue;
			}
			let header = rows.len() < header_rows;
			let mut cells = Vec::new();
			let mut column = 0;
			for (cell, element) in document.children(child) {
				let ElementKind::TableCell {
					hspan,
					vspan,
					align: alignment,
				} = element.kind
				else {
					continue;
				};
				while covered.get(column).is_some_and(|&rows| rows > 0) {
					column += 1;
				}
				let end = column + hspan.max(1) as usize;
				if covered.len() < end {
					covered.resize(end, 0);
				}
				for rows in &mut covered[column..end] {
					*rows = vspan.max(1);
				}
				let alignment = match alignment {
					ColumnAlignment::Default => alignments.get(column).copied(),
					alignment => Some(alignment),
				};
				let alignment = match alignment {
					Some(ColumnAlignment::Center) => Alignment::Center,
					Some(ColumnAlignment::Right) => Alignment::Right,
					_ => Alignment::Left,
				};
				let style = match header {
					true => Style::default().with("TableHeader"),
					false => Style::default(),
				};
				// A row's data covers its cells' text.
				let style = match document.get(child).attributes.data.is_empty() {
					true => style,
					false => style.with_data(child),
				};
				let mut inline = Vec::new();
				self.flat(self.inline(cell, &style), &mut inline);
				cells.push(Cell {
					column,
					span: end - column,
					alignment,
					inline,
				});
				column = end;
			}
			for rows in &mut covered {
				*rows = rows.saturating_sub(1);
			}
			rows.push(cells);
		}
		let columns = covered.len();
		if columns == 0 {
			return;
		}
		// The widths of the columns: their widest cell, then shrunk to the lines.
		let natural = |inline: &[Inline]| {
			(wrap(inline, usize::MAX / 2).iter())
				.map(|line| line_width(line))
				.max()
				.unwrap_or(0)
		};
		let mut widths = vec![1; columns];
		for cell in rows.iter().flatten().filter(|cell| cell.span == 1) {
			widths[cell.column] = widths[cell.column].max(natural(&cell.inline));
		}
		for cell in rows.iter().flatten().filter(|cell| cell.span > 1) {
			let spanned = cell.column..cell.column + cell.span;
			let have: usize = widths[spanned.clone()].iter().sum::<usize>() + 3 * (cell.span - 1);
			let need = natural(&cell.inline);
			if need > have {
				widths[spanned.end - 1] += need - have;
			}
		}
		let budget = self.available().saturating_sub(3 * columns + 1);
		while widths.iter().sum::<usize>() > budget {
			let (widest, &width) = (widths.iter().enumerate())
				.max_by_key(|(_, width)| **width)
				.unwrap();
			if width <= 3 {
				break;
			}
			widths[widest] -= 1;
		}

		let border = Style::default().with("TableBorder");
		let rule = |left: &str, fill: &str, middle: &str, right: &str| {
			let parts: Vec<String> = widths.iter().map(|w| fill.repeat(w + 2)).collect();
			vec![Segment::new(
				format!("{left}{}{right}", parts.join(middle)),
				border.clone(),
			)]
		};
		self.emit(rule("┌", "─", "┬", "┐"));
		let row_count = rows.len();
		for (index, row) in rows.into_iter().enumerate() {
			let mut wrapped = Vec::new();
			for cell in &row {
				let width = widths[cell.column..cell.column + cell.span]
					.iter()
					.sum::<usize>()
					+ 3 * (cell.span - 1);
				wrapped.push((width, wrap(&cell.inline, width)));
			}
			let height = wrapped
				.iter()
				.map(|(_, lines)| lines.len())
				.max()
				.unwrap_or(0)
				.max(1);
			for line in 0..height {
				let mut segments = vec![Segment::new("│", border.clone())];
				let mut column = 0;
				let mut cells = row.iter().zip(&wrapped).peekable();
				while column < columns {
					match cells.next_if(|(cell, _)| cell.column == column) {
						Some((cell, (width, lines))) => {
							let text = lines.get(line).cloned().unwrap_or_default();
							segments.push(Segment::plain(" "));
							segments.extend(align(text, *width, cell.alignment));
							segments.push(Segment::plain(" "));
							column += cell.span;
						}
						None => {
							segments.push(Segment::plain(" ".repeat(widths[column] + 2)));
							column += 1;
						}
					}
					segments.push(Segment::new("│", border.clone()));
				}
				self.emit(segments);
			}
			if index + 1 == header_rows && row_count > header_rows {
				self.emit(rule("╞", "═", "╪", "╡"));
			}
		}
		self.emit(rule("└", "─", "┴", "┘"));
	}
}

/// A prefix of one segment.
fn bar(text: &str, group: &'static str) -> Line {
	vec![Segment::new(text, Style::default().with(group))]
}

/// A number in superscript digits.
fn superscript(number: u32) -> String {
	const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
	(number.to_string().chars())
		.map(|c| DIGITS[c.to_digit(10).unwrap() as usize])
		.collect()
}

/// A list item's number, in a style.
fn count(number: u64, style: NumberStyle) -> String {
	match style {
		NumberStyle::Decimal => number.to_string(),
		NumberStyle::LowerAlpha => alphabetic(number),
		NumberStyle::UpperAlpha => alphabetic(number).to_uppercase(),
		NumberStyle::LowerRoman => roman(number).to_lowercase(),
		NumberStyle::UpperRoman => roman(number),
	}
}

/// `a` to `z`, then `aa`: as HTML counts. 0 is `0`.
fn alphabetic(mut number: u64) -> String {
	if number == 0 {
		return "0".into();
	}
	let mut letters = Vec::new();
	while number > 0 {
		number -= 1;
		letters.push(char::from(b'a' + (number % 26) as u8));
		number /= 26;
	}
	letters.iter().rev().collect()
}

/// Roman numerals, up to 3999; decimal beyond, as HTML counts.
fn roman(mut number: u64) -> String {
	if number == 0 || number > 3999 {
		return number.to_string();
	}
	const NUMERALS: [(u64, &str); 13] = [
		(1000, "M"),
		(900, "CM"),
		(500, "D"),
		(400, "CD"),
		(100, "C"),
		(90, "XC"),
		(50, "L"),
		(40, "XL"),
		(10, "X"),
		(9, "IX"),
		(5, "V"),
		(4, "IV"),
		(1, "I"),
	];
	let mut out = String::new();
	for (value, numeral) in NUMERALS {
		while number >= value {
			out.push_str(numeral);
			number -= value;
		}
	}
	out
}

#[cfg(test)]
mod tests;
