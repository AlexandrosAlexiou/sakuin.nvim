local M = {}

--- Why the engine did not start, for the search preflight. Automatic starts
--- (startup, :cd) do not notify: a second Neovim in the same project, such as
--- the editor git opens for a commit message, cannot take the index lock and
--- should not be greeted with an error.
---@type string|nil
M.init_error = nil

local function start_watcher_if_enabled(ffi_mod, config)
	if not config.watch then return end
	vim.schedule(function()
		if not ffi_mod.is_loaded() then return end -- shut down in the meantime
		local ok, err = ffi_mod.start_watcher()
		if not ok then
			vim.notify(
				"[sakuin] File watcher did not start, so the index will not follow edits: " .. (err or "unknown error"),
				vim.log.levels.WARN
			)
		end
	end)
end

---@param config table
---@return string
local function build_rust_config(config)
	return vim.json.encode({
		max_file_size = config.max_file_size,
		ignore_patterns = config.ignore_patterns,
		include_patterns = config.include_patterns,
		include_extensions = config.include_extensions,
		respect_gitignore = config.respect_gitignore,
		log_level = config.log_level,
		log_file = config.log_file,
	})
end

---@param ffi_mod table
---@param label string
---@param mode "build"|"update"
---@param on_done? fun()
local function watch_indexing(ffi_mod, label, mode, on_done)
	local progress = require("sakuin.progress")
	local finished = false

	progress.start(label)

	ffi_mod.set_indexing_callback(function(event)
		if finished then return end
		if event.status == "progress" then return end

		finished = true
		ffi_mod.set_indexing_callback(nil)

		if event.status == "done" then
			local msg
			if mode == "update" then
				local n = event.done or 0
				msg = n == 0 and "Index up to date" or string.format("%d file%s synced", n, n == 1 and "" or "s")
			else
				local stats = ffi_mod.stats()
				msg = stats and string.format("%d files indexed", stats.num_docs) or "complete"
			end
			progress.done(msg)
			if on_done then on_done() end
		else
			progress.fail(label, event.error or "unknown error")
		end
	end)
end

---@param ffi_mod table
---@param config table
local function run_startup_sync(ffi_mod, config)
	-- setup() may run more than once; the sync already in flight covers this one.
	if require("sakuin.progress").is_indexing then return end
	if config.update_on_start and ffi_mod.update_index_async() then
		watch_indexing(ffi_mod, "Syncing", "update", function() start_watcher_if_enabled(ffi_mod, config) end)
	else
		start_watcher_if_enabled(ffi_mod, config)
	end
end

---@param config table
---@param on_ready fun(ffi_mod: table|nil)
---@param quiet? boolean keep an init failure in M.init_error instead of notifying
local function init_engine_async(config, on_ready, quiet)
	local ffi_mod = require("sakuin.ffi")

	if ffi_mod.is_loaded() then
		-- Loaded binary is stale (e.g. :Lazy update without restart). Can't hot-swap a
		-- dlopen'd lib, so install the right version for next start and ask to restart.
		if not require("sakuin.binary").is_current() then
			require("sakuin.install").ensure_binary({}, function() end)
			vim.notify(
				"[sakuin] native binary is out of date — restart Neovim to load the updated version",
				vim.log.levels.WARN,
				{ title = "sakuin" }
			)
		end
		on_ready(ffi_mod)
		return
	end

	require("sakuin.install").ensure_binary({}, function(ok)
		if not ok then
			on_ready(nil)
			return
		end

		local load_ok, load_err = pcall(ffi_mod.load)
		if not load_ok then
			vim.notify("[sakuin] Failed to load native library: " .. tostring(load_err), vim.log.levels.ERROR)
			on_ready(nil)
			return
		end

		local root = vim.fn.getcwd()
		local index_dir = require("sakuin.paths").index_dir(root)
		local init_ok, init_err = ffi_mod.init(root, index_dir, build_rust_config(config))
		M.init_error = not init_ok and (init_err or "unknown error") or nil
		if not init_ok then
			if not quiet then vim.notify("[sakuin] Failed to initialize: " .. M.init_error, vim.log.levels.ERROR) end
			on_ready(nil)
			return
		end

		on_ready(ffi_mod)
	end)
end

--- Shut down the current engine and reinitialize for a new working directory.
--- If the new cwd has an existing index, runs an incremental update + starts watcher.
--- Otherwise the engine stops (user must :SakuinBuild there first).
---@param config table
local function reinit_engine(config)
	local ffi_mod = require("sakuin.ffi")
	if not ffi_mod.is_loaded() then return end

	local root = vim.fn.getcwd()
	local index_dir = require("sakuin.paths").index_dir(root)

	-- Checked before reinit, which creates the index directory.
	if vim.fn.isdirectory(index_dir) == 0 then
		ffi_mod.shutdown()
		return
	end

	local ok, reinit_err = ffi_mod.reinit(root, index_dir, build_rust_config(config))
	M.init_error = not ok and (reinit_err or "unknown error") or nil
	if not ok then return end

	run_startup_sync(ffi_mod, config)
end

