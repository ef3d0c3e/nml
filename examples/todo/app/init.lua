-- A to-do list: a view, actions on its items, a form to add one, and a file it saves to.

local store = require("store")

-- The list is kept in `todos.txt`, which starts as a copy of `todos.sample.txt`.
store.load(app.dir .. "/todos.txt", app.dir .. "/todos.sample.txt")

app.form("new", {
	fields = {
		title = {
			label = "New",
			check = function(value)
				if value:match("^%s*$") then
					return "type what to do"
				end
			end,
			complete = function(prefix)
				return store.titles_starting(prefix)
			end,
		},
	},
	on_submit = function(values)
		store.add(values.title)
		app.set_values("new", { title = false })
		app.refresh("list")
	end,
})

app.view("list", function()
	local items = {}
	for _, item in ipairs(store.items()) do
		table.insert(items, app.el.list_item {
			checkbox = item.done and "checked" or "unchecked",
			data = { id = item.id },
			item.title,
		})
	end
	local open = store.count(false)
	return {
		app.el.heading { level = 1, "To-do" },
		app.el.paragraph { open .. " to do, " .. store.count(true) .. " done" },
		#items > 0 and app.el.list(items) or app.el.paragraph { app.el.italic { "Nothing yet." } },
		app.field("new", "title"),
	}
end)

app.action {
	name = "toggle",
	keys = "x",
	view = "list",
	when = "id",
	desc = "Done, or not",
	run = function(ctx)
		store.toggle(tonumber(ctx.data.id))
		app.refresh("list")
	end,
}

app.action {
	name = "remove",
	keys = "dd",
	view = "list",
	when = "id",
	desc = "Remove",
	run = function(ctx)
		store.remove(tonumber(ctx.data.id))
		app.refresh("list")
	end,
}

app.action {
	name = "clear",
	keys = "C",
	view = "list",
	desc = "Remove the done ones",
	run = function()
		store.clear_done()
		app.refresh("list")
	end,
}
