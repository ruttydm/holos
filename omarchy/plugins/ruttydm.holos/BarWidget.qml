import QtQuick
import "Watch.js" as Watch
import QtQuick.Layouts
import QtQuick.Shapes
import Quickshell
import Quickshell.Io
import Quickshell.Hyprland
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Holos bar panel: multi-brand AR/XR glasses + standalone bare-hand gesture control.
// Stays available even with no glasses plugged in so laptop hand control is always one click away.
// Preserves automatic display hooks (`holos-display connected|disconnected|reapply`),
// subscribes to live worn + hands state via `holos watch --events-only`, exposes quick
// hand-tracking, optics, spatial screen, profile, and display controls, and opens `holos-panel`.
Panel {
  id: root
  moduleName: "ruttydm.holos"
  ipcTarget: "ruttydm.holos"

  property var info: ({ connected: false, handsEnabled: false, handsActive: false, handsMode: "desktop", handsModelsReady: true, acousticEnabled: false, acousticActive: false, acousticMode: "desktop" })
  property var hw: ({ connected: false })
  property bool parallaxEnabled: false
  property var profileList: []
  property string activeProfile: ""
  property var watchedHands: null
  property bool ownsWatch: false
  property bool known: false      // first status read done

  readonly property bool connected: info.connected === true
  readonly property bool inMaintenance: info.maintenance === true
  readonly property bool hwConnected: !inMaintenance && hw.connected === true
  readonly property bool handsEnabled: info.handsEnabled === true
  readonly property bool handsActive: info.handsActive === true
  readonly property string handsMode: info.handsMode || "desktop"
  readonly property bool handsModelsReady: info.handsModelsReady !== false
  readonly property bool acousticEnabled: info.acousticEnabled === true
  readonly property bool acousticActive: info.acousticActive === true
  readonly property string acousticMode: info.acousticMode || "desktop"

  readonly property var rates: info.rates || []
  readonly property int maxRate: rates.length > 0 ? rates[0] : 0
  readonly property string ratePref: info.ratePref || "max"
  readonly property bool prefUnavailable: ratePref !== "max" && rates.indexOf(parseInt(ratePref)) < 0
  readonly property string wornState: info.worn || "unknown"
  readonly property bool wornKnown: wornState === "worn" || wornState === "not_worn"
  readonly property bool isWorn: wornState === "worn"
  readonly property string wornLabel: wornState === "worn"
    ? strings.t("worn.on")
    : (wornState === "not_worn" ? strings.t("worn.off") : "")

  readonly property int hwBrightness: typeof hw.brightness === "number" ? hw.brightness : 9
  readonly property int hwBrightnessMax: typeof hw.brightness_levels === "number" ? Math.max(1, hw.brightness_levels - 1) : 9
  readonly property string hwDimmer: typeof hw.dimmer === "string" ? hw.dimmer : ""
  readonly property bool hwUltraWide: hw.ultrawide === true
  readonly property bool hwStabilizer: hw.stabilizer === true
  readonly property bool hwScreenAdjustable: typeof hw.screen_size_pct === "number" && typeof hw.screen_distance_m === "number"

  readonly property color fg: Commons.Color.popups.text
  readonly property color dim: Qt.darker(fg, 1.45)
  readonly property color accent: Commons.Color.accent

  visible: true
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  function plainText(s) {
    return String(s || "").replace(/[<>]/g, "")
  }

  function refresh() {
    if (statusProc.running) statusProc.again = true
    else statusProc.running = true
  }

  function refreshGlasses() {
    if (!root.connected || root.inMaintenance) {
      root.hw = ({ connected: false })
      return
    }
    if (glassesProc.running) glassesProc.again = true
    else glassesProc.running = true
  }

  function refreshProfiles() {
    if (profilesProc.running) profilesProc.again = true
    else profilesProc.running = true
  }

  function refreshOpenData() {
    refresh()
    refreshGlasses()
    refreshProfiles()
    refreshSenseCfg()
  }

  function refreshSenseCfg() {
    if (senseCfgProc.running) senseCfgProc.again = true
    else senseCfgProc.running = true
  }

  function run(args) {
    actionProc.queue.push(["holos-display"].concat(args))
    if (!actionProc.running) actionProc.next()
  }

  function runHolos(args, refreshAfter) {
    holosCmdProc.queue.push({ cmd: ["holos"].concat(args), refreshAfter: refreshAfter || "status" })
    if (!holosCmdProc.running) holosCmdProc.next()
  }

  function setHandsEnabled(on) {
    runHolos(["hands", on ? "on" : "off"], "status")
  }

  function setHandsMode(mode) {
    runHolos(["hands", "mode", mode], "status")
  }

  function setAcousticEnabled(on) {
    runHolos(["acoustic", on ? "on" : "off"], "status")
  }

  function setAcousticMode(mode) {
    runHolos(["acoustic", "mode", mode], "status")
  }

  function setHw(setting, val) {
    if (root.inMaintenance) return
    var patch = {}
    if (setting === "brightness") patch.brightness = Number(val)
    else if (setting === "dimmer") patch.dimmer = String(val)
    else if (setting === "ultrawide") patch.ultrawide = (val === "on" || val === true)
    else if (setting === "stabilizer") patch.stabilizer = (val === "on" || val === true)
    else if (setting === "size") patch.screen_size_pct = Number(val)
    else if (setting === "distance") patch.screen_distance_m = Number(val)
    optimisticHw(patch)
    var refreshAfter = "glasses"
    if (setting === "ultrawide") refreshAfter = "all"
    else if (setting === "size" || setting === "distance") refreshAfter = "screen"
    runHolos(["glasses", "set", setting, String(val)], refreshAfter)
  }

  function applyProfile(id) {
    if (root.inMaintenance) return
    root.activeProfile = id
    runHolos(["profile", "apply", id], "all")
  }

  function openControlPanel(tab) {
    var cmd = tab ? ["holos-panel", "--tab", tab] : ["holos-panel"]
    Quickshell.execDetached(cmd)
    root.close()
  }

  function optimistic(patch) {
    var next = {}
    for (var k in root.info) next[k] = root.info[k]
    for (var p in patch) next[p] = patch[p]
    root.info = next
  }

  function optimisticHw(patch) {
    var next = {}
    for (var k in root.hw) next[k] = root.hw[k]
    for (var p in patch) next[p] = patch[p]
    root.hw = next
  }

  function applyStatus(raw) {
    var parsed
    try { parsed = JSON.parse(raw) } catch (e) { return }
    if (!parsed || typeof parsed !== "object") return
    // A slow holos-display query may have started before a newer socket event.
    if (root.watchedHands) {
      for (var k in root.watchedHands) parsed[k] = root.watchedHands[k]
    }
    var prev = root.info
    var first = !root.known
    root.info = parsed
    root.known = true
    if (first) return
    if (parsed.maintenance === true || prev.maintenance === true) return
    var was = prev.connected === true
    var locked = parsed.locked === true
    var usb = parsed.usb === true
    if (!was && parsed.connected === true) {
      if (!locked) run(["connected"])
    } else if (was && parsed.connected !== true) {
      if (!locked || !usb) run(["disconnected"])
    } else if (was && !locked && (prev.width !== parsed.width || prev.height !== parsed.height)) {
      run(["reapply"])
    }
  }

  function applyGlassesStatus(raw) {
    var parsed
    try { parsed = JSON.parse(raw) } catch (e) { return }
    if (!parsed || typeof parsed !== "object") return
    root.hw = parsed
  }

  function applySenseCfg(raw) {
    var parsed
    try { parsed = JSON.parse(raw) } catch (e) { return }
    if (!parsed || typeof parsed !== "object") return
    root.parallaxEnabled = !!(parsed.parallax && parsed.parallax.enabled === true)
  }

  function applyProfiles(raw) {
    var parsed
    try { parsed = JSON.parse(raw) } catch (e) { return }
    if (!parsed || typeof parsed !== "object") return
    root.activeProfile = typeof parsed.active === "string" ? parsed.active : ""
    var map = parsed.profiles || {}
    var arr = []
    for (var id in map) {
      if (Object.prototype.hasOwnProperty.call(map, id)) {
        var entry = map[id]
        arr.push({ id: id, name: (entry && entry.name) ? entry.name : id })
      }
    }
    root.profileList = arr
  }

  function fmtScale(s) { return Commons.I18n.formatNumber(s, s === 1 ? 0 : 2) }

  Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  onOpenedChanged: {
    if (opened) {
      root.refreshOpenData()
    }
  }

  Component.onCompleted: {
    Watch.attach(root)
    refresh()
  }
  Component.onDestruction: Watch.detach(root)

  readonly property int monitorCount: Hyprland.monitors.values.length
  onMonitorCountChanged: debounce.restart()

  Timer {
    id: debounce
    interval: 600
    onTriggered: {
      root.refresh()
      if (root.opened) root.refreshGlasses()
    }
  }

  // Slow safety-net poll only while connected or open; live worn & hands changes come via senseWatchProc.
  Timer {
    interval: root.opened ? 3000 : 30000
    running: root.connected || root.opened
    repeat: true
    onTriggered: root.refresh()
  }

  Process {
    id: statusProc
    property bool again: false
    command: ["holos-display", "status"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyStatus(text)
    }
    onExited: if (again) { again = false; running = true }
  }

  Process {
    id: glassesProc
    property bool again: false
    command: ["holos", "glasses", "status"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyGlassesStatus(text)
    }
    onExited: if (again) { again = false; running = true }
  }

  Process {
    id: senseCfgProc
    property bool again: false
    command: ["holos", "config", "get", "--json"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applySenseCfg(text)
    }
    onExited: if (again) { again = false; running = true }
  }

  Process {
    id: profilesProc
    property bool again: false
    command: ["holos", "profile", "list", "--json"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.applyProfiles(text)
    }
    onExited: if (again) { again = false; running = true }
  }

  Process {
    id: actionProc
    property var queue: []
    function next() {
      if (queue.length === 0) { root.refresh(); return }
      command = queue.shift()
      running = true
    }
    onExited: next()
  }

  Process {
    id: holosCmdProc
    property var queue: []
    property string lastRefresh: "status"
    function next() {
      if (queue.length === 0) {
        if (lastRefresh === "all") {
          root.refreshOpenData()
          replugRefresh.restart()
        }
        else if (lastRefresh === "cfg") root.refreshSenseCfg()
        else if (lastRefresh === "screen") screenRefresh.restart()
        else if (lastRefresh === "glasses") root.refreshGlasses()
        else root.refresh()
        return
      }
      var item = queue.shift()
      lastRefresh = item.refreshAfter
      command = item.cmd
      running = true
    }
    onExited: next()
  }

  Timer {
    id: replugRefresh
    interval: 2800
    onTriggered: root.refreshOpenData()
  }

  Timer {
    id: screenRefresh
    interval: 700
    onTriggered: root.refreshGlasses()
  }

  function receiveHands(patch) {
    watchedHands = patch
    optimistic(patch)
  }

  function receiveEvent(msg) {
    if (msg.type === "event") {
      if (msg.event === "worn_changed" && typeof msg.worn === "string") {
        optimistic({ worn: msg.worn })
        refresh()
      } else if (msg.event === "hands_state_changed" && !msg.hands) {
        // Compatibility with daemons that sent only a detail string.
        watchedHands = null
        refresh()
      } else if (["maintenance_changed", "acoustic_state_changed", "connected", "disconnected", "config_reloaded"].indexOf(msg.event) !== -1) {
        refresh()
      }
    } else if (msg.type === "state") {
      var patch = { maintenance: !!(msg.maintenance && msg.maintenance.active === true) }
      if (msg.worn && typeof msg.worn.state === "string") patch.worn = msg.worn.state
      if (msg.acoustic && typeof msg.acoustic === "object") {
        patch.acousticEnabled = msg.acoustic.enabled === true
        patch.acousticActive = msg.acoustic.active === true
        if (typeof msg.acoustic.mode === "string") patch.acousticMode = msg.acoustic.mode
      }
      optimistic(patch)
    }
  }

  function startWatch() {
    ownsWatch = true
    if (!senseWatchProc.running) senseWatchProc.running = true
  }

  function stopWatch() {
    ownsWatch = false
    watchRetry.stop()
    senseWatchProc.running = false
  }

  Timer {
    id: watchRetry
    interval: 2000
    onTriggered: if (root.ownsWatch) root.startWatch()
  }

  Process {
    id: senseWatchProc
    command: ["holos", "watch", "--events-only"]
    onExited: {
      if (root.ownsWatch) {
        Watch.offline(root)
        watchRetry.restart()
      }
    }
    stdout: SplitParser {
      onRead: function(line) {
        var msg
        try { msg = JSON.parse(line) } catch (e) { return }
        Watch.deliver(root, msg)
      }
    }
  }

  // Single-color bi-axially symmetrical Holos "Aperture H" vector mark (matches assets/holos-mark-mono.svg).
  component HolosMark: Item {
    id: mark
    property color color: root.fg
    readonly property real s: Math.min(width, height)
    readonly property real ox: (width - s) * 0.5
    readonly property real oy: (height - s) * 0.5

    // Left optical rail (exact D2 symmetry on 64x64 grid)
    Rectangle {
      x: mark.ox + mark.s * (9.0 / 64.0)
      y: mark.oy + mark.s * (10.0 / 64.0)
      width: mark.s * (9.5 / 64.0)
      height: mark.s * (44.0 / 64.0)
      radius: mark.s * (3.0 / 64.0)
      color: mark.color
      antialiasing: true
    }

    // Right optical rail
    Rectangle {
      x: mark.ox + mark.s * (45.5 / 64.0)
      y: mark.oy + mark.s * (10.0 / 64.0)
      width: mark.s * (9.5 / 64.0)
      height: mark.s * (44.0 / 64.0)
      radius: mark.s * (3.0 / 64.0)
      color: mark.color
      antialiasing: true
    }

    // Hollow suspended optical diamond plane (crisp negative space at 16px)
    Shape {
      x: mark.ox
      y: mark.oy
      width: mark.s
      height: mark.s
      antialiasing: true
      preferredRendererType: Shape.CurveRenderer

      ShapePath {
        strokeColor: mark.color
        strokeWidth: mark.s * (4.2 / 64.0)
        joinStyle: ShapePath.RoundJoin
        fillColor: "transparent"
        startX: mark.s * (18.0 / 64.0); startY: mark.s * 0.5
        PathLine { x: mark.s * 0.5; y: mark.s * (19.0 / 64.0) }
        PathLine { x: mark.s * (46.0 / 64.0); y: mark.s * 0.5 }
        PathLine { x: mark.s * 0.5; y: mark.s * (45.0 / 64.0) }
        PathLine { x: mark.s * (18.0 / 64.0); y: mark.s * 0.5 }
      }
    }

    // Central focal dot
    Rectangle {
      readonly property real d: mark.s * (6.2 / 64.0)
      x: mark.ox + (mark.s - d) * 0.5
      y: mark.oy + (mark.s - d) * 0.5
      width: d
      height: d
      radius: d * 0.5
      color: mark.color
      antialiasing: true
    }
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    active: root.opened || root.handsEnabled || root.acousticEnabled
    iconComponent: Component {
      HolosMark {
        width: 64
        height: 64
        color: button.active && button.useActiveColor ? button.activeColor : button.foreground
      }
    }
    tooltipText: root.opened ? "" : (
      (root.connected
        ? strings.t("tooltip.glasses")
            .arg(root.plainText(root.info.aspect || ""))
            .arg(root.info.refresh)
            .arg(root.fmtScale(root.info.scale))
          + (root.wornKnown ? " · " + root.wornLabel : "")
        : strings.t("tooltip.standalone"))
      + " · "
      + (root.handsEnabled
          ? strings.t("tooltip.handsOn").arg(root.plainText(root.handsMode))
          : strings.t("tooltip.handsOff"))
      + " · "
      + (root.acousticEnabled
          ? strings.t("tooltip.acousticOn").arg(root.plainText(root.acousticMode))
          : strings.t("tooltip.acousticOff"))
      + "\n"
      + (root.connected ? strings.t("rightClick.glasses") : strings.t("rightClick.standalone"))
    )
    onPressed: function(b) {
      if (b === Qt.RightButton) {
        if (root.inMaintenance) {
          root.openControlPanel("glasses")
        } else if (root.connected) {
          root.optimistic({ laptop: root.info.laptop === "on" ? "off" : "on" })
          root.run(["laptop", "toggle"])
        } else {
          root.setHandsEnabled(!root.handsEnabled)
        }
      } else {
        root.toggle()
      }
    }
  }

  component Caption: Text {
    textFormat: Text.PlainText
    width: parent ? parent.width : implicitWidth
    wrapMode: Text.Wrap
    color: root.dim
    font.family: Style.font.family
    font.pixelSize: Style.font.caption
  }

  component ValueSlider: Column {
    id: valueSlider
    property string label: ""
    property string valueText: ""
    property alias minimum: slider.minimum
    property alias maximum: slider.maximum
    property alias step: slider.step
    property alias value: slider.value
    readonly property alias liveValue: slider.liveValue
    signal released(int value)

    width: parent ? parent.width : implicitWidth
    spacing: Style.space(4)

    RowLayout {
      width: parent.width
      Text {
        textFormat: Text.PlainText
        text: valueSlider.label
        color: root.fg
        font.family: Style.font.family
        font.pixelSize: Style.font.body
      }
      Item { Layout.fillWidth: true }
      Text {
        textFormat: Text.PlainText
        text: valueSlider.valueText
        color: root.dim
        font.family: Style.font.family
        font.pixelSize: Style.font.caption
      }
    }

    PanelSlider {
      id: slider
      width: parent.width
      bar: root.bar
      integer: true
      onReleased: function(v) { valueSlider.released(Math.round(v)) }
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: button
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: panel.loadedContent
    contentWidth: panel.fittedContentWidth(Style.space(356))
    contentHeight: panel.fittedContentHeight(panel.loadedContentHeight)

    content: PanelKeyCatcher {
      anchors.fill: parent
      implicitHeight: column.implicitHeight
      onCloseRequested: root.close()
      onTabRequested: function(direction) { root.switchPanel(direction) }

      Flickable {
        anchors.fill: parent
        contentWidth: width
        contentHeight: column.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        interactive: contentHeight > height

        Column {
          id: column
          width: parent.width
          spacing: Style.space(12)

          // ---- Header: glyph, model / standalone status, pills, panel launch ----
          Row {
            width: parent.width
            spacing: Style.space(10)

            Rectangle {
              id: badge
              width: Style.space(40)
              height: width
              radius: Style.cornerRadius > 0 ? width / 4 : 0
              color: Qt.rgba(root.accent.r, root.accent.g, root.accent.b, 0.15)
              border.width: 1
              border.color: Qt.rgba(root.accent.r, root.accent.g, root.accent.b, 0.28)
              HolosMark {
                anchors.centerIn: parent
                width: parent.width * 0.72
                height: width
                color: root.accent
              }
            }

            Column {
              width: parent.width - badge.width - gearBtn.width - parent.spacing * 2
              anchors.verticalCenter: parent.verticalCenter
              spacing: Style.space(2)

              Row {
                width: parent.width
                spacing: Style.space(6)
                Text {
                  textFormat: Text.PlainText
                  width: Math.min(implicitWidth, parent.width - (statusPill.visible ? statusPill.width + parent.spacing : 0))
                  anchors.verticalCenter: parent.verticalCenter
                  elide: Text.ElideRight
                  text: root.connected ? (root.info.model || "Holos") : strings.t("standalone.title")
                  color: root.fg
                  font.family: Style.font.family
                  font.pixelSize: Style.font.subtitle
                  font.bold: true
                }
                Rectangle {
                  id: statusPill
                  visible: root.inMaintenance || (root.connected && root.wornKnown) || root.handsEnabled
                  anchors.verticalCenter: parent.verticalCenter
                  implicitWidth: pillRow.implicitWidth + Style.space(10)
                  implicitHeight: pillRow.implicitHeight + Style.space(4)
                  width: implicitWidth
                  height: implicitHeight
                  radius: height / 2
                  readonly property bool pillActive: root.inMaintenance || (root.connected && root.wornKnown ? root.isWorn : root.handsActive)
                  color: root.inMaintenance
                    ? Qt.rgba(0.95, 0.68, 0.22, 0.24)
                    : (pillActive
                      ? Qt.rgba(root.accent.r, root.accent.g, root.accent.b, 0.18)
                      : Qt.rgba(root.fg.r, root.fg.g, root.fg.b, 0.10))
                  Row {
                    id: pillRow
                    anchors.centerIn: parent
                    spacing: Style.space(4)
                    Rectangle {
                      width: Style.space(6)
                      height: width
                      radius: width / 2
                      anchors.verticalCenter: parent.verticalCenter
                      color: root.inMaintenance ? "#f2ad38" : (statusPill.pillActive ? root.accent : root.dim)
                    }
                    Text {
                      textFormat: Text.PlainText
                      text: root.inMaintenance
                        ? "Firmware maintenance"
                        : (root.connected && root.wornKnown
                            ? root.wornLabel
                            : (root.info.handsFailed ? strings.t("hands.failed") : root.handsActive ? strings.t("hands.pillOn") : strings.t("hands.pillSleep")))
                      color: root.inMaintenance ? "#f2ad38" : (statusPill.pillActive ? root.accent : root.dim)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      font.bold: statusPill.pillActive
                    }
                  }
                }
              }

              Text {
                visible: root.connected
                textFormat: Text.PlainText
                text: strings.t("mode").arg(root.info.aspect || "").arg(root.info.width).arg(root.info.height).arg(root.info.refresh)
                color: root.fg
                font.family: Style.font.family
                font.pixelSize: Style.font.body
              }
              Caption {
                text: root.connected
                  ? strings.t("feelsLike").arg(String(root.info.logical || "").replace("x", "×"))
                  : strings.t("standalone.subtitle")
              }
            }

            Button {
              id: gearBtn
              anchors.verticalCenter: parent.verticalCenter
              text: "\u{F0493}"
              tooltipText: strings.t("panel.open")
              foreground: root.fg
              fontFamily: Style.font.family
              fontSize: Style.font.subtitle
              bordered: true
              horizontalPadding: Style.space(8)
              verticalPadding: Style.space(6)
              onClicked: root.openControlPanel("")
            }
          }

          // ---- Hand Control (ALWAYS available: bare laptop OR with AR glasses) ----
          PanelSeparator { foreground: root.fg }

          Column {
            width: parent.width
            spacing: Style.space(8)

            RowLayout {
              width: parent.width
              PanelSectionHeader {
                text: strings.t("section.hands")
                foreground: root.fg
                Layout.alignment: Qt.AlignVCenter
              }
              Item { Layout.fillWidth: true }
              Button {
                text: strings.t("hands.configure")
                foreground: root.fg
                fontFamily: Style.font.family
                fontSize: Style.font.caption
                bordered: false
                horizontalPadding: Style.space(6)
                verticalPadding: Style.space(2)
                onClicked: root.openControlPanel("hands")
              }
            }

            Toggle {
              width: parent.width
              label: strings.t("hands.toggle")
              description: !root.handsEnabled ? strings.t("hands.toggle.descOff")
                : root.info.handsFailed ? strings.t("hands.failed")
                : root.handsActive ? strings.t("hands.toggle.descOn") : strings.t("hands.pillSleep")
              foreground: root.fg
              accent: root.accent
              checked: root.handsEnabled
              onClicked: root.setHandsEnabled(!root.handsEnabled)
            }

            Text {
              visible: root.handsEnabled
              textFormat: Text.PlainText
              text: strings.t("hands.mode")
              color: root.dim
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }

            ButtonGroup {
              visible: root.handsEnabled
              foreground: root.fg
              accent: root.accent
              background: Commons.Color.popups.background
              focusable: false
              options: [
                { value: "desktop", label: strings.t("hands.mode.desktop") },
                { value: "spatial", label: strings.t("hands.mode.spatial") },
                { value: "passthrough", label: strings.t("hands.mode.passthrough") }
              ]
              value: root.handsMode
              onChanged: function(v) { root.setHandsMode(v) }
            }

            Button {
              visible: !root.handsModelsReady
              width: parent.width
              text: strings.t("hands.setup")
              foreground: root.fg
              fontFamily: Style.font.family
              fontSize: Style.font.caption
              bordered: true
              horizontalPadding: Style.space(10)
              verticalPadding: Style.space(5)
              onClicked: root.runHolos(["hands", "setup"], "status")
            }
          }

          // ---- Acoustic Triggers (ALWAYS available: bare laptop OR with AR glasses) ----
          PanelSeparator { foreground: root.fg }

          Column {
            width: parent.width
            spacing: Style.space(8)

            RowLayout {
              width: parent.width
              PanelSectionHeader {
                text: strings.t("section.acoustic")
                foreground: root.fg
                Layout.alignment: Qt.AlignVCenter
              }
              Item { Layout.fillWidth: true }
              Button {
                text: strings.t("acoustic.configure")
                foreground: root.fg
                fontFamily: Style.font.family
                fontSize: Style.font.caption
                bordered: false
                horizontalPadding: Style.space(6)
                verticalPadding: Style.space(2)
                onClicked: root.openControlPanel("acoustic")
              }
            }

            Toggle {
              width: parent.width
              label: strings.t("acoustic.toggle")
              description: root.acousticActive
                ? strings.t("acoustic.toggle.descOn")
                : (root.acousticEnabled ? strings.t("acoustic.toggle.descWarn") : strings.t("acoustic.toggle.descOff"))
              foreground: root.fg
              accent: root.accent
              checked: root.acousticEnabled
              onClicked: root.setAcousticEnabled(!root.acousticEnabled)
            }

            Text {
              visible: root.acousticEnabled
              textFormat: Text.PlainText
              text: strings.t("acoustic.mode")
              color: root.dim
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }

            ButtonGroup {
              visible: root.acousticEnabled
              foreground: root.fg
              accent: root.accent
              background: Commons.Color.popups.background
              focusable: false
              options: [
                { value: "desktop", label: strings.t("hands.mode.desktop") },
                { value: "spatial", label: strings.t("hands.mode.spatial") },
                { value: "passthrough", label: strings.t("hands.mode.passthrough") }
              ]
              value: root.acousticMode
              onChanged: function(v) { root.setAcousticMode(v) }
            }
          }

          // ---- Profiles quick switcher --------------------------------------
          PanelSeparator {
            visible: root.profileList.length > 0
            foreground: root.fg
          }

          Column {
            visible: root.profileList.length > 0
            width: parent.width
            spacing: Style.space(6)

            RowLayout {
              width: parent.width
              PanelSectionHeader {
                text: strings.t("section.profiles")
                foreground: root.fg
                Layout.alignment: Qt.AlignVCenter
              }
              Item { Layout.fillWidth: true }
              Button {
                text: strings.t("profiles.manage")
                foreground: root.fg
                fontFamily: Style.font.family
                fontSize: Style.font.caption
                bordered: false
                horizontalPadding: Style.space(6)
                verticalPadding: Style.space(2)
                onClicked: root.openControlPanel("profiles")
              }
            }

            Flow {
              width: parent.width
              spacing: Style.space(6)

              Repeater {
                model: root.profileList
                delegate: Button {
                  required property var modelData
                  text: root.plainText(modelData.name)
                  foreground: root.fg
                  fontFamily: Style.font.family
                  fontSize: Style.font.caption
                  bordered: true
                  selected: modelData.id === root.activeProfile
                  horizontalPadding: Style.space(10)
                  verticalPadding: Style.space(4)
                  onClicked: root.applyProfile(modelData.id)
                }
              }
            }
          }

          // ---- Optics (Brightness + Electrochromic Dimming) -----------------
          PanelSeparator {
            visible: root.connected && root.hwConnected
            foreground: root.fg
          }

          Column {
            visible: root.connected && root.hwConnected
            width: parent.width
            spacing: Style.space(8)

            PanelSectionHeader { text: strings.t("section.optics"); foreground: root.fg }

            RowLayout {
              width: parent.width
              Text {
                textFormat: Text.PlainText
                text: strings.t("brightness")
                color: root.fg
                font.family: Style.font.family
                font.pixelSize: Style.font.body
              }
              Item { Layout.fillWidth: true }
              Text {
                textFormat: Text.PlainText
                text: Math.round(brightnessSlider.value) + " / " + root.hwBrightnessMax
                color: root.dim
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }
            }

            PanelSlider {
              id: brightnessSlider
              width: parent.width
              bar: root.bar
              minimum: 0
              maximum: root.hwBrightnessMax
              step: 1
              integer: true
              value: root.hwBrightness
              onReleased: function(v) { root.setHw("brightness", Math.round(v)) }
            }

            Text {
              visible: root.hwDimmer !== ""
              textFormat: Text.PlainText
              text: strings.t("dimmer")
              color: root.dim
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }

            ButtonGroup {
              visible: root.hwDimmer !== ""
              foreground: root.fg
              accent: root.accent
              background: Commons.Color.popups.background
              focusable: false
              options: [
                { value: "clear", label: strings.t("dimmer.clear") },
                { value: "shade", label: strings.t("dimmer.shade") },
                { value: "theater", label: strings.t("dimmer.theater") }
              ]
              value: root.hwDimmer
              onChanged: function(v) { root.setHw("dimmer", v) }
            }
          }

          // ---- Spatial Screen (UltraWide, Stabilizer, Recenter) -------------
          PanelSeparator {
            visible: root.connected && root.hwConnected
            foreground: root.fg
          }

          Column {
            visible: root.connected && root.hwConnected
            width: parent.width
            spacing: Style.space(6)

            RowLayout {
              width: parent.width
              PanelSectionHeader {
                text: strings.t("section.spatial")
                foreground: root.fg
                Layout.alignment: Qt.AlignVCenter
              }
              Item { Layout.fillWidth: true }
              Button {
                text: strings.t("recenter")
                foreground: root.fg
                fontFamily: Style.font.family
                fontSize: Style.font.caption
                bordered: true
                horizontalPadding: Style.space(8)
                verticalPadding: Style.space(3)
                onClicked: root.runHolos(["glasses", "recenter"], "glasses")
              }
            }

            ValueSlider {
              visible: root.hwScreenAdjustable
              label: strings.t("size")
              valueText: strings.t("size.value").arg(Commons.I18n.formatNumber(Math.round(liveValue), 0))
              minimum: root.hw.screen_size_min_pct || 80
              maximum: root.hw.screen_size_max_pct || 130
              step: 5
              value: root.hw.screen_size_pct || 100
              onReleased: function(v) { root.setHw("size", v) }
            }

            ValueSlider {
              visible: root.hwScreenAdjustable
              label: strings.t("distance")
              valueText: strings.t("distance.value").arg(Commons.I18n.formatNumber(Math.round(liveValue) / 10, 1))
              minimum: Math.round((root.hw.screen_distance_min_m || 1) * 10)
              maximum: Math.round((root.hw.screen_distance_max_m || 10) * 10)
              step: 5
              value: Math.round((root.hw.screen_distance_m || 4) * 10)
              onReleased: function(v) { root.setHw("distance", (v / 10).toFixed(1)) }
            }

            Toggle {
              visible: typeof root.hw.ultrawide === "boolean"
              width: parent.width
              label: strings.t("ultrawide")
              description: strings.t("ultrawide.desc")
              foreground: root.fg
              accent: root.accent
              checked: root.hwUltraWide
              onClicked: root.setHw("ultrawide", checked ? "off" : "on")
            }

            Toggle {
              visible: typeof root.hw.stabilizer === "boolean"
              width: parent.width
              label: strings.t("stabilizer")
              description: strings.t("stabilizer.desc")
              foreground: root.fg
              accent: root.accent
              checked: root.hwStabilizer
              onClicked: root.setHw("stabilizer", checked ? "off" : "on")
            }

            Toggle {
              width: parent.width
              label: strings.t("parallax")
              description: strings.t("parallax.desc")
              foreground: root.fg
              accent: root.accent
              checked: root.parallaxEnabled
              onClicked: {
                var next = !root.parallaxEnabled
                root.parallaxEnabled = next
                root.runHolos(["config", "set", "parallax.enabled", next ? "true" : "false"], "cfg")
              }
            }
          }

          PanelSeparator {
            visible: root.connected
            foreground: root.fg
          }

          // ---- Screens -------------------------------------------------------
          Column {
            visible: root.connected
            width: parent.width
            spacing: Style.space(6)
            PanelSectionHeader { text: strings.t("section.screens"); foreground: root.fg }
            Toggle {
              width: parent.width
              label: strings.t("laptop")
              description: strings.t("laptop.desc")
              foreground: root.fg
              accent: root.accent
              checked: root.info.laptop === "on"
              onClicked: { root.optimistic({ laptop: checked ? "off" : "on" }); root.run(["laptop", "toggle"]) }
            }
            Toggle {
              width: parent.width
              label: strings.t("mirror")
              description: strings.t("mirror.desc")
              foreground: root.fg
              accent: root.accent
              checked: root.info.mirror === "on"
              onClicked: { root.optimistic({ mirror: checked ? "off" : "on" }); root.run(["mirror", "toggle"]) }
            }
            Toggle {
              width: parent.width
              label: strings.t("auto")
              description: strings.t("auto.desc")
              foreground: root.fg
              accent: root.accent
              checked: root.info.auto === "on"
              onClicked: { root.optimistic({ auto: checked ? "off" : "on" }); root.run(["auto", "toggle"]) }
            }
          }

          PanelSeparator {
            visible: root.connected
            foreground: root.fg
          }

          // ---- Scale ---------------------------------------------------------
          Column {
            visible: root.connected
            width: parent.width
            spacing: Style.space(8)
            PanelSectionHeader { text: strings.t("section.scale"); foreground: root.fg }
            ButtonGroup {
              foreground: root.fg
              accent: root.accent
              background: Commons.Color.popups.background
              focusable: false
              options: [
                { value: "1", label: Commons.I18n.formatNumber(1, 0) },
                { value: "1.25", label: Commons.I18n.formatNumber(1.25, 2) },
                { value: "1.333", label: Commons.I18n.formatNumber(1.33, 2) },
                { value: "1.5", label: Commons.I18n.formatNumber(1.5, 1) }
              ]
              value: {
                var s = root.info.scale || 0
                var opts = ["1", "1.25", "1.333", "1.5"]
                for (var i = 0; i < opts.length; i++) if (Math.abs(s - parseFloat(opts[i])) < 0.01) return opts[i]
                return ""
              }
              onChanged: function(v) { root.optimistic({ scale: parseFloat(v) }); root.run(["scale", v]) }
            }
            Caption { text: strings.t("scale.hint") }
          }

          PanelSeparator {
            visible: root.connected
            foreground: root.fg
          }

          // ---- Refresh rate --------------------------------------------------
          Column {
            visible: root.connected
            width: parent.width
            spacing: Style.space(8)
            PanelSectionHeader { text: strings.t("section.refresh"); foreground: root.fg }
            ButtonGroup {
              foreground: root.fg
              accent: root.accent
              background: Commons.Color.popups.background
              focusable: false
              options: {
                var o = [{ value: "max", label: strings.t("rate.auto") }]
                for (var i = 0; i < root.rates.length; i++)
                  o.push({ value: String(root.rates[i]), label: strings.t("rate.hz").arg(root.rates[i]) })
                if (root.prefUnavailable)
                  o.push({ value: root.ratePref, label: strings.t("rate.hz").arg(root.ratePref) })
                return o
              }
              value: root.ratePref
              onChanged: function(v) { root.optimistic({ ratePref: v }); root.run(["rate", v]) }
            }
            Caption {
              text: root.prefUnavailable
                ? strings.t("rate.saved").arg(root.ratePref).arg(root.info.refresh)
                : (root.maxRate < 120 ? strings.t("rate.hint120") : strings.t("rate.hintAuto"))
            }
          }

          PanelSeparator { foreground: root.fg }

          // ---- Full Control Panel footer button ------------------------------
          Button {
            width: parent.width
            text: "\u{F0493}  " + strings.t("panel.button")
            foreground: root.fg
            fontFamily: Style.font.family
            fontSize: Style.font.body
            bordered: true
            horizontalPadding: Style.space(10)
            verticalPadding: Style.space(6)
            onClicked: root.openControlPanel("")
          }
        }
      }
    }
  }
}
