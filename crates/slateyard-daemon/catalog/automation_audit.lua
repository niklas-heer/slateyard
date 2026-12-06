-- std.automation_audit: a read-only weekly retrospective across every project. It counts
-- open, done, leased, and unclaimed threads per project, ranks the labels and channels that
-- recur most, lists threads flagged for attention and done threads that still carry an
-- unresolved flag, and turns those patterns into concrete automation opportunities. A
-- learner agent reads the report and proposes a hook, schedule, or workspace script for each
-- opportunity. Lists are only present when they have entries, so an empty list never turns
-- into an ambiguous empty table.
local THREAD_LIMIT = 1000
local TOP = 5
local MAX_LISTED = 20
local REPEATED = 3

-- Attention labels, each with the automation that would save the repeated work.
local ATTENTION = {
	["missing-result"] = {
		kind = "finish_with_result",
		detail = "Attempts ended without a result card. Finish with std.finish, which posts the result and releases in one step.",
	},
	["needs-pickup"] = {
		kind = "pickup_routing",
		detail = "Expired leases left threads waiting for pickup. A schedule that summarizes them for the next agent saves a manual sweep.",
	},
	["needs-review"] = {
		kind = "review_digest",
		detail = "Results wait for review. A weekly review digest batches them into one human pass.",
	},
	["stale"] = {
		kind = "stale_followup",
		detail = "Stale threads keep piling up. A schedule that escalates or closes them after another week keeps the board short.",
	},
}

-- Flags that should be gone once a thread is done.
local UNRESOLVED = { ["missing-result"] = true, ["needs-pickup"] = true }

local function bump(counts, key)
	counts[key] = (counts[key] or 0) + 1
end

local function by_count(a, b)
	if a.count ~= b.count then
		return a.count > b.count
	end
	return a.name < b.name
end

-- The `limit` largest counts as { name, count } rows, or nil when there are none.
local function ranked(counts, limit)
	local list = {}
	for name, count in pairs(counts) do
		table.insert(list, { name = name, count = count })
	end
	if #list == 0 then
		return nil
	end
	table.sort(list, by_count)
	local top = {}
	for index = 1, math.min(limit, #list) do
		top[index] = list[index]
	end
	return top
end

local function append_limited(lists, key, value)
	local list = lists[key] or {}
	if #list < MAX_LISTED then
		table.insert(list, value)
	end
	lists[key] = list
end

local function opportunity(list, kind, detail, count)
	table.insert(list, { kind = kind, detail = detail, count = count })
end

local function by_weight(a, b)
	if a.count ~= b.count then
		return a.count > b.count
	end
	if a.kind ~= b.kind then
		return a.kind < b.kind
	end
	return a.detail < b.detail
end

return function()
	local projects = {}
	local project_count = 0
	for _, project in ipairs(slateyard.projects()) do
		projects[project.name] = { open = 0, done = 0, leased = 0, unclaimed = 0 }
		project_count = project_count + 1
	end

	local labels = {}
	local channels = {}
	local unclaimed_channels = {}
	local flagged_counts = {}
	local flagged = {}
	local unresolved = {}
	local unresolved_count = 0

	local open = slateyard.fleet_threads({ state = "open", limit = THREAD_LIMIT })
	for _, thread in ipairs(open) do
		local entry = projects[thread.project]
		local leased = thread.active_lease ~= nil
		if entry ~= nil then
			entry.open = entry.open + 1
			if leased then
				entry.leased = entry.leased + 1
			else
				entry.unclaimed = entry.unclaimed + 1
			end
		end
		bump(channels, thread.channel_name)
		if not leased then
			bump(unclaimed_channels, thread.channel_name)
		end
		for _, label in ipairs(thread.labels or {}) do
			bump(labels, label)
			if ATTENTION[label] ~= nil then
				bump(flagged_counts, label)
				append_limited(flagged, label, slateyard.qualify(thread.number, thread.project))
			end
		end
	end

	local done = slateyard.fleet_threads({ state = "done", limit = THREAD_LIMIT })
	for _, thread in ipairs(done) do
		local entry = projects[thread.project]
		if entry ~= nil then
			entry.done = entry.done + 1
		end
		bump(channels, thread.channel_name)
		local carries = false
		for _, label in ipairs(thread.labels or {}) do
			bump(labels, label)
			if UNRESOLVED[label] then
				carries = true
			end
		end
		if carries then
			unresolved_count = unresolved_count + 1
			if #unresolved < MAX_LISTED then
				table.insert(unresolved, slateyard.qualify(thread.number, thread.project))
			end
		end
	end

	local opportunities = {}
	for label, advice in pairs(ATTENTION) do
		local count = flagged_counts[label]
		if count ~= nil then
			opportunity(opportunities, advice.kind, advice.detail, count)
		end
	end
	if unresolved_count > 0 then
		opportunity(
			opportunities,
			"label_cleanup",
			"Done threads still carry needs-pickup or missing-result. A lease.completed hook could clear these labels when a thread closes.",
			unresolved_count
		)
	end
	for label, count in pairs(labels) do
		if ATTENTION[label] == nil and count >= REPEATED then
			opportunity(
				opportunities,
				"label_hook",
				"Label "
					.. label
					.. " recurs on "
					.. count
					.. " threads. A hook filtered on this label could triage or route this kind of work.",
				count
			)
		end
	end
	for channel, count in pairs(unclaimed_channels) do
		if count >= REPEATED then
			opportunity(
				opportunities,
				"channel_triage",
				"#"
					.. channel
					.. " holds "
					.. count
					.. " unclaimed open threads. A triage script could label, summarize, or route them.",
				count
			)
		end
	end
	table.sort(opportunities, by_weight)
	local top_opportunities = {}
	for index = 1, math.min(MAX_LISTED, #opportunities) do
		top_opportunities[index] = opportunities[index]
	end

	return {
		generated_at_ms = slateyard.now(),
		project_count = project_count,
		projects = project_count > 0 and projects or nil,
		open_threads = #open,
		done_threads = #done,
		top_labels = ranked(labels, TOP),
		top_channels = ranked(channels, TOP),
		flagged_counts = next(flagged_counts) ~= nil and flagged_counts or nil,
		flagged = next(flagged) ~= nil and flagged or nil,
		unresolved_done_count = unresolved_count,
		unresolved_done = unresolved_count > 0 and unresolved or nil,
		opportunity_count = #opportunities,
		opportunities = #top_opportunities > 0 and top_opportunities or nil,
		truncated = #open >= THREAD_LIMIT or #done >= THREAD_LIMIT,
	}
end
