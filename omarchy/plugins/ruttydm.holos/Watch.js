.pragma library

// One widget is instantiated per monitor. The oldest live instance owns the
// child process. All widgets consume the same camera state and events.
var widgets = []
var latest = null

function attach(widget) {
  if (widgets.indexOf(widget) !== -1) return
  widgets.push(widget)
  if (latest) widget.receiveHands(latest)
  if (widgets.length === 1) widget.startWatch()
}

function detach(widget) {
  var index = widgets.indexOf(widget)
  if (index < 0) return
  widgets.splice(index, 1)
  if (index === 0) {
    widget.stopWatch()
    if (widgets.length) widgets[0].startWatch()
    else latest = null
  }
}

function deliver(widget, msg) {
  if (widgets[0] !== widget || !msg) return
  if (msg.hands && (msg.type === "state" || msg.event === "hands_state_changed")) {
    var h = msg.hands
    latest = {
      handsEnabled: h.enabled === true,
      handsActive: h.enabled === true && h.active === true && !h.sleeping,
      handsMode: typeof h.mode === "string" ? h.mode : "desktop",
      handsModelsReady: h.models_ready !== false,
      handsSleeping: h.sleeping === true,
      handsFailed: !!h.error
    }
    widgets.forEach(function(w) { w.receiveHands(latest) })
  }
  widgets.forEach(function(w) { w.receiveEvent(msg) })
}

function offline(widget) {
  if (widgets[0] !== widget) return
  latest = { handsEnabled: false, handsActive: false, handsSleeping: false,
             handsFailed: false, handsMode: "desktop", handsModelsReady: true }
  widgets.forEach(function(w) { w.receiveHands(latest) })
}
