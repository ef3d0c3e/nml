//! The custom `textDocument/images` request: the images of an open document, as PNG files an
//! editor can draw in place (nml-nvim, with the kitty graphics protocol): math, LaTeX,
//! Graphviz and Typst rendered by their programs, and the document's images.
//!
//! Renders run on worker threads: a request answers them `pending`, and the client is sent
//! `nml/imagesChanged` when they are done. The PNGs are kept in the workspace's `.nml/images`,
//! named by what they show, in which color and at which size.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use lsp_types::Range;
use lsp_types::TextDocumentIdentifier;
use nml_document::ElementKind;
use nml_document::MediaKind;
use nml_render::Job;
use nml_source::Url;
use rayon::prelude::*;
use resvg::tiny_skia;
use resvg::usvg;
use serde::Deserialize;
use serde::Serialize;

use crate::Result;
use crate::Server;
use crate::convert;

pub(crate) const IMAGES: &str = "textDocument/images";

/// Sent to the client when renders it was answered `pending` are done: `{ uri }`.
pub(crate) const IMAGES_CHANGED: &str = "nml/imagesChanged";

/// The size of an em when the client does not say, in pixels.
const DEFAULT_EM: f32 = 16.0;

/// The largest side of a PNG, in pixels: larger images are scaled down.
const MAX_SIDE: u32 = 2048;

/// The version of what is drawn into the PNGs, in their names: PNGs drawn by an nml that drew
/// something else are drawn again.
const DRAWING: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImagesParams {
	pub text_document: TextDocumentIdentifier,
	/// The color renders are drawn in, as `#rrggbb`: the editor's text color.
	#[serde(default)]
	pub color: Option<String>,
	/// The size of an em in pixels: the editor's font size. Renders are drawn at this scale.
	#[serde(default)]
	pub em: Option<f32>,
}

/// An image of the document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageInfo {
	/// The element that shows it.
	pub range: Range,
	/// Whether it is a block, rather than inline content (inline math).
	pub block: bool,
	/// `math`, `tex`, `graph`, `typst` or `image`.
	pub kind: String,
	#[serde(flatten)]
	pub status: ImageStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(crate) enum ImageStatus {
	/// A PNG file, and its size in pixels.
	Ready {
		path: String,
		width: u32,
		height: u32,
	},
	/// Being drawn: `nml/imagesChanged` tells when it is done.
	Pending,
	/// It cannot be drawn: why.
	Error { message: String },
}

/// What a worker draws into a PNG.
#[derive(Debug, Clone)]
enum Source {
	/// The output of a renderer, from the cache or by running it.
	Render { job: Job, key: String },
	/// An image file.
	File(PathBuf),
}

/// A PNG to draw: from what, and how.
#[derive(Debug, Clone)]
struct Drawing {
	source: Source,
	png: PathBuf,
	color: String,
	em: f32,
}

/// A worker drew a PNG, or failed to: the file, and the document that asked for it.
#[derive(Debug)]
pub(crate) struct ImageDone {
	pub png: PathBuf,
	pub url: Url,
	pub error: Option<String>,
}

impl Server {
	/// The images of an open document. Those not drawn yet are drawn on worker threads.
	pub(crate) fn images(&mut self, params: ImagesParams) -> Result<Vec<ImageInfo>> {
		let images = self.images_of(params, false)?;
		Ok(images.into_iter().map(|(_, image)| image).collect())
	}

