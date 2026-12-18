// Draws the graph of an NML site's pages, from the data the build writes, `nml-graph.json`.
//
// Every element with the class `nml-graph` becomes a drawing of the whole graph; with the
// attribute `data-local`, of the page's neighbours only (`data-depth`, 1 by default, says how
// far). Pages are coloured by their first category, and can be filtered by tag. A page links
// to itself; hovering one shows its links; the wheel zooms and dragging pans.
(() => {
	"use strict";

	const script = document.currentScript;
	const root = script ? script.dataset.root || "" : "";
	const SVG = "http://www.w3.org/2000/svg";

	let loading = null;
	const load = () => {
		loading ??= fetch(root + "nml-graph.json").then((response) => {
			if (!response.ok) throw new Error(response.statusText);
			return response.json();
		});
		return loading;
	};

	/** The path of this page in the output directory, as the graph's `url`. */
	const current = () => {
		const base = new URL(root || "./", location.href).pathname;
		let path = decodeURIComponent(location.pathname);
		if (path.endsWith("/")) path += "index.html";
		return path.startsWith(base) ? path.slice(base.length) : path;
	};

	/** The pages within `depth` links of `start`, either way. */
	const neighbourhood = (graph, start, depth) => {
		const near = new Set([start]);
		let frontier = [start];
		for (let step = 0; step < depth; step++) {
			const next = [];
			for (const edge of graph.edges) {
				for (const [a, b] of [[edge.from, edge.to], [edge.to, edge.from]]) {
					if (frontier.includes(a) && !near.has(b)) {
						near.add(b);
						next.push(b);
					}
				}
			}
			frontier = next;
		}
		return near;
	};

	/**
	 * Places the nodes: Fruchterman and Reingold's forces, from a spiral, so that the same
	 * graph is always drawn the same way.
	 */
	const layout = (count, edges) => {
		const nodes = [];
		for (let i = 0; i < count; i++) {
			const angle = i * 2.399963;
			const radius = 10 * Math.sqrt(i + 1);
			nodes.push({ x: radius * Math.cos(angle), y: radius * Math.sin(angle), dx: 0, dy: 0 });
		}
		if (count < 2) return nodes;
		const k = 40;
		const rounds = Math.max(60, Math.min(300, Math.floor(3e7 / (count * count))));
		let temperature = 10 * Math.sqrt(count);
		for (let round = 0; round < rounds; round++) {
			for (const node of nodes) node.dx = node.dy = 0;
			for (let i = 0; i < count; i++) {
				for (let j = i + 1; j < count; j++) {
					const a = nodes[i];
					const b = nodes[j];
					let x = a.x - b.x;
					let y = a.y - b.y;
					const distance = Math.max(0.01, Math.hypot(x, y));
					// Far apart, pages do not push each other: those that link nowhere stay near.
					if (distance > 3 * k) continue;
					const force = (k * k) / distance;
					x = (x / distance) * force;
					y = (y / distance) * force;
					a.dx += x;
					a.dy += y;
					b.dx -= x;
					b.dy -= y;
				}
			}
			for (const edge of edges) {
				const a = nodes[edge.from];
				const b = nodes[edge.to];
				const x = a.x - b.x;
				const y = a.y - b.y;
				const distance = Math.max(0.01, Math.hypot(x, y));
				const force = (distance * distance) / k;
				a.dx -= (x / distance) * force;
				a.dy -= (y / distance) * force;
				b.dx += (x / distance) * force;
				b.dy += (y / distance) * force;
			}
			for (const node of nodes) {
				// A pull to the centre keeps the pages that link nowhere near the others.
				node.dx -= node.x * 0.05;
				node.dy -= node.y * 0.05;
				const length = Math.max(0.01, Math.hypot(node.dx, node.dy));
				const step = Math.min(length, temperature);
				node.x += (node.dx / length) * step;
				node.y += (node.dy / length) * step;
			}
			temperature *= 0.97;
		}
		return nodes;
	};

	const element = (name, attributes = {}) => {
		const created = document.createElementNS(SVG, name);
		for (const [key, value] of Object.entries(attributes)) created.setAttribute(key, value);
		return created;
	};

	/** Draws `graph` in `container`: all of it, or the neighbours of this page. */
	const draw = (container, graph) => {
		const here = graph.nodes.findIndex((node) => node.url === current());
		let keep = graph.nodes.map((_, i) => i);
		if (container.hasAttribute("data-local")) {
			if (here < 0) {
				container.replaceChildren();
				return;
			}
			const depth = Number(container.dataset.depth) || 1;
			keep = [...neighbourhood(graph, here, depth)].sort((a, b) => a - b);
		}
		const position = new Map(keep.map((node, i) => [node, i]));
		const nodes = keep.map((i) => ({ ...graph.nodes[i], index: i }));
		const edges = graph.edges
			.filter((edge) => position.has(edge.from) && position.has(edge.to))
			.map((edge) => ({ ...edge, from: position.get(edge.from), to: position.get(edge.to) }));
		const svg = element("svg", { class: "nml-graph-drawing", role: "img" });
		svg.setAttribute("aria-label", "The pages and the links between them");
		// In the page first, to know its size: the layout fills it, so that text keeps its size.
		container.replaceChildren(svg);
		const width = svg.clientWidth || 600;
		const height = svg.clientHeight || 400;
		const margin = 40;
		const places = layout(nodes.length, edges);
		{
			const xs = places.map((p) => p.x);
			const ys = places.map((p) => p.y);
			const [left, top] = [Math.min(...xs), Math.min(...ys)];
			const spanX = Math.max(...xs) - left || 1;
			const spanY = Math.max(...ys) - top || 1;
			const scale = Math.min((width - 2 * margin) / spanX, (height - 2 * margin) / spanY);
			const [offsetX, offsetY] = [(width - spanX * scale) / 2, (height - spanY * scale) / 2];
			for (const place of places) {
				place.x = offsetX + (place.x - left) * scale;
				place.y = offsetY + (place.y - top) * scale;
			}
		}

		// Colours: by the first part of the first category.
		const groups = [...new Set(nodes.map((node) => (node.categories[0] || "").split("/")[0]))]
			.filter(Boolean)
			.sort();
		const colour = (node) => {
			const group = (node.categories[0] || "").split("/")[0];
			const index = groups.indexOf(group);
			return index < 0 ? "var(--nml-muted, #888)" : `hsl(${(index * 137.5) % 360} 60% 50%)`;
		};
		const degree = nodes.map(() => 0);
		for (const edge of edges) {
			degree[edge.from]++;
			degree[edge.to]++;
		}

		const lines = element("g", { class: "nml-graph-edges" });
		const marks = element("g", { class: "nml-graph-nodes" });
		svg.append(lines, marks);
		const edgeLines = edges.map((edge) => {
			const a = places[edge.from];
			const b = places[edge.to];
			const line = element("line", {
				x1: a.x, y1: a.y, x2: b.x, y2: b.y,
				"stroke-width": Math.min(4, 0.75 + 0.5 * edge.count),
			});
			lines.append(line);
			return line;
		});
		const labels = container.hasAttribute("data-local") || nodes.length <= 60;
		const nodeMarks = nodes.map((node, i) => {
			const link = element("a", { href: root + node.url, class: "nml-graph-node" });
			if (node.index === here) link.classList.add("current");
			const title = element("title");
			title.textContent = node.title;
			const radius = 3 + Math.sqrt(degree[i]) * 1.5;
			const circle = element("circle", { cx: places[i].x, cy: places[i].y, r: radius, fill: colour(node) });
			link.append(title, circle);
			if (labels) {
				const text = element("text", { x: places[i].x, y: places[i].y - radius - 3 });
				text.textContent = node.title;
				link.append(text);
			}
			marks.append(link);
			return link;
		});

		// Hovering a page: it, its links and the pages at their ends stand out.
		const highlight = (i) => {
			svg.classList.toggle("focused", i !== null);
			const near = new Set([i]);
			edges.forEach((edge, e) => {
				const touches = edge.from === i || edge.to === i;
				edgeLines[e].classList.toggle("near", touches);
				if (touches) near.add(edge.from).add(edge.to);
			});
			nodeMarks.forEach((mark, n) => mark.classList.toggle("near", near.has(n)));
		};
		nodeMarks.forEach((mark, i) => {
			mark.addEventListener("mouseenter", () => highlight(i));
			mark.addEventListener("mouseleave", () => highlight(null));
			mark.addEventListener("focus", () => highlight(i));
			mark.addEventListener("blur", () => highlight(null));
		});

		// The view: every page, then zoomed with the wheel and panned by dragging.
		let view = { x: 0, y: 0, width, height };
		const show = () => svg.setAttribute("viewBox", `${view.x} ${view.y} ${view.width} ${view.height}`);
		show();
		svg.addEventListener("wheel", (event) => {
			event.preventDefault();
			const box = svg.getBoundingClientRect();
			const scale = event.deltaY > 0 ? 1.15 : 1 / 1.15;
			const px = view.x + ((event.clientX - box.left) / box.width) * view.width;
			const py = view.y + ((event.clientY - box.top) / box.height) * view.height;
			view = {
				x: px - (px - view.x) * scale,
				y: py - (py - view.y) * scale,
				width: view.width * scale,
				height: view.height * scale,
			};
			show();
		}, { passive: false });
		let drag = null;
		svg.addEventListener("pointerdown", (event) => {
			if (event.target.closest("a")) return;
			drag = { x: event.clientX, y: event.clientY, view: { ...view } };
			svg.setPointerCapture(event.pointerId);
		});
		svg.addEventListener("pointermove", (event) => {
			if (!drag) return;
			const box = svg.getBoundingClientRect();
			view.x = drag.view.x - ((event.clientX - drag.x) / box.width) * view.width;
			view.y = drag.view.y - ((event.clientY - drag.y) / box.height) * view.height;
			show();
		});
		svg.addEventListener("pointerup", () => (drag = null));

		const parts = [svg];
		// The tags, to show only the pages that have one.
		const tags = [...new Set(nodes.flatMap((node) => node.tags))].sort();
		const legend = document.createElement("div");
		legend.className = "nml-graph-legend";
		if (tags.length > 0) {
			const select = document.createElement("select");
			select.setAttribute("aria-label", "Show the pages with a tag");
			select.append(new Option("All tags", ""), ...tags.map((tag) => new Option("#" + tag, tag)));
			select.addEventListener("change", () => {
				nodeMarks.forEach((mark, i) =>
					mark.classList.toggle("dimmed", select.value !== "" && !nodes[i].tags.includes(select.value)));
				edgeLines.forEach((line, e) => {
					const edge = edges[e];
					const shown = (n) => select.value === "" || nodes[n].tags.includes(select.value);
					line.classList.toggle("dimmed", !(shown(edge.from) && shown(edge.to)));
				});
			});
			legend.append(select);
		}
		for (const group of groups) {
			const item = document.createElement("span");
			const swatch = document.createElement("span");
			swatch.className = "nml-graph-swatch";
			swatch.style.background = colour({ categories: [group] });
			item.append(swatch, group);
			legend.append(item);
		}
		if (legend.childElementCount > 0) parts.push(legend);
		container.replaceChildren(...parts);
	};

	const start = () => {
		const containers = document.querySelectorAll(".nml-graph");
		if (containers.length === 0) return;
		load()
			.then((graph) => containers.forEach((container) => draw(container, graph)))
			.catch((error) => {
				for (const container of containers) {
					container.textContent = `The graph cannot be read: ${error.message || error}`;
				}
			});
	};

	if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", start);
	else start();
})();
