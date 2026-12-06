-- std.finish: post a result card, an optional handoff card, and release the lease as done,
-- all in one transaction that uses the caller's lease proof.
--
--   slateyard script run std.finish --arg thread=12 --arg commit=abc123 --arg summary="..."
return function(input)
	local thread = tonumber(input.thread)
	if thread == nil then
		error("std.finish needs the thread number: --arg thread=<n>")
	end
	local commit = input.commit
	if type(commit) == "number" then
		-- An all-digit short SHA arrives as a number.
		commit = tostring(commit)
	end
	if type(commit) ~= "string" or commit == "" then
		error("std.finish needs the commit that holds the work: --arg commit=<sha>")
	end
	local result = { commit = commit, summary = input.summary }
	result.tests_passed = tonumber(input.tests_passed)
	result.tests_failed = tonumber(input.tests_failed)
	slateyard.post(thread, "result", result)
	if input.handoff ~= nil then
		slateyard.post(thread, "handoff", { summary = input.handoff, commit = commit })
	end
	slateyard.release(thread, { done = true })
	return { thread = slateyard.qualify(thread), commit = commit, released = true }
end
