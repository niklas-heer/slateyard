-- std.maintenance_digest: a read-only weekly report across every project. It counts open
-- threads and active leases per project, counts the threads that need review, pickup, or a
-- result, and lists them. Lists are only present when they have entries, so an empty list
-- never turns into an ambiguous empty table.
local WATCHED = { "needs-review", "needs-pickup", "missing-result", "stale" }
local THREAD_LIMIT = 1000

return function()
	local report = {}
	local project_count = 0
	for _, project in ipairs(slateyard.projects()) do
		local counts = {}
		for _, label in ipairs(WATCHED) do
			counts[label] = 0
		end
		report[project.name] = { open = 0, leased = 0, flagged = counts }
		project_count = project_count + 1
	end
	local threads = slateyard.fleet_threads({ state = "open", limit = THREAD_LIMIT })
	for _, thread in ipairs(threads) do
		local entry = report[thread.project]
		if entry ~= nil then
			entry.open = entry.open + 1
			if thread.active_lease ~= nil then
				entry.leased = entry.leased + 1
			end
			for _, label in ipairs(thread.labels or {}) do
				if entry.flagged[label] ~= nil then
					entry.flagged[label] = entry.flagged[label] + 1
					entry.flagged_threads = entry.flagged_threads or {}
					local list = entry.flagged_threads[label] or {}
					table.insert(list, slateyard.qualify(thread.number, thread.project))
					entry.flagged_threads[label] = list
				end
			end
		end
	end
	return {
		generated_at_ms = slateyard.now(),
		project_count = project_count,
		projects = project_count > 0 and report or nil,
		truncated = #threads >= THREAD_LIMIT,
	}
end