	/// The images of an open document, and the file each is written in: with `every_file`,
	/// those of the files it includes too, which its preview shows, and not only those of
	/// its own file, which its buffer shows.
	pub(crate) fn images_of(
		&mut self,
		params: ImagesParams,
		every_file: bool,
	) -> Result<Vec<(Url, ImageInfo)>> {
		let url = Url::parse(params.text_document.uri.as_str())?;
		let color = params
			.color
			.filter(|color| is_color(color))
			.unwrap_or_else(|| "#000000".into());
		let em = params
			.em
			.filter(|em| em.is_finite() && *em >= 1.0 && *em <= 256.0)
			.unwrap_or(DEFAULT_EM);
		let Some(analysis) = self.analyses.get(&url) else {
			return Ok(Vec::new());
		};
		let directory = self.images_directory();
		let renderers = (self.config.as_ref())
			.map(|config| config.render.clone())
			.unwrap_or_default();
		let root = self.root.clone();

		let mut found = Vec::new();
		let document = &analysis.document;
		for (_, element) in document.descendants(document.root()) {
			let root_token = element.token.root();
			let file = root_token.source().location().clone();
			if !every_file && file != url {
				continue;
			}
			let range = convert::range(&root_token);
			let (kind, block, source) = match &element.kind {
				ElementKind::Rendered {
					kind,
					source,
					block,
				} => {
					let source = nml_build::render_job(&renderers, kind, source, *block)
						.map(|(job, key)| Source::Render { job, key })
						.map_err(|error| error.to_string());
					(kind.name(), *block, source)
				}
				ElementKind::Media {
					kind: MediaKind::Image,
					url: media,
					..
				} => {
					let Some(source) = media_file(&analysis.assets, root.as_deref(), media) else {
						continue;
					};
					("image", true, Ok(source))
				}
				_ => continue,
			};
			found.push((file, range, kind, block, source));
		}

		let mut images = Vec::new();
		let mut drawings = Vec::new();
		for (file, range, kind, block, source) in found {
			let status = match source {
				Err(message) => ImageStatus::Error { message },
				Ok(source) => {
					let png = directory.join(png_name(&source, &color, em));
					self.image_status(&png, source, &color, em, &mut drawings)
				}
			};
			images.push((
				file,
				ImageInfo {
					range,
					block,
					kind: kind.into(),
					status,
				},
			));
		}
		self.draw(drawings, &url);
		Ok(images)
	}

	/// The status of a PNG: drawn, failed, being drawn, or to draw (added to `drawings`).
	fn image_status(
		&mut self,
		png: &Path,
		source: Source,
		color: &str,
		em: f32,
		drawings: &mut Vec<Drawing>,
	) -> ImageStatus {
		if let Some(message) = self.image_errors.get(png) {
			return ImageStatus::Error {
				message: message.clone(),
			};
		}
		if self.drawing.contains(png) {
			return ImageStatus::Pending;
		}
		// A PNG of the workspace is shown as it is, if it is not too large.
		let shown = match &source {
			Source::File(path) if is_png(path) => match image::image_dimensions(path) {
				Ok((width, height)) if width <= MAX_SIDE && height <= MAX_SIDE => {
					Some((path.clone(), (width, height)))
				}
				_ => None,
			},
			_ => None,
		};
		let shown = shown.or_else(|| {
			let size = image::image_dimensions(png).ok()?;
			Some((png.to_path_buf(), size))
		});
		match shown {
			Some((path, (width, height))) => ImageStatus::Ready {
				path: path.to_string_lossy().into_owned(),
				width,
				height,
			},
			None => {
				self.drawing.insert(png.to_path_buf());
				drawings.push(Drawing {
					source,
					png: png.to_path_buf(),
					color: color.into(),
					em,
				});
				ImageStatus::Pending
			}
		}
	}

	/// Where the PNGs are kept: next to the workspace's database, or in a temporary directory
	/// without a workspace.
	fn images_directory(&self) -> PathBuf {
		match (&self.root, &self.config) {
			(Some(root), Some(config)) => {
				let database = root.join(&config.database);
				match database.parent() {
					Some(parent) => parent.join("images"),
					None => root.join(".nml/images"),
				}
			}
			_ => std::env::temp_dir().join("nml-images"),
		}
	}

	/// Draws PNGs on a worker thread, in parallel. Each tells the server when it is done.
	fn draw(&mut self, drawings: Vec<Drawing>, url: &Url) {
		if drawings.is_empty() {
			return;
		}
		let renderers = (self.config.as_ref())
			.map(|config| config.render.clone())
			.unwrap_or_default();
		let database = (self.root.as_ref())
			.zip(self.config.as_ref())
			.map(|(root, config)| root.join(&config.database));
		let sender = self.image_sender.clone();
		let url = url.clone();
		let spawned = std::thread::Builder::new()
			.name("nml-images".into())
			.spawn(move || {
				drawings.into_par_iter().for_each(|drawing| {
					let error = draw(&drawing, &renderers, database.as_deref()).err();
					let _ = sender.send(ImageDone {
						png: drawing.png,
						url: url.clone(),
						error,
					});
				});
			});
		if let Err(error) = spawned {
			self.show_message(
				lsp_types::MessageType::WARNING,
				format!("cannot draw images: {error}"),
			);
		}
	}

