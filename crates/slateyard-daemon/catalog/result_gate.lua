-- std.result_gate: when a lease completes, check that the completing attempt recorded a
-- result card. Without one, label the thread missing-result and leave a note saying what
-- to do. Result cards of earlier attempts do not count.
local RESULT_SCAN = 50

return function(event)
	local number = event.thread_number
	if number == nil then
		return { skipped = "the event has no thread" }
	end
	local attempt = (event.payload or {}).attempt_id
	local results = slateyard.cards(number, { type = "result", order = "newest", limit = RESULT_SCAN })
	for _, card in ipairs(results) do
		if attempt == nil or card.attempt_id == attempt then
			return { thread = number, result = true }
		end
	end
	slateyard.label(number, "missing-result")
	slateyard.post(number, "note", {
		text = "Completed without a result card for this attempt. The thread is closed, so "
			.. "record the commit and test outcome in a note card.",
	})
	return { thread = number, result = false }
end
