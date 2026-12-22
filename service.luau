--!nonstrict
-- Window Ring service: follows the focused window on Hyprland, publishes the
-- ring bounds for the layer entries and writes the companion's state file.

local compositorName = noctalia.compositor.name()
local dataDir = if compositorName == "hyprland" then noctalia.pluginDataDir() else nil

if dataDir == nil then
  if compositorName ~= "hyprland" then
    noctalia.log(`window-ring: unsupported compositor '{compositorName}' (Hyprland only)`)
  else
    noctalia.log("window-ring: plugin data directory unavailable")
  end
else
  local pluginDir = noctalia.pluginDir() or "."
  local sockPath = dataDir .. "/ring.sock"
  local statePath = dataDir .. "/ring.state"
  local stateTmp = dataDir .. "/ring.state.tmp"

  local function clamp(v, lo, hi)
    if v < lo then return lo end
    if v > hi then return hi end
    return v
  end

  local function cfgNum(key, default, lo, hi)
    local v = tonumber(noctalia.getConfig(key))
    if v == nil then v = default end
    return clamp(v, lo, hi)
  end

  local function cfgInt(key, default, lo, hi)
    return math.floor(cfgNum(key, default, lo, hi) + 0.5)
  end

  local function inkHex()
    local mode = noctalia.getConfig("ink_mode") or "primary"
    local raw
    if mode == "custom" then
      raw = tostring(noctalia.getConfig("ink_color") or "#F5E0DC")
    else
      raw = noctalia.getColor(mode) or "#F5E0DC"
    end
    local hex = raw:match("#?(%x%x%x%x%x%x)")
    return "#" .. (hex or "F5E0DC"):upper()
  end

  local function num(v)
    return string.format("%.4f", v)
  end

  local TICK_MS = 50
  local FAST_MS = 16
  local OUT_MS = 460
  local FLOCK_MS = 650
  local GATHER_MS = 560
  local SETTLE_MS = 120
  local refreshMs = cfgInt("refresh_ms", 200, 50, 1000)
  noctalia.setUpdateInterval(TICK_MS)

  ---------------------------------------------------------------------------
  -- State file for the companion

  local lastFileText = nil
  local writeWarned = false

  local function writeState(text)
    if text == lastFileText then return end
    local ok, err = noctalia.writeFile(stateTmp, text)
    if ok then
      local rok, rerr = noctalia.renameFile(stateTmp, statePath)
      if rok then
        lastFileText = text
        writeWarned = false
      elseif not writeWarned then
        writeWarned = true
        noctalia.log("window-ring: state rename failed: " .. tostring(rerr))
      end
    elseif not writeWarned then
      writeWarned = true
      noctalia.log("window-ring: state write failed: " .. tostring(err))
    end
  end

  ---------------------------------------------------------------------------
  -- Published layer state

  local win = nil -- { addr, x, y, w, h, fullscreen, floating } in layout px
  local wasRect = nil -- previous window rect while an animation runs
  local animUntil = 0
  local movingUntil = 0 -- keep fast polling while geometry is still changing
  local epoch = 0
  local lastLayer = nil

  local function setLayer(tbl)
    local p = lastLayer
    if p ~= nil and p.active == tbl.active and p.output == tbl.output and p.tx == tbl.tx and p.ty == tbl.ty
        and p.w == tbl.w and p.h == tbl.h then
      return
    end
    lastLayer = tbl
    noctalia.state.set("ring", tbl)
  end

  local function publishInactive()
    setLayer({ active = false, output = "", tx = 0, ty = 0, w = 0, h = 0 })
    writeState(string.format("active=0\nepoch=%d\n", epoch))
  end

  local function outputAt(r)
    local x1, y1 = r.x + r.w, r.y + r.h
    local best, bestArea = nil, 0
    for _, o in ipairs(noctalia.outputs()) do
      local iw = math.min(x1, o.x + o.width) - math.max(r.x, o.x)
      local ih = math.min(y1, o.y + o.height) - math.max(r.y, o.y)
      if iw > 0 and ih > 0 and iw * ih > bestArea then
        best, bestArea = o, iw * ih
      end
    end
    return best
  end

  local function publish()
    local now = noctalia.nowMs()
    local w = win
    if w ~= nil then
      local hideFs = noctalia.getConfig("hide_fullscreen")
      if hideFs ~= false and w.fullscreen >= 2 then
        wasRect, animUntil = nil, 0
        publishInactive()
        return
      end
    end

    local animating = now < animUntil
    if not animating and animUntil ~= 0 then
      animUntil = 0
      wasRect = nil
    end

    local active = w ~= nil or (animating and wasRect ~= nil)
    if not active then
      publishInactive()
      return
    end

    local out = outputAt(w or wasRect)
    if out == nil then
      publishInactive()
      return
    end

    local cell = cfgInt("cell", 3, 2, 8)
    local corner = cfgInt("corner", 10, 0, 40)
    local speed = cfgNum("speed", 1.0, 0.0, 3.0)
    local fps = cfgInt("fps", 60, 15, 144)
    local count = cfgInt("particles", 620, 0, 2000)

    local uiScale = tonumber(noctalia.getSetting("accessibility.ui_scale")) or 1
    if uiScale < 0.01 then uiScale = 0.01 end

    -- Canvas is the whole output so the stream never resizes (a resize makes
    -- the shell stretch the previous frame until the companion catches up,
    -- drawing the ring at the wrong bounds). Ring coords stay in layout px.
    local sx, sy, sw, sh = out.x, out.y, out.width, out.height

    -- Device pixels per layout px; reduced for frames beyond pixel-stream limits.
    local k = tonumber(out.scaleFactor) or tonumber(out.scale) or 1
    if k <= 0 then k = 1 end
    local maxK = math.min(4096 / sw, 4096 / sh, math.sqrt(4194304 / (sw * sh)))
    if k > maxK then k = maxK end
    local fw, fh
    for _ = 1, 64 do
      fw = math.min(4096, math.max(1, math.floor(sw * k + 0.5)))
      fh = math.min(4096, math.max(1, math.floor(sh * k + 0.5)))
      if fw * fh <= 4194304 then break end
      k = k * 0.98
    end

    setLayer({
      active = true,
      output = out.name,
      tx = 0,
      ty = 0,
      w = sw / uiScale,
      h = sh / uiScale,
    })

    local wr = wasRect or { x = 0, y = 0, w = 0, h = 0 }
    local nw = w or { x = 0, y = 0, w = 0, h = 0 }
    writeState(string.format(
      "active=1\nepoch=%d\nax=%s\nay=%s\nox=%s\noy=%s\nwx=%s\nwy=%s\nww=%s\nwh=%s\n" ..
      "wasx=%s\nwasy=%s\nwasw=%s\nwash=%s\nfw=%d\nfh=%d\nk=%s\ncell=%d\ncorner=%d\nink=%s\nspeed=%s\nfps=%d\ncount=%d\n",
      epoch, num(out.x), num(out.y), num(sx), num(sy),
      num(nw.x), num(nw.y), num(nw.w), num(nw.h),
      num(wr.x), num(wr.y), num(wr.w), num(wr.h),
      fw, fh, num(k), cell, corner, inkHex(), num(speed), fps, count
    ))
  end

  ---------------------------------------------------------------------------
  -- Active window tracking (Hyprland)

  local function lowerAddr(a)
    if type(a) == "string" and a ~= "" then return (a:gsub("^0[xX]", "")):lower() end
    return nil
  end

  local function windowGeometry(data)
    if type(data) ~= "table" then return nil end
    local addr = lowerAddr(data.address)
    if addr == nil then return nil end
    local at, size = data.at, data.size
    if type(at) ~= "table" or type(size) ~= "table" then return nil end
    local x, y = tonumber(at[1]), tonumber(at[2])
    local w, h = tonumber(size[1]), tonumber(size[2])
    if x == nil or y == nil or w == nil or h == nil or w <= 0 or h <= 0 then return nil end
    local fs = data.fullscreen
    local fsNum = if fs == true then 2 elseif type(fs) == "number" then math.floor(fs) else 0
    return { addr = addr, x = x, y = y, w = w, h = h, fullscreen = fsNum, floating = data.floating == true }
  end

  local function applyActiveWindow(data)
    local now = noctalia.nowMs()
    local g = windowGeometry(data)
    local old = win
    if g == nil then
      if old ~= nil then
        wasRect = { x = old.x, y = old.y, w = old.w, h = old.h }
        win = nil
        epoch = epoch + 1
        animUntil = now + OUT_MS
        publish()
      end
      return
    end
    if old == nil or old.addr ~= g.addr then
      wasRect = if old ~= nil then { x = old.x, y = old.y, w = old.w, h = old.h } else nil
      epoch = epoch + 1
      animUntil = now + (if old ~= nil then FLOCK_MS else GATHER_MS)
      movingUntil = now + SETTLE_MS
      win = g
    else
      if old.x ~= g.x or old.y ~= g.y or old.w ~= g.w or old.h ~= g.h then
        movingUntil = now + SETTLE_MS
      end
      old.x, old.y, old.w, old.h = g.x, g.y, g.w, g.h
      old.fullscreen, old.floating = g.fullscreen, g.floating
    end
    publish()
  end

  local function onMoveWindow(data)
    if type(data) ~= "string" then return end
    local addr, xs, ys = data:match("^([^,]+),(-?%d+),(-?%d+)$")
    local w = win
    if w == nil or addr == nil or w.addr ~= addr:lower() then return end
    local nx, ny = tonumber(xs), tonumber(ys)
    if (nx ~= nil and nx ~= w.x) or (ny ~= nil and ny ~= w.y) then
      w.x = nx or w.x
      w.y = ny or w.y
      movingUntil = noctalia.nowMs() + SETTLE_MS
    end
    publish()
  end

  local function onCloseWindow(data)
    local addr = lowerAddr(if type(data) == "string" then data:match("^([^,]+)") else nil)
    local w = win
    if w == nil or addr == nil or w.addr ~= addr then return end
    wasRect = { x = w.x, y = w.y, w = w.w, h = w.h }
    win = nil
    epoch = epoch + 1
    animUntil = noctalia.nowMs() + OUT_MS
    publish()
  end

  local querying = false
  local pendingQuery = false
  local lastQueryAt = -1e15
  local MIN_QUERY_GAP = 16

  local requestQuery
  local function runQuery()
    if querying then
      pendingQuery = true
      return
    end
    querying = true
    pendingQuery = false
    lastQueryAt = noctalia.nowMs()
    local started = noctalia.runAsync({ "hyprctl", "-j", "activewindow" }, function(res)
      querying = false
      if res ~= nil and res.exitCode == 0 then
        local stdout = res.stdout
        if type(stdout) == "string" and stdout ~= "" then
          local data = noctalia.json.decode(stdout)
          if data ~= nil then applyActiveWindow(data) end
        else
          applyActiveWindow(nil)
        end
      end
      if pendingQuery then
        requestQuery(false)
      end
    end)
    if not started then
      querying = false
    end
  end

  requestQuery = function(force)
    if querying then
      pendingQuery = true
      return
    end
    if not force and (noctalia.nowMs() - lastQueryAt) < MIN_QUERY_GAP then
      pendingQuery = true
      return
    end
    runQuery()
  end

  local function onEvent(event, data)
    if event == "activewindow" then
      requestQuery(true)
    elseif event == "movewindow" then
      onMoveWindow(data)
    elseif event == "closewindow" then
      onCloseWindow(data)
      requestQuery(false)
    elseif event == "reset" then
      requestQuery(true)
    elseif event == "workspace" or event == "focusedmon" or event == "fullscreen" or event == "changefloatingmode" then
      requestQuery(false)
    end
  end

  -- Companion lifecycle (stdout lines go to the Noctalia log).
  local bin = pluginDir .. "/window-ring"
  if noctalia.fileExists(bin) then
    local function shq(s)
      return "'" .. s:gsub("'", "'\\''") .. "'"
    end
    local started = noctalia.runStream(
      shq(bin) .. " --socket " .. shq(sockPath) .. " --state " .. shq(statePath),
      function(line)
        noctalia.log("window-ring: " .. line)
      end
    )
    if not started then
      noctalia.log("window-ring: failed to launch companion " .. bin)
    end
  else
    noctalia.log("window-ring: companion missing, run 'make' in " .. pluginDir)
  end

  noctalia.compositor.subscribe({}, onEvent)

  local tickMs = TICK_MS

  function update()
    local now = noctalia.nowMs()
    local fast = now < animUntil or now < movingUntil
    local wantTick = if fast then FAST_MS else TICK_MS
    if wantTick ~= tickMs then
      tickMs = wantTick
      noctalia.setUpdateInterval(tickMs)
    end
    local gap = if fast then FAST_MS else refreshMs * 0.75
    if not querying and now - lastQueryAt >= gap then
      runQuery()
    elseif pendingQuery and not querying and now - lastQueryAt >= MIN_QUERY_GAP then
      requestQuery(false)
    end
    publish()
  end

  function onOutputsChanged()
    publish()
  end

  function onConfigChanged()
    refreshMs = cfgInt("refresh_ms", 200, 50, 1000)
    publish()
  end

  publish()
  requestQuery(true)
end
