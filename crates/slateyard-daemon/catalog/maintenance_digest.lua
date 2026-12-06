-- std.maintenance_digest: a read-only weekly report across every project. It counts open
-- threads and active leases and lists the threads that need review, pickup, or a result.
local WATCHED = { "needs-review", "needs-pickup", "missing-result", "stale" }

return function()
	local report = {}
	for _, project in ipairs(slateyard.projects()) do
		local flagged = {}
		for _, label in ipairs(WATCHED) do
			flagged[label] = {}
		end
		report[project.name] = { open = 0, leased = 0, flagged = flagged }
	end
	for _, thread in ipairs(slateyard.fleet_threads({ state = "open", limit = 1000 })) do
		local entry = report[thread.project]
		if entry ~= nil then
			entry.open = entry.open + 1
			if thread.active_lease ~= nil then
				entry.leased = entry.leased + 1
			end
			for _, label in ipairs(thread.labels or {}) do
				local list = entry.flagged[label]
				if list ~= nil then
					table.insert(list, slateyard.qualify(thread.number, thread.project))
				end
			end
		end
	end
	return { generated_at_ms = slateyard.now(), projects = report }
end
