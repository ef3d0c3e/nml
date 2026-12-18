-- The items, saved to a file: a line each, `[x] title` or `[ ] title`.

local store = {}

local path
local items = {}
local next_id = 1

local function save()
	local file = assert(io.open(path, "w"))
	for _, item in ipairs(items) do
		file:write(item.done and "[x] " or "[ ] ", item.title, "\n")
	end
	file:close()
end

function store.load(file, sample)
	path = file
	items = {}
	local handle = io.open(path, "r") or io.open(sample, "r")
	if not handle then
		return
	end
	for line in handle:lines() do
		local mark, title = line:match("^%[(.)%] (.*)$")
		if title then
			table.insert(items, { id = next_id, title = title, done = mark == "x" })
			next_id = next_id + 1
		end
	end
	handle:close()
end

function store.items()
	return items
end

function store.count(done)
	local count = 0
	for _, item in ipairs(items) do
		if item.done == done then
			count = count + 1
		end
	end
	return count
end

function store.add(title)
	table.insert(items, { id = next_id, title = (title:gsub("^%s+", ""):gsub("%s+$", "")), done = false })
	next_id = next_id + 1
	save()
end

local function index_of(id)
	for index, item in ipairs(items) do
		if item.id == id then
			return index
		end
	end
end

function store.toggle(id)
	local index = index_of(id)
	if index then
		items[index].done = not items[index].done
		save()
	end
end

function store.remove(id)
	local index = index_of(id)
	if index then
		table.remove(items, index)
		save()
	end
end

function store.clear_done()
	for index = #items, 1, -1 do
		if items[index].done then
			table.remove(items, index)
		end
	end
	save()
end

function store.titles_starting(prefix)
	local found = {}
	for _, item in ipairs(items) do
		if item.title:sub(1, #prefix) == prefix then
			table.insert(found, item.title)
		end
	end
	return found
end

return store