	/// PNGs were drawn: the documents that asked for them are told, once each.
	pub(crate) fn image_done(&mut self, first: ImageDone) -> Result<()> {
		let mut urls = HashSet::new();
		let mut done = vec![first];
		done.extend(self.image_receiver.try_iter());
		for image in done {
			self.drawing.remove(&image.png);
			if let Some(error) = image.error {
				self.image_errors.insert(image.png, error);
			}
			urls.insert(image.url);
		}
		for url in urls {
			let params = serde_json::json!({ "uri": url.as_str() });
			let notification = lsp_server::Notification::new(IMAGES_CHANGED.into(), params);
			self.connection.sender.send(notification.into())?;
		}
		Ok(())
	}
}

/// The file of an image of the document, from the assets of its page: `media` is the URL of
/// the asset's copy. External images are not drawn.
fn media_file(assets: &[nml_document::Asset], root: Option<&Path>, media: &str) -> Option<Source> {
	if nml_lang::is_external(media) {
		return None;
	}
	// The copy's name has the file's hash: it is unique.
	let name = media.rsplit('/').next()?;
	let asset = assets
		.iter()
		.find(|asset| asset.output.rsplit('/').next() == Some(name))?;
	let path = match root {
		Some(root) => root.join(&asset.path),
		None => PathBuf::from(&asset.path),
	};
	Some(Source::File(path))
}

/// The name of the PNG of a source, in a color and at a size.
fn png_name(source: &Source, color: &str, em: f32) -> String {
	let key = match source {
		Source::Render { key, .. } => format!("render\0{key}"),
		Source::File(path) => {
			// The file's content may change: its modification time and size are in the name.
			let stamp = std::fs::metadata(path)
				.ok()
				.map(|meta| {
					let modified = meta
						.modified()
						.ok()
						.and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
						.map_or(0, |time| time.as_nanos());
					format!("{modified}\0{}", meta.len())
				})
				.unwrap_or_default();
			format!("file\0{}\0{stamp}", path.display())
		}
	};
	let hash = nml_workspace::hash(format!("{DRAWING}\0{key}\0{color}\0{em}").as_bytes());
	let hex: String = hash[..16]
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect();
	format!("{hex}.png")
}

fn is_png(path: &Path) -> bool {
	path.extension()
		.is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
}

