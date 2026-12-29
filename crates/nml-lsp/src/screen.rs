//! The custom `nml/preview` request: a page laid out as styled text, for a preview inside the
//! editor (nml-nvim). The page is compiled and linked as the browser preview shows it, then
//! laid out by `nml-term` at the editor's width. Images are the PNGs of `textDocument/images`:
//! those not drawn yet show their text, and `nml/imagesChanged` tells when to ask again.

use std::collections::HashMap;

use lsp_types::TextDocumentIdentifier;
use nml_source::Encoding;
use nml_source::Url;
use serde::Deserialize;
use serde::Serialize;

use crate::Result;
use crate::Server;
use crate::convert;
use crate::images::ImageStatus;
use crate::images::ImagesParams;

pub(crate) const PREVIEW: &str = "nml/preview";

/// The size of a cell when the client does not say, in pixels.
const DEFAULT_CELL: CellSize = CellSize {
	width: 8.0,
	height: 16.0,
};

/// The narrowest and widest lines laid out.
const WIDTHS: std::ops::RangeInclusive<usize> = 10..=1000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviewParams {
	pub text_document: TextDocumentIdentifier,
	/// The width of the lines, in columns.
	pub width: usize,
	/// The color and the size of an em renders are drawn in, as for `textDocument/images`.
	#[serde(default)]
	pub color: Option<String>,
	#[serde(default)]
	pub em: Option<f32>,
	/// The size of a cell of the editor, in pixels, to size images in cells.
	#[serde(default)]
	pub cell: Option<CellSize>,
	/// Whether the editor draws images: without, they show their text.
	#[serde(default = "yes")]
	pub images: bool,
	/// The most rows an image takes.
	#[serde(default)]
	pub max_height: Option<usize>,
}

fn yes() -> bool {
	true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct CellSize {
	pub width: f32,
	pub height: f32,
}

/// A page laid out. Lines and columns count from 0; columns are bytes, except images'.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviewScreen {
	pub title: String,
	pub lines: Vec<String>,
	/// `[line, start, end, group]`: `group` is `Heading1`, `Bold`, `Link`, …
	pub highlights: Vec<(usize, usize, usize, String)>,
	pub images: Vec<PreviewImage>,
	/// `[line, source line]`: where the blocks that start on a line of the source are shown,
	/// in the order of the document.
	pub blocks: Vec<(usize, u32)>,
	/// `[line, start, end, target, reference]`: text that links to a URL, relative to the
	/// page or absolute (empty for a page not written yet), and where the reference that makes
	/// it is written, if one does.
	pub links: Vec<(usize, usize, usize, String, Option<lsp_types::Location>)>,
	pub code: Vec<PreviewCode>,
}

/// The box of cells an image of `size` pixels is drawn in. Terminals stretch an image to its
/// box, and one given its width alone may spill past its rows (at the bottom of the screen,
/// the terminal scrolls): so it is given both, and the box keeps its proportions. Its rows
/// hold its height, and its columns follow; one too large for `max_columns` or `max_height`
/// rows (inline math: for its line) is scaled into them.
pub(crate) fn image_box(
	(width, height): (u32, u32),
	block: bool,
	cell: CellSize,
	max_height: usize,
	max_columns: usize,
) -> (usize, usize) {
	let columns = width.max(1) as f32 / cell.width;
	let rows = height.max(1) as f32 / cell.height;
	// Its rows per column.
	let ratio = rows / columns;
	let max_height = if block { max_height.max(1) } else { 1 };
	let rows = (rows.ceil() as usize).clamp(1, max_height);
	let columns = (rows as f32 / ratio).round().max(1.0) as usize;
	if columns <= max_columns.max(1) {
		return (columns, rows);
	}
	fit_cells(max_columns.max(1), ratio, max_height)
}

/// The box of cells an image is drawn in, `ratio` its rows per column: at most `columns`
/// wide and `max_height` high. Terminals stretch an image to its box, so the box keeps its
/// proportions as well as whole cells can: a narrower one, down to three quarters, if its
/// rows round better.
pub(crate) fn fit_cells(columns: usize, ratio: f32, max_height: usize) -> (usize, usize) {
	let ratio = ratio.max(f32::MIN_POSITIVE);
	let max_height = max_height.max(1);
	let rows_at = |columns: usize| (columns as f32 * ratio).round().max(1.0) as usize;
	let mut columns = columns.max(1);
	while columns > 1 && rows_at(columns) > max_height {
		columns -= 1;
	}
	let error = |columns: usize| ((rows_at(columns) as f32 / columns as f32) / ratio - 1.0).abs();
	let lowest = (columns - columns / 4).max(1);
	let mut best = columns;
	for candidate in (lowest..columns).rev() {
		if error(candidate) < error(best) - 0.01 {
			best = candidate;
		}
	}
	(best, rows_at(best).min(max_height))
}

/// A PNG drawn over blank lines.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviewImage {
	pub line: usize,
	/// Its first display column.
	pub col: usize,
	/// In cells.
	pub width: usize,
	pub height: usize,
	pub path: String,
}

/// The code of a code block, for the editor to highlight: its lines follow each other from
/// `line`, and start at their column.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreviewCode {
	pub language: Option<String>,
	pub line: usize,
	pub columns: Vec<usize>,
}

