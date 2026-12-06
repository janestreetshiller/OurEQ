-- Loaded after Omarchy's native bindings. There is one handler per key.
local function bind(keys, description, action)
  o.rebind(keys, description, action, { locked = true })
end

-- Send physical edges in order; do not launch independent press/release
-- commands (a fast release can overtake its press).
-- Same detached-FIFO pattern as bindings.lua: --key-input is long-running,
-- and a Lua-owned popen() blocks the compositor in wait4() when the Lua
-- state closes at reload.
local runtime = assert(os.getenv("XDG_RUNTIME_DIR"), "OurEQ needs XDG_RUNTIME_DIR")
local oureq_fifo = runtime .. "/omarchy-oureq-key-input.fifo"
os.execute("pkill -f 'oureq [-][-]key-input' 2>/dev/null; sleep 0.3; "
  .. "pkill -9 -f 'oureq [-][-]key-input' 2>/dev/null; rm -f '" .. oureq_fifo
  .. "'; mkfifo '" .. oureq_fifo .. "'")
os.execute("sh -c 'exec 3<>\"$1\"; exec oureq --key-input <\"$1\"' sh '"
  .. oureq_fifo .. "' &")
local volume_keys = io.open(oureq_fifo, "w")
if volume_keys then volume_keys:setvbuf("no") end

local function volume_edge(edge)
  local line = edge .. "\n"
  return function()
    if volume_keys then volume_keys:write(line) end
  end
end

local function volume_hold(chord, key, step, description)
  hl.unbind(chord)
  local press = "press " .. key .. (step == 5 and " 5" or "")
  -- bind_hold releases ignore modifiers, including Shift released before volume.
  o.bind_hold(chord, description, volume_edge(press),
    nil, volume_edge("release " .. key), { locked = true })
end

for _, modifier in ipairs({ "", "ALT + " }) do
  volume_hold(modifier .. "XF86AudioRaiseVolume", "up", 1, "Volume up 1%")
  volume_hold(modifier .. "XF86AudioLowerVolume", "down", 1, "Volume down 1%")
  volume_hold(modifier .. "SHIFT + XF86AudioRaiseVolume", "up", 5, "Volume up 5%")
  volume_hold(modifier .. "SHIFT + XF86AudioLowerVolume", "down", 5, "Volume down 5%")
end
bind("XF86AudioMute", "Mute", volume_edge("mute"))
bind("SHIFT + XF86AudioMute", "Audio controls", { panel = "oureq.bar" })

bind("XF86AudioPlay", "Play / pause Spotify", "oureq-media play-pause")
bind("XF86AudioPause", "Pause Spotify", "oureq-media pause")
bind("XF86AudioNext", "Next Spotify track", "oureq-media next")
bind("XF86AudioPrev", "Previous Spotify track", "oureq-media previous")
bind("ALT + XF86AudioPlay", "Next Spotify track", "oureq-media next")
bind("ALT + SHIFT + XF86AudioPlay", "Previous Spotify track", "oureq-media previous")
hl.unbind("SHIFT + XF86AudioPlay")
hl.unbind("SHIFT + XF86AudioPause")
