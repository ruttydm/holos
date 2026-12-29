import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import test from "node:test"

const source = readFileSync(new URL("../omarchy/plugins/ruttydm.holos/Watch.js", import.meta.url), "utf8")
const watch = {}
runInNewContext(source.replace(/^\.pragma library/, ""), watch)

test("one watcher serves all monitors and hands off on destruction", () => {
  let running = 0
  function widget() {
    return {
      startWatch() { assert.equal(++running, 1) },
      stopWatch() { assert.equal(--running, 0) },
      receiveHands(h) { this.hands = h },
      receiveEvent(msg) { this.event = msg.event }
    }
  }
  const a = widget(), b = widget()
  watch.attach(a)
  watch.attach(a)
  watch.deliver(a, { type: "state", hands: { enabled: true, active: true } })
  watch.attach(b)
  assert.equal(running, 1)
  assert.equal(b.hands.handsActive, true)
  watch.deliver(a, { event: "hands_state_changed", hands: { enabled: true, active: true, sleeping: true } })
  assert.equal(a.hands.handsActive, false)
  assert.equal(b.hands.handsSleeping, true)
  watch.detach(a)
  watch.offline(a)
  assert.equal(b.hands.handsEnabled, true)
  watch.offline(b)
  assert.equal(b.hands.handsEnabled, false)
  watch.deliver(b, { event: "hands_state_changed", hands: { enabled: true, error: "busy" } })
  assert.equal(b.hands.handsFailed, true)
  watch.detach(b)
  assert.equal(running, 0)
  assert.equal(watch.latest, null)
})