impl Server {
	/// An open document laid out, as a preview shows it.
	pub(crate) fn preview_screen(&mut self, params: PreviewParams) -> Result<PreviewScreen> {
		let url = Url::parse(params.text_document.uri.as_str())?;
		// The PNGs are drawn only for an editor that draws them.
		let images = match params.images {
			true => self.images_of(
				ImagesParams {
					text_document: params.text_document.clone(),
					color: params.color.clone(),
					em: params.em,
				},
				true,
			)?,
			false => Vec::new(),
		};
		let Some(analysis) = self.analyses.get(&url) else {
			return Ok(PreviewScreen::default());
		};
		let path = analysis.path.clone();
		// Linked as the browser preview links it; without a workspace, as it is analysed.
		let linked = self.linked(&path);
		let analysis = &self.analyses[&url];
		let unlinked = HashMap::new();
		let (title, document, slots) = match &linked {
			Some(page) => (page.title.clone(), &page.document, &page.slots),
			None => (path.clone(), &analysis.document, &unlinked),
		};

		// By the file each is written in, and where: the page's, or a file it includes.
		let ready: HashMap<_, _> = (images.into_iter())
			.filter_map(|(file, image)| match image.status {
				ImageStatus::Ready {
					path,
					width,
					height,
				} => Some(((file, range_key(&image.range)), (path, width, height))),
				_ => None,
			})
			.collect();
		let cell = params
			.cell
			.filter(|cell| cell.width >= 1.0 && cell.height >= 1.0)
			.unwrap_or(DEFAULT_CELL);
		let image_of = |element: &nml_document::Element| {
			let token = element.token.root();
			let file = token.source().location().clone();
			ready.get(&(file, range_key(&convert::range(&token))))
		};
		let max_height = params.max_height.unwrap_or(usize::MAX).max(1);
		let page_width = params.width.clamp(*WIDTHS.start(), *WIDTHS.end());
		let box_of = |element: &nml_document::Element, available: usize| {
			let (_, width, height) = image_of(element)?;
			let inline = matches!(
				element.kind,
				nml_document::ElementKind::Rendered { block: false, .. }
			);
			let size = (*width, *height);
			Some(image_box(size, !inline, cell, max_height, available))
		};
		let size = |_, element: &nml_document::Element, available: usize| {
			box_of(element, available.min(page_width))
		};
		let options = nml_term::Options {
			width: params.width.clamp(*WIDTHS.start(), *WIDTHS.end()),
			image: &size,
		};
		let screen = nml_term::layout(document, slots, &options);

		let source = document.source();
		let blocks = (screen.blocks.iter())
			.filter_map(|block| {
				let position = source.position(block.offset, Encoding::Utf16)?;
				Some((block.line, position.line as u32))
			})
			.collect();
		let images = (screen.images.iter())
			.filter_map(|image| {
				let element = document.get(image.element);
				let (path, _, _) = image_of(element)?;
				Some(PreviewImage {
					line: image.line,
					col: image.col,
					width: image.width,
					height: image.height,
					path: path.clone(),
				})
			})
			.collect();
		Ok(PreviewScreen {
			title,
			lines: screen.lines,
			highlights: (screen.highlights.into_iter())
				.map(|h| (h.line, h.start, h.end, h.group.to_string()))
				.collect(),
			images,
			blocks,
			links: (screen.links.into_iter())
				.map(|link| {
					// Where the reference is written: in the page, or a file it includes.
					let reference = link.reference.map(|id| {
						let token = &document.get(id).token;
						let url = token.root().source().location().clone();
						lsp_types::Location::new(convert::uri(&url), convert::range(token))
					});
					(link.line, link.start, link.end, link.target, reference)
				})
				.collect(),
			code: (screen.code.into_iter())
				.map(|code| PreviewCode {
					language: code.language,
					line: code.line,
					columns: code.columns,
				})
				.collect(),
		})
	}

	/// The page at a workspace path, compiled with the open documents and linked against the
	/// index, if the workspace has one and the index knows the page.
	fn linked(&mut self, path: &str) -> Option<nml_build::LinkedPage> {
		if self.screen_preview.is_none() {
			let root = self.root.clone()?;
			self.config.as_ref()?;
			// The index has every page.
			self.build().ok()?;
			self.screen_preview = nml_build::Preview::open(&root).ok();
		}
		let overlay = self.overlay();
		let preview = self.screen_preview.as_mut()?;
		preview.set_overlay(overlay);
		preview.linked(path).ok().flatten()
	}
}

/// A range as a key.
fn range_key(range: &lsp_types::Range) -> (u32, u32, u32, u32) {
	(
		range.start.line,
		range.start.character,
		range.end.line,
		range.end.character,
	)
}

#[cfg(test)]
mod fit_tests {
	use super::fit_cells;

	#[test]
	fn image_boxes() {
		use super::CellSize;
		use super::image_box;
		let cell = CellSize {
			width: 10.0,
			height: 24.0,
		};
		// Inline math lower than its line: the row, and the columns that keep its proportions.
		assert_eq!(image_box((100, 19), false, cell, 20, 80), (13, 1));
		// Higher: scaled into the line.
		assert_eq!(image_box((100, 48), false, cell, 20, 80), (5, 1));
		// A block: the rows that hold it, 8.3 rounded up, and the columns that follow.
		assert_eq!(image_box((300, 200), true, cell, 20, 80), (32, 9));
		// Too wide: scaled into the columns.
		assert!(image_box((2000, 200), true, cell, 20, 80).0 <= 80);
	}

	#[test]
	fn boxes_keep_proportions() {
		// Square, in cells twice as high as wide: half as many rows as columns.
		assert_eq!(fit_cells(10, 0.5, 20), (10, 5));
		// 7 × 0.5 = 3.5 rows would be stretched or squeezed: 6 × 3 keeps it.
		assert_eq!(fit_cells(7, 0.5, 20), (6, 3));
		// Too high: fewer columns.
		assert_eq!(fit_cells(40, 1.0, 10), (10, 10));
		// One cell at least.
		assert_eq!(fit_cells(0, 3.0, 1), (1, 1));
	}
}