-- Skips if the project has no index yet (user must :SakuinBuild first).
---@param config table
local function deferred_startup(config)
	M.init_error = nil
	local index_dir = require("sakuin.paths").index_dir(vim.fn.getcwd())
	if vim.fn.isdirectory(index_dir) == 0 then return end

	init_engine_async(config, function(ffi_mod)
		if not ffi_mod then return end
		run_startup_sync(ffi_mod, config)
	end, true)
end

---@class sakuin.Config.Search
---@field limit? integer Max total results (0 = unlimited)
---@field debounce? integer Idle ms after the last keystroke before searching

---@class sakuin.Config.Progress
---@field enabled? boolean

---@class sakuin.Config.Keymaps
---@field search? string|false Open search picker
---@field search_cword? string|false Search word under cursor / visual selection
---@field rebuild? string|false Full index rebuild

--- A `sakuin.toml` at a project root overrides the indexing fields below
--- (max_file_size, ignore_patterns, include_patterns, include_extensions,
--- respect_gitignore) for that repo. See the README for details.
---@class sakuin.Config
---@field update_on_start? boolean Run incremental index update on startup
---@field watch? boolean Watch filesystem for live index updates
---@field max_file_size? integer Max file size to index, in bytes
---@field ignore_patterns? string[] Patterns to ignore (on top of .gitignore)
---@field include_patterns? string[] Glob whitelist; only matching files are indexed (nil = no whitelist)
---@field include_extensions? string[] File extensions to index (nil = all text files detected by content)
---@field respect_gitignore? boolean Respect .gitignore / .ignore files
---@field log_level? "error"|"warn"|"info"|"debug"|"trace"|"off"
---@field log_file? string Path to the log file
---@field search? sakuin.Config.Search
---@field progress? sakuin.Config.Progress
---@field keymaps? sakuin.Config.Keymaps|false Set to false to disable all keymaps

---@param opts? sakuin.Config
function M.setup(opts)
	local config = require("sakuin.config").apply(opts or {})
	-- Cleared so calling setup() again replaces the autocmds instead of stacking them.
	local group = vim.api.nvim_create_augroup("sakuin", { clear = true })

	vim.api.nvim_create_autocmd("VimLeavePre", {
		group = group,
		callback = function()
			local ffi_mod = require("sakuin.ffi")
			if ffi_mod.is_loaded() then ffi_mod.shutdown() end
		end,
		desc = "Shut down sakuin engine on exit",
	})

	vim.api.nvim_create_autocmd("DirChanged", {
		group = group,
		callback = function()
			local ffi_mod = require("sakuin.ffi")
			if ffi_mod.is_loaded() then
				reinit_engine(config)
			else
				deferred_startup(config)
			end
		end,
		desc = "Reinitialize sakuin index for new working directory",
	})

	if type(config.keymaps) == "table" then
		if config.keymaps.search then
			vim.keymap.set("n", config.keymaps.search, "<cmd>Sakuin<cr>", { desc = "Sakuin search" })
		end
		if config.keymaps.search_cword then
			vim.keymap.set(
				"n",
				config.keymaps.search_cword,
				"<cmd>SakuinCword<cr>",
				{ desc = "Sakuin search word under cursor" }
			)
			-- ":" passes the '<,'> range, so :SakuinCword reads the selection after its preflight.
			vim.keymap.set(
				"x",
				config.keymaps.search_cword,
				":SakuinCword<cr>",
				{ silent = true, desc = "Sakuin search visual selection" }
			)
		end
		if config.keymaps.rebuild then
			vim.keymap.set("n", config.keymaps.rebuild, "<cmd>SakuinBuild<cr>", { desc = "Sakuin rebuild index" })
		end
	end

	vim.schedule(function() deferred_startup(config) end)
end

-- Lazy-inits engine if not already loaded.
---@param mode "build"|"update"
function M.async_index(mode)
	local config = require("sakuin.config").get()
	init_engine_async(config, function(ffi_mod)
		if not ffi_mod then return end

		local progress = require("sakuin.progress")
		if progress.is_indexing then
			vim.notify("[sakuin] Indexing is already in progress", vim.log.levels.WARN)
			return
		end

		local label = mode == "build" and "Building" or "Updating"
		local fn_async = mode == "build" and ffi_mod.build_index_async or ffi_mod.update_index_async

		local ok, err = fn_async()
		if ok then
			watch_indexing(ffi_mod, label, mode, function() start_watcher_if_enabled(ffi_mod, config) end)
		else
			vim.notify("[sakuin] Failed to start: " .. (err or "unknown"), vim.log.levels.ERROR)
		end
	end)
end

--- Delete the index directory for the current working directory.
function M.clean()
	local ffi_mod = require("sakuin.ffi")

	-- Shut down the engine first if running (releases file handles on the index)
	if ffi_mod.is_loaded() then ffi_mod.shutdown() end

	local index_dir = require("sakuin.paths").index_dir(vim.fn.getcwd())
	if vim.fn.isdirectory(index_dir) == 1 then
		vim.fn.delete(index_dir, "rf")
		vim.notify("[sakuin] Cleaned index at " .. index_dir, vim.log.levels.INFO)
	else
		vim.notify("[sakuin] No index found at " .. index_dir, vim.log.levels.WARN)
	end
end

return M
