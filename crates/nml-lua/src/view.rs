//! Views: documents an app builds in Lua with `nml.element`'s builder, in its own Lua state,
//! and the server lowers into a document.

use std::sync::Arc;

use mlua::Lua;
use mlua::Table;
use mlua::Value;
use nml_lang::Compiled;
use nml_lang::Language;
use nml_lang::Resolver;
use nml_source::Source;
use nml_source::Token;
use nml_source::Url;

use crate::elements::Element;

/// The content of a view: elements and text, built in an app's Lua state, and sent to the
/// server to be lowered.
#[derive(Debug, Clone, Default)]
pub struct Nodes(Vec<Element>);

impl Nodes {
	/// The content of a Lua value: text, an element, or a list of them.
	pub fn from_lua(value: Value) -> mlua::Result<Self> {
		crate::elements::nodes(value).map(Self)
	}

	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

/// Puts the builder of elements in an app's table: `element(kind, spec)` and `parse(text)`,
/// as `nml.element` and `nml.parse`.
pub fn register_builder(lua: &Lua, table: &Table) -> mlua::Result<()> {
	crate::api::register(
		lua,
		table,
		&[crate::elements::ELEMENT, crate::elements::PARSE],
	)
}

/// Lowers a view into a document, as a page with no source of its own: `location` names it,
/// such as `nml-app://mail/inbox`. Its markup (`parse`) is parsed with `language`.
pub fn compile_view(
	language: &Language,
	location: Url,
	nodes: &Nodes,
	resolver: Arc<dyn Resolver>,
) -> Compiled {
	let source = Arc::new(Source::new(location, String::new(), 0));
	let token = Token::new(source.clone(), 0..0);
	let path = source.location().to_string();
	nml_lang::compile_with(language, source, &path, resolver, |lower| {
		crate::elements::lower(lower, &nodes.0, &token);
	})
}

#[cfg(test)]
mod tests {
	use nml_document::ElementKind;

	use super::*;

	fn assert_send<T: Send + 'static>() {}

	#[test]
	fn views_are_built_in_one_state_and_lowered_elsewhere() {
		assert_send::<Nodes>();
		let lua = Lua::new();
		let app = lua.create_table().unwrap();
		register_builder(&lua, &app).unwrap();
		lua.globals().set("app", app).unwrap();
		let value: Value = lua
			.load(
				r#"return {
					app.element("heading", { level = 1, "Inbox" }),
					app.element("list", {
						app.element("list_item", { data = { uid = 7 }, app.element("bold", { "Ann" }), " Hello" }),
					}),
					app.parse("**markup** too"),
				}"#,
			)
			.eval()
			.unwrap();
		let nodes = Nodes::from_lua(value).unwrap();
		let compiled = compile_view(
			&nml_lang::Language::builtin(),
			Url::parse("nml-app://mail/inbox").unwrap(),
			&nodes,
			Arc::new(nml_lang::MemoryResolver::default()),
		);
		assert!(
			compiled.diagnostics.is_empty(),
			"{:?}",
			compiled.diagnostics
		);
		let document = compiled.unit.document;
		let item = (document.descendants(document.root()))
			.find(|(_, element)| matches!(element.kind, ElementKind::ListItem { .. }))
			.unwrap();
		assert_eq!(
			item.1.attributes.data,
			[("uid".to_string(), "7".to_string())]
		);
		let bold = (document.descendants(document.root()))
			.filter(|(_, element)| matches!(element.kind, ElementKind::Style(_)))
			.count();
		assert_eq!(bold, 2);
	}
}
