--- Smoke test through the real FFI bridge: load the native library, index a
--- fixture, search it and check the decoded result. This is what fails when a
--- struct in lua/sakuin/ffi.lua drifts from its #[repr(C)] twin in rust/src/ffi.rs.
---
--- Run from anywhere, after `scripts/build.sh lib`:  nvim -l tests/smoke.lua

local root = vim.fn.fnamemodify(debug.getinfo(1, "S").source:sub(2), ":p:h:h")
vim.opt.rtp:prepend(root)

local function wait_for(what, done) assert(vim.wait(10000, done, 20), "timed out waiting for " .. what) end

-- realpath: the engine reports the canonical project root (/tmp is a symlink on macOS).
local tmp = vim.uv.fs_realpath(vim.fn.fnamemodify(vim.fn.tempname(), ":h"))
local project, index_dir = tmp .. "/sakuin-smoke/project", tmp .. "/sakuin-smoke/index"
vim.fn.delete(tmp .. "/sakuin-smoke", "rf")
vim.fn.mkdir(project .. "/src", "p")
local file = assert(io.open(project .. "/src/main.rs", "w"))
file:write("fn main() {\n    let smoke_token = 1;\n}\n")
file:close()

local ffi_mod = require("sakuin.ffi")
ffi_mod.load()
local defaults = require("sakuin.config").defaults
assert(ffi_mod.init(
	project,
	index_dir,
	vim.json.encode({
		max_file_size = defaults.max_file_size,
		ignore_patterns = defaults.ignore_patterns,
		respect_gitignore = defaults.respect_gitignore,
	})
))

-- Indexing event
local event
ffi_mod.set_indexing_callback(function(e) event = e end)
assert(ffi_mod.build_index_async())
wait_for("the index build", function() return event ~= nil and event.status ~= "progress" end)
assert(event.status == "done" and event.done == 1, vim.inspect(event))

-- Stats
local stats = assert(ffi_mod.stats())
assert(stats.num_docs == 1 and stats.project_root == project, vim.inspect(stats))

-- Search message and results
local results, finished, search_err = {}, false, nil
ffi_mod.register_search_callback(1, function(msg_type, batch, err)
	vim.list_extend(results, batch or {})
	search_err = search_err or err
	finished = finished or msg_type ~= "batch"
end)
assert(ffi_mod.search_submit("smoke_token", 1, 0))
wait_for("search results", function() return finished end)
assert(not search_err, search_err)
assert(#results == 1, vim.inspect(results))
local hit = results[1]
assert(hit.path == "src/main.rs" and hit.line == 2 and hit.col == 9, vim.inspect(hit))
assert(hit.snippet == "let smoke_token = 1;", vim.inspect(hit))
assert(vim.deep_equal(hit.positions, { 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15 }), vim.inspect(hit))

ffi_mod.shutdown()
vim.fn.delete(tmp .. "/sakuin-smoke", "rf")

-- A missing program is a failed step, not a thrown error (install fallback relies on it).
local ok, err = require("sakuin.proc").drive_sync(function(run)
	local result = run({ "sakuin-no-such-program" })
	return result.code == 0, result.stderr
end)
assert(ok == false and err ~= "", "missing program: " .. vim.inspect({ ok, err }))

print("smoke: ok")
