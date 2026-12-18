//! `nml search` and `nml pages` in a child process.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// A temporary workspace, removed when dropped.
struct Workspace(PathBuf);

impl Drop for Workspace {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

impl Workspace {
	fn new(name: &str, files: &[(&str, &str)]) -> Self {
		let dir = std::env::temp_dir().join(format!("nml-cli-{name}-{}", std::process::id()));
		let _ = fs::remove_dir_all(&dir);
		for (path, content) in files {
			let path = dir.join(path);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}
		Self(dir)
	}

	/// Runs `nml` with `args` in the workspace: whether it succeeded, and its output.
	fn run(&self, args: &[&str]) -> (bool, String) {
		let output = Command::new(env!("CARGO_BIN_EXE_nml"))
			.args(args)
			.current_dir(&self.0)
			.output()
			.unwrap();
		(
			output.status.success(),
			String::from_utf8(output.stdout).unwrap(),
		)
	}
}

fn workspace(name: &str) -> Workspace {
	Workspace::new(
		name,
		&[
			("nml.toml", ""),
			(
				"rust.nml",
				":export wiki.tags = rust, parsing\n:export wiki.category = languages/rust\n# Rust\nIntro.\n\n## Borrowing\nThe borrow checker.\n",
			),
			("notes/c.nml", "# C\nPointers and the checker of types.\n"),
		],
	)
}

#[test]
fn search() {
	let workspace = workspace("search");
	let (found, output) = workspace.run(&["search", "borrow", "check"]);
	assert!(found);
	assert_eq!(
		output,
		"rust.nml:6:1: Rust › Borrowing: The borrow checker.\n"
	);

	let (found, output) = workspace.run(&["search", "--json", "checker"]);
	assert!(found);
	let hits: serde_json::Value = serde_json::from_str(&output).unwrap();
	let hits = hits.as_array().unwrap();
	assert_eq!(hits.len(), 2);
	let rust = hits.iter().find(|hit| hit["page"] == "rust.nml").unwrap();
	assert_eq!(rust["url"], "rust.html#borrowing");
	assert_eq!(rust["line"], 6);
	assert_eq!(rust["title"], "Borrowing");
	assert_eq!(rust["pageTitle"], "Rust");

	// Nothing found: it fails, as grep does.
	let (found, output) = workspace.run(&["search", "nowhere"]);
	assert!(!found);
	assert_eq!(output, "");
}

#[test]
fn pages() {
	let workspace = workspace("pages");
	let (ok, output) = workspace.run(&["pages"]);
	assert!(ok);
	assert_eq!(
		output,
		"notes/c.nml\tC\t\t\nrust.nml\tRust\t#rust #parsing\tlanguages/rust\n"
	);
	let (ok, output) = workspace.run(&["pages", "--json"]);
	assert!(ok);
	let pages: serde_json::Value = serde_json::from_str(&output).unwrap();
	assert_eq!(
		pages[1],
		serde_json::json!({
			"path": "rust.nml",
			"name": "rust",
			"title": "Rust",
			"url": "rust.html",
			"tags": ["rust", "parsing"],
			"categories": ["languages/rust"],
		})
	);
}

#[test]
fn graph() {
	let workspace = Workspace::new(
		"graph",
		&[
			("nml.toml", ""),
			("a.nml", "# A\nSee [[b#]] and [[b#]].\n"),
			("b.nml", "# B\n"),
		],
	);
	let (ok, output) = workspace.run(&["graph"]);
	assert!(ok);
	assert_eq!(output, "a.nml -> b.nml\t2\n");
	let (ok, output) = workspace.run(&["graph", "--json"]);
	assert!(ok);
	let graph: serde_json::Value = serde_json::from_str(&output).unwrap();
	assert_eq!(
		graph["edges"],
		serde_json::json!([{ "from": 0, "to": 1, "count": 2 }])
	);
	assert_eq!(graph["nodes"][1]["title"], "B");
	let (ok, output) = workspace.run(&["graph", "--dot"]);
	assert!(ok);
	assert!(output.starts_with("digraph pages {"), "{output}");
	// One format at a time.
	assert!(!workspace.run(&["graph", "--dot", "--json"]).0);
}
