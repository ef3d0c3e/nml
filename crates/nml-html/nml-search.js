// Searches the pages of an NML site, from the index the build writes, `nml-search.json`.
//
// Every element with the class `nml-search` becomes a search box. Without one, `/` opens a
// search dialog. A section matches if each word typed starts one of its words, in its text,
// its heading, or its page's title, tags and categories; headings, then pages', weigh more.
// Case and accents do not count. `#tag` keeps the pages with a tag that starts so, and
// `category:path` those in a category that starts so; with only those, the first section of
// each page matches.
(() => {
	"use strict";

	const script = document.currentScript;
	const root = script ? script.dataset.root || "" : "";
	const LIMIT = 20;

	/** The words of a text: `[start, end, normalized]`, in order. */
	const words = (text) => {
		const found = [];
		for (const match of text.matchAll(/[\p{L}\p{N}]+/gu)) {
			found.push([match.index, match.index + match[0].length, normalize(match[0])]);
		}
		return found;
	};

	const normalize = (word) => word.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();

	/** A name as filters compare it: words joined by `-`, part by part for a category. */
	const slug = (name) =>
		name
			.split("/")
			.map((part) => normalize(part).replace(/[^\p{L}\p{N}]+/gu, "-").replace(/^-+|-+$/g, ""))
			.join("/");

	const escape = (text) =>
		text.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);

	/** The index, loaded once, with the words of each section. */
	let loading = null;
	const load = () => {
		loading ??= fetch(root + "nml-search.json")
			.then((response) => {
				if (!response.ok) throw new Error(response.statusText);
				return response.json();
			})
			.then((index) => {
				const pages = index.pages.map((page) => {
					const tags = page.tags || [];
					const categories = page.categories || [];
					const filed = [page.title, ...tags, ...categories].join(" ");
					return {
						...page,
						words: new Set(words(filed).map((w) => w[2])),
						filed: [
							...tags.map((tag) => ["tag", slug(tag)]),
							...categories.map((category) => ["category", slug(category)]),
						],
					};
				});
				const sections = index.sections.map(([page, title, anchor, text]) => ({
					page: pages[page],
					title,
					anchor,
					text,
					heading: new Set(words(title).map((w) => w[2])),
					words: words(text),
				}));
				return sections;
			});
		return loading;
	};

	/** How well a section matches the query's words, or 0. */
	const score = (section, query) => {
		let total = 0;
		for (const word of query) {
			const starts = (set) => {
				for (const other of set) if (other.startsWith(word)) return true;
				return false;
			};
			let points = 0;
			if (starts(section.heading)) points += 8;
			if (starts(section.page.words)) points += 4;
			if (section.words.some((w) => w[2].startsWith(word))) points += 1;
			if (points === 0) return 0;
			total += points;
		}
		return total;
	};

	/** The text around the matches, where most of the query's words are, marked. */
	const snippet = (section, query) => {
		const all = section.words;
		if (all.length === 0) return "";
		const SPAN = 24;
		const matches = (w) => query.some((word) => w[2].startsWith(word));
		// The word that starts the span with the most different words of the query.
		let best = 0;
		let most = -1;
		for (let i = 0; i < all.length; i++) {
			if (!matches(all[i])) continue;
			const span = all.slice(i, i + SPAN);
			const found = query.filter((word) => span.some((w) => w[2].startsWith(word))).length;
			if (found > most) {
				most = found;
				best = i;
			}
			if (found === query.length) break;
		}
		const from = Math.max(0, best - 6);
		const to = Math.min(all.length, from + SPAN);
		const text = section.text;
		let html = from > 0 ? "…" : "";
		let at = all[from][0];
		for (const w of all.slice(from, to)) {
			html += escape(text.slice(at, w[0]));
			const word = escape(text.slice(w[0], w[1]));
			html += matches(w) ? `<mark>${word}</mark>` : word;
			at = w[1];
		}
		html += to < all.length ? escape(text.slice(at, all[to - 1][1])) + "…" : escape(text.slice(at));
		return html;
	};

	/** The words of a query, and its filters: `[kind, start]`. */
	const parse = (text) => {
		const filters = [];
		const rest = [];
		for (const token of text.split(/\s+/)) {
			const [kind, name] = token.startsWith("#")
				? ["tag", token.slice(1)]
				: token.startsWith("category:")
					? ["category", token.slice("category:".length)]
					: [null, token];
			if (kind === null) rest.push(token);
			else if (slug(name) !== "") filters.push([kind, slug(name)]);
		}
		return { query: words(rest.join(" ")).map((w) => w[2]), filters };
	};

	const search = (sections, text) => {
		const { query, filters } = parse(text);
		const kept = (page) =>
			filters.every(([kind, start]) =>
				page.filed.some(([other, name]) => other === kind && name.startsWith(start)),
			);
		if (query.length === 0) {
			if (filters.length === 0) return [];
			// The first section of each page the filters keep.
			const seen = new Set();
			return sections
				.filter((section) => !seen.has(section.page) && seen.add(section.page) && kept(section.page))
				.slice(0, LIMIT)
				.map((section) => ({ section, snippet: escape(section.text.slice(0, 160)) }));
		}
		return sections
			.map((section, order) => ({ section, order, score: score(section, query) }))
			.filter((hit) => hit.score > 0 && kept(hit.section.page))
			.sort((a, b) => b.score - a.score || a.order - b.order)
			.slice(0, LIMIT)
			.map((hit) => ({ section: hit.section, snippet: snippet(hit.section, query) }));
	};

	/** Makes `container` a search box: an input, and the list of results under it. */
	const box = (container) => {
		const input = document.createElement("input");
		input.type = "search";
		input.placeholder = "Search";
		input.setAttribute("aria-label", "Search the pages");
		input.autocomplete = "off";
		const list = document.createElement("ol");
		list.className = "nml-search-results";
		list.hidden = true;
		container.replaceChildren(input, list);
		let active = -1;

		const select = (index) => {
			const items = list.children;
			if (items.length === 0) return;
			active = (index + items.length) % items.length;
			for (let i = 0; i < items.length; i++) items[i].classList.toggle("active", i === active);
			items[active].scrollIntoView({ block: "nearest" });
		};

		const update = async () => {
			const text = input.value;
			let hits;
			try {
				hits = search(await load(), text);
			} catch (error) {
				list.innerHTML = `<li class="nml-search-empty">The search index cannot be read: ${escape(String(error.message || error))}</li>`;
				list.hidden = false;
				return;
			}
			// A later input answered already.
			if (input.value !== text) return;
			active = -1;
			list.replaceChildren(
				...hits.map(({ section, snippet }) => {
					const item = document.createElement("li");
					const link = document.createElement("a");
					link.href = root + section.page.url + (section.anchor ? "#" + section.anchor : "");
					const where = section.title && section.title !== section.page.title
						? `${section.page.title} › ${section.title}`
						: section.page.title;
					link.innerHTML = `<span class="nml-search-title">${escape(where)}</span>` +
						(snippet ? `<span class="nml-search-snippet">${snippet}</span>` : "");
					item.append(link);
					return item;
				}),
			);
			if (hits.length === 0 && text.trim()) {
				list.innerHTML = '<li class="nml-search-empty">Nothing found</li>';
			}
			list.hidden = !text.trim();
		};

		input.addEventListener("focus", () => load().catch(() => {}));
		input.addEventListener("input", update);
		input.addEventListener("keydown", (event) => {
			if (event.key === "ArrowDown") {
				select(active + 1);
				event.preventDefault();
			} else if (event.key === "ArrowUp") {
				select(active - 1);
				event.preventDefault();
			} else if (event.key === "Enter") {
				const link = list.children[Math.max(active, 0)]?.querySelector("a");
				if (link) link.click();
				event.preventDefault();
			} else if (event.key === "Escape") {
				input.value = "";
				list.hidden = true;
				container.dispatchEvent(new Event("nml-search-close"));
			}
		});
		return input;
	};

	const start = () => {
		const containers = [...document.querySelectorAll(".nml-search")];
		let inputs = containers.map(box);
		let dialog = null;
		if (inputs.length === 0) {
			dialog = document.createElement("dialog");
			dialog.className = "nml-search-dialog";
			const container = document.createElement("div");
			container.className = "nml-search";
			dialog.append(container);
			document.body.append(dialog);
			inputs = [box(container)];
			container.addEventListener("nml-search-close", () => dialog.close());
			dialog.addEventListener("click", (event) => {
				if (event.target === dialog) dialog.close();
			});
		}
		document.addEventListener("keydown", (event) => {
			const target = event.target;
			const typing = target instanceof HTMLElement &&
				(target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName));
			if (event.key !== "/" || typing || event.ctrlKey || event.metaKey || event.altKey) return;
			event.preventDefault();
			if (dialog && !dialog.open) dialog.showModal();
			inputs[0].focus();
			inputs[0].select();
		});
	};

	if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
	else start();
})();
