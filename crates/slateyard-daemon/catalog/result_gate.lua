-- std.result_gate: when a lease completes, check that somebody recorded a result card.
-- Without one, label the thread missing-result and leave a note saying what to do.
return function(event)
	local number = event.thread_number
	if number == nil then
		return { skipped = "the event has no thread" }
	end
	local results = slateyard.cards(number, { type = "result", limit = 1 })
	if #results > 0 then
		return { thread = number, result = true }
	end
	slateyard.label(number, "missing-result")
	slateyard.post(number, "note", {
		text = "Completed without a result card. Record the commit and test outcome with a result card.",
	})
	return { thread = number, result = false }
end
