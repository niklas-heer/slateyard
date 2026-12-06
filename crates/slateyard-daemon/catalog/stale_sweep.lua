-- std.stale_sweep: label open, unleased threads that nobody touched for a week as stale.
-- A schedule runs it once per project with a 7 day cutoff. Run by hand, --arg days=<n>
-- changes the cutoff. It labels at most MAX_LABELS threads per run and reports how many
-- stale threads remain for the next run.
local DAY_MS = 24 * 60 * 60 * 1000
local DEFAULT_DAYS = 7
local MAX_LABELS = 40

local function has_label(thread, wanted)
	for _, label in ipairs(thread.labels or {}) do
		if label == wanted then
			return true
		end
	end
	return false
end

return function(input)
	local days = tonumber(input and input.days) or DEFAULT_DAYS
	local cutoff = slateyard.now() - days * DAY_MS
	local labeled = 0
	local remaining = 0
	local threads = {}
	for _, thread in ipairs(slateyard.threads({ state = "open" })) do
		local stale = thread.active_lease == nil and thread.updated_at_ms < cutoff
		if stale and not has_label(thread, "stale") then
			if labeled < MAX_LABELS then
				slateyard.label(thread.number, "stale")
				table.insert(threads, slateyard.qualify(thread.number))
				labeled = labeled + 1
			else
				remaining = remaining + 1
			end
		end
	end
	return {
		project = slateyard.context().project,
		stale_days = days,
		labeled = labeled,
		remaining = remaining,
		threads = labeled > 0 and threads or nil,
	}
end
