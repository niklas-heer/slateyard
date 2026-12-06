-- std.stale_sweep: label open, unleased threads that nobody touched for a week as stale.
-- Runs once per project; pass days in the schedule input to change the cutoff.
local DAY_MS = 24 * 60 * 60 * 1000

return function(input)
	local days = tonumber(input and input.days) or 7
	local cutoff = slateyard.now() - days * DAY_MS
	local labeled = {}
	for _, thread in ipairs(slateyard.threads({ state = "open" })) do
		local stale = thread.active_lease == nil and thread.updated_at_ms < cutoff
		local already = false
		for _, label in ipairs(thread.labels or {}) do
			if label == "stale" then
				already = true
			end
		end
		if stale and not already then
			slateyard.label(thread.number, "stale")
			table.insert(labeled, slateyard.qualify(thread.number))
		end
	end
	return { project = slateyard.context().project, labeled = labeled }
end
