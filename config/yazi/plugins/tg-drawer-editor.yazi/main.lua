--- thegn drawer control. Emits a private OSC 5379 "editor;v1;<abs-path>" for the
--- hovered file on yazi's own PTY; the thegn host sniffs it (see
--- thegn-core/src/file_manager.rs `decode_drawer_cmd`) and opens that file in a
--- fresh center editor tab. The path is percent-encoded (every byte outside
--- [A-Za-z0-9-._~/]) so non-UTF-8 names and names holding BEL / ESC survive. Bundled + seeded by thegn-core/src/yazi.rs alongside the
--- pinned yazi; do not edit by hand.
--- @since 26.5.6
local hovered = ya.sync(function()
	local h = cx.active.current.hovered
	return h and tostring(h.url) or nil
end)

return {
	entry = function()
		local url = hovered()
		if url and url ~= "" then
			local encoded = url:gsub("[^%w%-%._~/]", function(c)
				return string.format("%%%02X", c:byte())
			end)
			io.write("\27]5379;editor;v1;" .. encoded .. "\7")
			io.flush()
		end
	end,
}
