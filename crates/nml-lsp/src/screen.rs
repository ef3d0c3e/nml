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
	/// `[line, start, end, target]`: text that links to a URL, relative to the page or
	/// absolute.
	pub links: Vec<(usize, usize, usize, String)>,
	pub code: Vec<PreviewCode>,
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
			true => self.images(ImagesParams {
				text_document: params.text_document.clone(),
				color: params.color.clone(),
				em: params.em,
			})?,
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

		let ready: HashMap<_, _> = (images.into_iter())
			.filter_map(|image| match image.status {
				ImageStatus::Ready {
					path,
					width,
					height,
				} => Some((range_key(&image.range), (path, width, height))),
				_ => None,
			})
			.collect();
		let cell = params
			.cell
			.filter(|cell| cell.width >= 1.0 && cell.height >= 1.0)
			.unwrap_or(DEFAULT_CELL);
		let page = document.source().location().clone();
		let image_of = |element: &nml_document::Element| {
			let token = element.token.root();
			if token.source().location() != &page {
				return None;
			}
			ready.get(&range_key(&convert::range(&token)))
		};
		let max_height = params.max_height.unwrap_or(usize::MAX).max(1);
		let size = |_, element: &nml_document::Element| {
			let (_, width, height) = image_of(element)?;
			if let nml_document::ElementKind::Rendered { block: false, .. } = element.kind {
				// Inline math: in its line, one row high, its proportions kept.
				let columns = *width as f32 * cell.height / (*height).max(1) as f32 / cell.width;
				return Some((columns.ceil().max(1.0) as usize, 1));
			}
			// The editor draws it at this width, its proportions kept: the rows hold its height.
			let ratio = *height as f32 * cell.width / (*width).max(1) as f32 / cell.height;
			let rows_at = |columns: usize| (columns as f32 * ratio - 0.05).ceil().max(1.0) as usize;
			let mut columns = (*width as f32 / cell.width).ceil().max(1.0) as usize;
			if rows_at(columns) > max_height {
				columns = ((max_height as f32 / ratio).floor() as usize).max(1);
			}
			Some((columns, rows_at(columns).min(max_height)))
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
				let (path, _, _) = image_of(document.get(image.element))?;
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
				.map(|link| (link.line, link.start, link.end, link.target))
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
