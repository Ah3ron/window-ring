--!nonstrict
-- Window Ring layer: one pixelStream view per output, positioned around the
-- active window. The companion (window-ring) draws the frames; the service
-- publishes the view bounds as "ring" in layout px.

local dataDir = noctalia.pluginDataDir()
if dataDir ~= nil then
  local sockPath = dataDir .. "/ring.sock"

  local function render()
    local ring = noctalia.state.get("ring")
    local outName = layer.outputName()
    local out
    if outName ~= nil then
      local outputs = noctalia.outputs()
      for _, o in ipairs(outputs) do
        if o.name == outName then
          out = o
          break
        end
      end
    end

    local uiScale = tonumber(noctalia.getSetting("accessibility.ui_scale")) or 1
    if uiScale < 0.01 then uiScale = 0.01 end
    local rootW = if out ~= nil then out.width / uiScale else 0
    local rootH = if out ~= nil then out.height / uiScale else 0

    local on = type(ring) == "table" and ring.active == true and out ~= nil and ring.output == outName
    layer.render(ui.column({ key = "root", width = rootW, height = rootH, align = "start" }, {
      ui.pixelStream({
        key = "stream",
        path = sockPath,
        fit = "stretch",
        radius = 0,
        visible = on,
        width = if on then ring.w else 1,
        height = if on then ring.h else 1,
        translateX = if on then ring.tx else 0,
        translateY = if on then ring.ty else 0,
      }),
    }))
  end

  noctalia.state.watch("ring", render)
  render()
end