fn is_svg(path: &Path) -> bool {
	path.extension()
		.is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

/// Whether a color is `#rrggbb`.
fn is_color(color: &str) -> bool {
	color.len() == 7 && color.starts_with('#') && color[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Draws a PNG, writing it under a temporary name first so that a reader never sees part of
/// it.
fn draw(
	drawing: &Drawing,
	renderers: &nml_render::Renderers,
	database: Option<&Path>,
) -> std::result::Result<(), String> {
	let png = match &drawing.source {
		Source::Render { job, key } => {
			let svg = rendered_svg(job, key, renderers, database)?;
			rasterize(&svg, &drawing.color, drawing.em)?
		}
		Source::File(path) if is_svg(path) => {
			let svg = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
			// An SVG image is drawn at its size in CSS pixels, as pages show it, scaled as
			// the editor's font is to a page's.
			rasterize(&svg, "#000000", drawing.em)?
		}
		Source::File(path) => raster(path)?,
	};
	let directory = drawing.png.parent().ok_or("no directory for the image")?;
	std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
	let partial = drawing
		.png
		.with_extension(format!("{}.part", std::process::id()));
	std::fs::write(&partial, png).map_err(|error| error.to_string())?;
	std::fs::rename(&partial, &drawing.png).map_err(|error| error.to_string())
}

/// The SVG of a render, as pages show it: from the workspace's cache, or rendered into it.
fn rendered_svg(
	job: &Job,
	key: &str,
	renderers: &nml_render::Renderers,
	database: Option<&Path>,
) -> std::result::Result<String, String> {
	let index = database
		.filter(|database| database.exists())
		.and_then(|database| nml_workspace::Index::open(database).ok());
	let Some(index) = index else {
		let svg = renderers.render(job).map_err(|error| error.to_string())?;
		return Ok(nml_render::recolor(&svg));
	};
	if let Ok(Some(svg)) = index.render(key) {
		return Ok(nml_render::recolor(&svg));
	}
	match nml_build::render_into_cache(&index, renderers, key, job) {
		Ok(Ok(svg)) => Ok(svg),
		Ok(Err(error)) => Err(error.to_string()),
		Err(error) => Err(error.to_string()),
	}
}

/// The fonts of the system, for the text of SVGs (Graphviz's): loaded once.
fn fonts() -> Arc<usvg::fontdb::Database> {
	static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
	FONTS
		.get_or_init(|| {
			let mut fonts = usvg::fontdb::Database::new();
			fonts.load_system_fonts();
			Arc::new(fonts)
		})
		.clone()
}

/// Draws an SVG into a PNG. `currentColor` is `color`; an em is `em` pixels, and a point a
/// tenth of it (LaTeX's text is 10pt, an em on pages), so that renders keep their sizes
/// relative to each other and to the text.
fn rasterize(svg: &str, color: &str, em: f32) -> std::result::Result<Vec<u8>, String> {
	let svg = with_color(svg, color);
	let options = usvg::Options {
		font_size: em,
		dpi: em * 72.0 / 10.0,
		fontdb: fonts(),
		..usvg::Options::default()
	};
	let tree = usvg::Tree::from_str(&svg, &options).map_err(|error| error.to_string())?;
	let size = tree.size();
	let scale = (MAX_SIDE as f32 / size.width().max(size.height())).min(1.0);
	let width = ((size.width() * scale).ceil() as u32).max(1);
	let height = ((size.height() * scale).ceil() as u32).max(1);
	let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or("the image is empty")?;
	resvg::render(
		&tree,
		tiny_skia::Transform::from_scale(scale, scale),
		&mut pixmap.as_mut(),
	);
	pixmap.encode_png().map_err(|error| error.to_string())
}

/// An SVG whose `currentColor` is `color`: the root element gets it as its `color`.
fn with_color(svg: &str, color: &str) -> String {
	let Some(start) = svg.find("<svg") else {
		return svg.to_string();
	};
	let mut out = svg.to_string();
	out.insert_str(start + 4, &format!(" color=\"{color}\""));
	out
}

/// A raster image as a PNG, scaled down if it is too large.
fn raster(path: &Path) -> std::result::Result<Vec<u8>, String> {
	let image = image::open(path).map_err(|error| error.to_string())?;
	let image = if image.width() > MAX_SIDE || image.height() > MAX_SIDE {
		image.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Triangle)
	} else {
		image
	};
	let mut png = std::io::Cursor::new(Vec::new());
	image
		.write_to(&mut png, image::ImageFormat::Png)
		.map_err(|error| error.to_string())?;
	Ok(png.into_inner())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn colors() {
		assert!(is_color("#a0B1c2"));
		assert!(!is_color("a0b1c2"));
		assert!(!is_color("#a0b1c"));
		assert!(!is_color("#a0b1cg"));
	}

	#[test]
	fn current_color() {
		assert_eq!(
			with_color("<svg width=\"1\"><path/></svg>", "#ff0000"),
			"<svg color=\"#ff0000\" width=\"1\"><path/></svg>"
		);
	}

	/// The size of a PNG, from its header.
	fn png_size(png: &[u8]) -> (u32, u32) {
		let size = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
		(size(16), size(20))
	}

	#[test]
	fn em_and_points() {
		// 2em by 1em: 32 by 16 pixels at 16 pixels an em.
		let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="2em" height="1em" viewBox="0 0 2 1"><rect width="2" height="1" fill="currentColor"/></svg>"#;
		let png = rasterize(svg, "#ff0000", 16.0).unwrap();
		assert_eq!(png_size(&png), (32, 16));
		// 20pt is two ems.
		let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20pt" height="10pt" viewBox="0 0 2 1"><rect width="2" height="1"/></svg>"#;
		let png = rasterize(svg, "#ff0000", 16.0).unwrap();
		assert_eq!(png_size(&png), (32, 16));
	}

	#[test]
	fn drawn_in_the_color() {
		let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1em" height="1em" viewBox="0 0 1 1"><rect width="1" height="1" fill="currentColor"/></svg>"#;
		let png = rasterize(svg, "#ff8000", 4.0).unwrap();
		let image = image::load_from_memory(&png).unwrap().to_rgba8();
		assert_eq!(image.get_pixel(1, 1).0, [0xff, 0x80, 0x00, 0xff]);
	}

	#[test]
	fn large_images_are_scaled_down() {
		let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="400em" height="100em" viewBox="0 0 4 1"><rect width="4" height="1"/></svg>"#;
		let png = rasterize(svg, "#000000", 16.0).unwrap();
		assert_eq!(png_size(&png), (MAX_SIDE, MAX_SIDE / 4));
	}

	#[test]
	fn names() {
		let source = Source::Render {
			job: Job::Typst { source: "x".into() },
			key: "k".into(),
		};
		let name = png_name(&source, "#000000", 16.0);
		assert!(name.ends_with(".png"));
		assert_eq!(name, png_name(&source, "#000000", 16.0));
		assert_ne!(name, png_name(&source, "#ffffff", 16.0));
		assert_ne!(name, png_name(&source, "#000000", 17.0));
	}
}
