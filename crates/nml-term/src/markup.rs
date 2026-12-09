//! HTML reduced to its text: the markup of scripts, deferred slots and raw blocks, which a
//! terminal cannot show.

use crate::text::Inline;
use crate::text::Segment;
use crate::text::Style;

/// The tags that start and end a block: their content is on lines of its own.
const BLOCKS: &[&str] = &[
	"address",
	"article",
	"aside",
	"blockquote",
	"details",
	"div",
	"dl",
	"dt",
	"dd",
	"figcaption",
	"figure",
	"footer",
	"h1",
	"h2",
	"h3",
	"h4",
	"h5",
	"h6",
	"header",
	"hr",
	"li",
	"main",
	"nav",
	"ol",
	"p",
	"pre",
	"section",
	"summary",
	"table",
	"tr",
	"ul",
];

/// The text of `html`, in `style`: tags are dropped, blocks are on lines of their own, list
/// items get a bullet, and entities are decoded.
pub(crate) fn inline(html: &str, style: &Style) -> Vec<Inline> {
	let mut out = Vec::new();
	let mut text = String::new();
	let mut rest = html;
	let flush = |text: &mut String, out: &mut Vec<Inline>| {
		// Blanks between blocks are not text.
		let blank = text.trim().is_empty() && matches!(out.last(), None | Some(Inline::Break));
		if !text.is_empty() && !blank {
			out.push(Inline::Text(Segment::new(decode(text), style.clone())));
		}
		text.clear();
	};
	while let Some(start) = rest.find('<') {
		text.push_str(&rest[..start]);
		let tag = &rest[start + 1..];
		let Some(end) = tag.find('>') else {
			text.push_str(&rest[start..]);
			rest = "";
			break;
		};
		let inside = &tag[..end];
		rest = &tag[end + 1..];
		let closing = inside.starts_with('/');
		let name: String = inside
			.trim_start_matches('/')
			.chars()
			.take_while(|c| c.is_ascii_alphanumeric())
			.collect::<String>()
			.to_ascii_lowercase();
		// Neither shown nor text.
		if !closing && (name == "script" || name == "style") {
			let close = format!("</{name}");
			match rest.to_ascii_lowercase().find(&close) {
				Some(at) => {
					rest = &rest[at..];
					continue;
				}
				None => {
					rest = "";
					break;
				}
			}
		}
		if name == "br" || BLOCKS.contains(&name.as_str()) {
			flush(&mut text, &mut out);
			if !matches!(out.last(), None | Some(Inline::Break)) {
				out.push(Inline::Break);
			}
			if name == "li" && !closing {
				out.push(Inline::Verbatim(Segment::new("• ", style.clone())));
			}
		}
	}
	text.push_str(rest);
	flush(&mut text, &mut out);
	while out.last() == Some(&Inline::Break) {
		out.pop();
	}
	out
}

/// Decodes the entities of HTML text.
fn decode(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(start) = rest.find('&') {
		out.push_str(&rest[..start]);
		rest = &rest[start..];
		let entity = rest[1..]
			.find(';')
			.filter(|&end| end <= 10)
			.map(|end| &rest[1..end + 1]);
		let decoded = entity.and_then(|entity| match entity {
			"amp" => Some('&'),
			"lt" => Some('<'),
			"gt" => Some('>'),
			"quot" => Some('"'),
			"apos" => Some('\''),
			"nbsp" => Some('\u{a0}'),
			_ => {
				let number = entity.strip_prefix('#')?;
				let code = match number.strip_prefix(['x', 'X']) {
					Some(hex) => u32::from_str_radix(hex, 16).ok()?,
					None => number.parse().ok()?,
				};
				char::from_u32(code)
			}
		});
		match (entity, decoded) {
			(Some(entity), Some(c)) => {
				out.push(c);
				rest = &rest[entity.len() + 2..];
			}
			_ => {
				out.push('&');
				rest = &rest[1..];
			}
		}
	}
	out.push_str(rest);
	out
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::text::wrap;

	fn text(html: &str) -> Vec<String> {
		wrap(&inline(html, &Style::default()), 80)
			.iter()
			.map(|line| line.iter().map(|s| s.text.as_str()).collect())
			.collect()
	}

	#[test]
	fn tags() {
		assert_eq!(text("<b>a</b> &amp; <i>b</i>"), ["a & b"]);
		assert_eq!(text("<p>a</p><p>b<br>c</p>"), ["a", "b", "c"]);
		assert_eq!(
			text("<nav><ul><li><a href=\"x\">A</a></li><li>B</li></ul></nav>"),
			["• A", "• B"]
		);
		assert_eq!(text("x<script>a < b</script>y<style>p{}</style>"), ["xy"]);
		assert_eq!(
			text("<ul>\n <li>a</li>\n <li>b</li>\n</ul>\n"),
			["• a", "• b"]
		);
	}

	#[test]
	fn entities() {
		assert_eq!(decode("&lt;&#65;&#x42;&bogus; & &"), "<AB&bogus; & &");
	}
}
