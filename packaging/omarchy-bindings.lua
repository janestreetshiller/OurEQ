-- Loaded after Omarchy's native bindings.
local function bind(keys, description, action)
  o.rebind(keys, description, action, { locked = true })
end

-- Like the native shell popups, present the layer without compositor motion.
hl.layer_rule({ match = { namespace = "^oureq$" }, no_anim = true, animation = "none" })

-- Write the physical edges in compositor order. A systemd socket keeps the
-- FIFO alive across reloads and activates the reader without blocking Lua.
local audio, launcher = ...
assert(audio, "Ouros Audio bindings require their bundled engine")
local function shell_quote(value)
  return "'" .. value:gsub("'", "'\\''") .. "'"
end
local runtime = assert(os.getenv("XDG_RUNTIME_DIR"), "OurEQ needs XDG_RUNTIME_DIR")
-- The old read-only service is stopped on upgrade. Its pipe must not share
-- readers with the socket-activated service while that stop is pending.
local fifo = runtime .. "/oureq-volume-keys.fifo"
-- systemd creates the FIFO pathname before opening its own descriptor. Its
-- symlink is published after open, so the first writer cannot open it alone
-- and lose the buffered input on close.
local ready_fifo = fifo .. "-ready"
local unit = "oureq-volume-keys"
local socket = unit .. ".socket"
hl.on("config.reloaded", function()
  hl.exec_cmd("if systemctl --user --quiet is-active " .. socket .. "; then "
    .. "[ \"$(systemctl --user show --property=Symlinks --value " .. socket .. ")\" = "
    .. shell_quote(ready_fifo) .. " ] && exit 0; "
    .. "systemctl --user stop " .. socket .. " " .. unit .. ".service || exit; "
    .. "fi; "
    .. "systemctl --user --no-block stop oureq-key-input.service 2>/dev/null; "
    .. "exec systemd-run --user --quiet --collect --no-block --expand-environment=no --unit=" .. unit
    .. " --socket-property=" .. shell_quote("ListenFIFO=" .. fifo)
    .. " --socket-property=" .. shell_quote("Symlinks=" .. string.format("%q", ready_fifo))
    .. " --socket-property=SocketMode=0600 --socket-property=RemoveOnStop=yes"
    .. " --socket-property=PartOf=graphical-session.target"
    .. " --property=PartOf=" .. unit .. ".socket"
    .. " --property=StandardInput=socket --property=StandardOutput=journal"
    .. " --property=StandardError=journal --property=Restart=on-failure --property=RestartSec=100ms"
    .. " -- " .. shell_quote(audio) .. " --key-input")
end)

-- On Linux, opening a FIFO read/write does not wait for its other end.
-- Resolve the ready symlink on each edge rather than caching a stale descriptor.
local pending
local function retry_edges(attempts)
  hl.timer(function()
    local writer = io.open(ready_fifo, "r+")
    if writer then
      for _, frame in ipairs(pending) do writer:write(frame) end
      writer:close()
      pending = nil
    elseif attempts > 1 then
      retry_edges(attempts - 1)
    else
      pending = nil
    end
  end, { timeout = 25, type = "oneshot" })
end

local function volume_edge(frame)
  return function()
    if pending then
      pending[#pending + 1] = frame
      return
    end
    local writer = io.open(ready_fifo, "r+")
    if writer then
      writer:write(frame)
      writer:close()
    else
      -- Preserve taps during the brief first socket start, but don't keep
      -- retrying or replay key presses later if startup failed.
      pending = { frame }
      retry_edges(40)
    end
  end
end

local release_options = {
  locked = true, release = true, ignore_mods = true, transparent = true, non_consuming = true,
}

local function bind_volume(symbol, key)
  local chords = { { "", 1 }, { "SHIFT + ", 5 }, { "ALT + ", 1 }, { "ALT + SHIFT + ", 5 } }
  for _, chord in ipairs(chords) do hl.unbind(chord[1] .. symbol) end

  -- Hyprland can also dispatch a press binding on release after a modifier
  -- change. Bracket the press bindings with release callbacks so that only
  -- the actual press selects the step size, regardless of release order.
  local releasing = false
  o.bind(symbol, nil, function() releasing = true end, release_options)
  local one = volume_edge("press " .. key .. "\n")
  local five = volume_edge("press " .. key .. " 5\n")
  for _, chord in ipairs(chords) do
    local modifier, step = chord[1], chord[2]
    local press = step == 5 and five or one
    o.bind(modifier .. symbol, "Volume " .. key .. " " .. step .. "%", function()
      if not releasing then press() end
    end, { locked = true })
  end
  local release = volume_edge("release " .. key .. "\n")
  o.bind(symbol, nil, function()
    releasing = false
    -- A hold may have started before reload, so release even with fresh Lua state.
    release()
  end, release_options)
end
bind_volume("XF86AudioRaiseVolume", "up")
bind_volume("XF86AudioLowerVolume", "down")
bind("XF86AudioMute", "Mute", volume_edge("mute\n"))
bind("SHIFT + XF86AudioMute", "Audio controls", { panel = "oureq.bar" })
o.rebind("SUPER + CTRL + A", "Audio", { panel = "oureq.bar" })

local bundle = assert(audio:match("^(.*)/bin/oureq$"), "Invalid bundled Ouros Audio engine path")
local media = shell_quote(launcher or (bundle .. "/share/ouros/audio/ouros-audio")) .. " media "
-- Keep Omarchy's native Shift+Play/Pause media-source selection.
bind("XF86AudioPlay", "Play / pause", media .. "play-pause")
bind("XF86AudioPause", "Pause", media .. "pause")
bind("XF86AudioNext", "Next track", media .. "next")
bind("XF86AudioPrev", "Previous track", media .. "previous")
bind("ALT + XF86AudioPlay", "Next track", media .. "next")
bind("ALT + SHIFT + XF86AudioPlay", "Previous track", media .. "previous")
bind("XF86AudioForward", "Seek forward", media .. "forward")
bind("XF86AudioRewind", "Seek rewind", media .. "rewind")
bind("CTRL + XF86AudioNext", "Seek forward", media .. "forward")
bind("CTRL + XF86AudioPrev", "Seek rewind", media .. "rewind")
