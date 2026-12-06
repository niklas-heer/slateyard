-- std.review_flag: when a result card is posted, label the thread needs-review once.
return function(event)
	local number = event.thread_number
	if number == nil then
		return { skipped = "the event has no thread" }
	end
	local thread = slateyard.thread(number)
	if thread == nil then
		return { skipped = "the thread is gone" }
	end
	for _, label in ipairs(thread.labels or {}) do
		if label == "needs-review" then
			return { thread = number, flagged = false }
		end
	end
	slateyard.label(number, "needs-review")
	return { thread = number, flagged = true }
end
