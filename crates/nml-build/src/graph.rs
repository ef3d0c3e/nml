//! The graph of the workspace's pages and the references between them.

use std::collections::BTreeMap;
use std::collections::HashMap;

use nml_workspace::Index;
use nml_workspace::Role;
use nml_workspace::wiki::TagKind;
use serde::Serialize;

use crate::BuildError;

/// The pages, and the links between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Graph {
	/// By path.
	pub nodes: Vec<Node>,
	/// By source then target, once each.
	pub edges: Vec<Edge>,
}

/// A page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Node {
	pub path: String,
	pub title: String,
	/// Where it is written, relative to the output directory.
	pub url: String,
	pub tags: Vec<String>,
	pub categories: Vec<String>,
}

/// References from a page to another: to the page, or to something in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edge {
	/// The position of the page that refers, in [`Graph::nodes`].
	pub from: usize,
	/// The position of the page referred to.
	pub to: usize,
	/// How many references.
	pub count: usize,
}

/// The graph of the pages as the index knows them. References a page makes to itself, to
/// libraries, and those that do not resolve are left out, and so are the pages of tags and
/// categories.
pub fn graph(index: &Index) -> Result<Graph, BuildError> {
	let mut filed: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
	for (path, kind, name) in index.tags()? {
		let (tags, categories) = filed.entry(path).or_default();
		match kind {
			TagKind::Tag => tags.push(name),
			TagKind::Category => categories.push(name),
		}
	}
	// Not the pages made for tags and categories: they only list others.
	let generated = format!("{}/", nml_workspace::wiki::GENERATED_DIR);
	let pages: Vec<_> = (index.units()?.into_iter())
		.filter(|unit| unit.role == Role::Page && !unit.path.starts_with(&generated))
		.collect();
	let position: HashMap<i64, usize> = (pages.iter().enumerate())
		.map(|(position, unit)| (unit.id, position))
		.collect();
	let mut counts: BTreeMap<(usize, usize), usize> = BTreeMap::new();
	for (from, unit) in pages.iter().enumerate() {
		for stored in index.uses(unit.id)? {
			let Ok(target) = crate::resolve(index, unit, &stored.target) else {
				continue;
			};
			match position.get(&target.unit.id) {
				Some(&to) if to != from => *counts.entry((from, to)).or_default() += 1,
				_ => {}
			}
		}
	}
	let nodes = (pages.into_iter())
		.map(|unit| {
			let (tags, categories) = filed.remove(&unit.path).unwrap_or_default();
			Node {
				path: unit.path,
				title: unit.title,
				url: unit.output,
				tags,
				categories,
			}
		})
		.collect();
	let edges = (counts.into_iter())
		.map(|((from, to), count)| Edge { from, to, count })
		.collect();
	Ok(Graph { nodes, edges })
}

impl Graph {
	/// The graph in Graphviz's language: pages by title, and an edge's width by how many
	/// references it stands for.
	pub fn dot(&self) -> String {
		let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
		let mut out = String::from("digraph pages {\n\tnode [shape=box];\n");
		for (position, node) in self.nodes.iter().enumerate() {
			out.push_str(&format!(
				"\tn{position} [label={}, tooltip={}, URL={}];\n",
				quote(&node.title),
				quote(&node.path),
				quote(&node.url)
			));
		}
		for edge in &self.edges {
			out.push_str(&format!("\tn{} -> n{}", edge.from, edge.to));
			if edge.count > 1 {
				out.push_str(&format!(" [penwidth={}]", 1 + edge.count.min(4)));
			}
			out.push_str(";\n");
		}
		out.push_str("}\n");
		out
	}
}
