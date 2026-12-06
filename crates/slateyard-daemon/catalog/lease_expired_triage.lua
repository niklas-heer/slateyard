-- std.lease_expired_triage: when a lease expires, label the thread needs-pickup and leave a
-- note naming the expired holder, so the next agent knows to resume instead of restarting.
-- A thread that is no longer open, or that another agent already claimed, is left alone.
return function(event)
	local number = event.thread_number
	if number == nil then
		return { skipped = "the event has no thread" }
	end
	local thread = slateyard.thread(number)
	if thread == nil or thread.state ~= "open" then
		return { thread = number, skipped = "the thread is not open" }
	end
	if thread.active_lease ~= nil then
		return { thread = number, skipped = "the thread was claimed again" }
	end
	local payload = event.payload or {}
	local holder = payload.holder or "an agent"
	local last = slateyard.cards(number, { order = "newest", limit = 1 })
	local text = "The lease held by " .. holder .. " expired. Claim the thread to resume it."
	if #last > 0 then
		text = text .. " The last card was a " .. last[1].card_type .. " card."
	end
	slateyard.label(number, "needs-pickup")
	slateyard.post(number, "note", { text = text })
	return { thread = number, holder = holder }
end
