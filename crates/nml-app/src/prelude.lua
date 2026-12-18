-- The part of the `app` table written in Lua: tasks, and waiting in them.

local app = ...

--- Runs a function as a task: a coroutine that can wait (`app.sleep`) without blocking
--- the app. Its errors are reported as the app's errors.
function app.spawn(fn, ...)
	local task = coroutine.create(fn)
	app.resume(task, ...)
	return task
end

--- Resumes a task where it waits, with values for what it waits for.
function app.resume(task, ...)
	local ok, err = coroutine.resume(task, ...)
	if not ok then
		error(debug.traceback(task, err), 0)
	end
end

--- Waits in a task for a number of milliseconds; the rest of the app runs meanwhile.
function app.sleep(ms)
	local task, main = coroutine.running()
	if main then
		error("app.sleep waits in a task: run it with app.spawn", 2)
	end
	app.timer(ms, function()
		app.resume(task)
	end)
	return coroutine.yield()
end

-- What apps print goes to the log.
function print(...)
	local parts = table.pack(...)
	for i = 1, parts.n do
		parts[i] = tostring(parts[i])
	end
	app.log(table.concat(parts, "\t", 1, parts.n))
end

--- Elements by kind: `app.el.bold { "text" }` is `app.element("bold", { "text" })`.
app.el = setmetatable({}, {
	__index = function(builders, kind)
		local builder = function(spec)
			return app.element(kind, spec or {})
		end
		rawset(builders, kind, builder)
		return builder
	end,
})

-- Forms: their values live here, by form, as text; fields show them in views.

local forms = {}

local function form_of(name, level)
	local form = forms[name]
	if not form then
		error("no form " .. tostring(name) .. ": app.form declares one", (level or 2) + 1)
	end
	return form
end

local function field_spec(form, name)
	return (form.spec.fields or {})[name] or {}
end

--- Declares a form: `{ fields = { name = { label, multiline, check, complete } }, values,
--- on_change, on_submit }`. Declaring it again keeps the values typed.
function app.form(name, spec)
	spec = spec or {}
	local form = forms[name] or { values = {} }
	form.spec = spec
	for field, value in pairs(spec.values or {}) do
		if form.values[field] == nil then
			form.values[field] = tostring(value)
		end
	end
	forms[name] = form
end

--- A field of a form, for a view: it shows the field's value, which the editor edits there.
function app.field(form_name, name, options)
	local form = form_of(form_name)
	local spec = field_spec(form, name)
	options = options or {}
	local multiline = options.multiline
	if multiline == nil then
		multiline = spec.multiline or false
	end
	return app.element("field", {
		form = form_name,
		name = name,
		label = options.label or spec.label,
		multiline = multiline,
		value = form.values[name] or "",
		data = options.data,
		classes = options.classes,
	})
end

--- The values of a form, by field: a copy.
function app.values(form_name)
	local copy = {}
	for name, value in pairs(form_of(form_name).values) do
		copy[name] = value
	end
	return copy
end

--- Sets values of a form, such as a reply's `to` and `subject`: `false` empties a field.
function app.set_values(form_name, values)
	local form = form_of(form_name)
	for name, value in pairs(values) do
		form.values[name] = value ~= false and tostring(value) or nil
	end
end

--- The editor changed a field: its `on_change` runs, and its `check`, whose message is
--- answered.
function app._field(form_name, name, value)
	local form = form_of(form_name)
	form.values[name] = value
	if form.spec.on_change then
		form.spec.on_change(name, value, app.values(form_name))
	end
	local check = field_spec(form, name).check
	if check then
		return check(value, app.values(form_name))
	end
end

--- Completions of a field, for what is typed in it.
function app._complete(form_name, name, prefix)
	local complete = field_spec(form_of(form_name), name).complete
	if not complete then
		return {}
	end
	return complete(prefix, app.values(form_name)) or {}
end

--- Submits a form: every field is checked, then its `on_submit` runs with its values. A
--- field's message stops it, and is answered.
function app._submit(form_name)
	local form = form_of(form_name)
	local names = {}
	for name in pairs(form.spec.fields or {}) do
		table.insert(names, name)
	end
	table.sort(names)
	for _, name in ipairs(names) do
		local check = field_spec(form, name).check
		local message = check and check(form.values[name] or "", app.values(form_name))
		if message then
			return name .. ": " .. message
		end
	end
	if not form.spec.on_submit then
		error("the form " .. form_name .. " has no on_submit", 0)
	end
	form.spec.on_submit(app.values(form_name))
end
