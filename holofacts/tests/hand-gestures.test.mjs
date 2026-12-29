import assert from "node:assert/strict";
import test from "node:test";

import { HeadTrackerClient, HolofactHud, bindHandGestures } from "../runtime/holofact-core.js";
import { applyHandOrbit } from "../runtime/holofact-stereo.js";
import { HandPeek, computeLayerShiftPx } from "../runtime/holofact-layers.js";

test("pinch drag moves the damped orbit targets and bounds vertical rotation", () => {
  const orbit = { targetTheta: 0, targetPhi: 1.5, targetRadius: 4, theta: 0, phi: 1.5 };
  applyHandOrbit(orbit, { kind: "pinch_drag", delta: [0.02, -0.02, 0] });
  assert.equal(orbit.targetTheta, -0.1);
  assert.equal(orbit.targetPhi, 1.57);
  assert.equal(orbit.theta, 0);
  assert.equal(orbit.phi, 1.5);
  for (let i = 0; i < 50; i++) applyHandOrbit(orbit, { kind: "pinch_drag", delta: [NaN, 1] });
  assert.equal(orbit.targetPhi, 0.22);
  assert.equal(orbit.targetTheta, -0.1);
  assert.equal(orbit.targetRadius, 4);
});

test("two-hand spread and reversal change camera distance within wheel limits", () => {
  const orbit = { targetRadius: 4 };
  const zoom = (dz, kind = "two_hand_zoom") => applyHandOrbit(orbit, { kind, delta: [0, 0, dz] });
  zoom(0.05);
  assert.ok(orbit.targetRadius < 4);
  zoom(-0.05, "two_hand_explode");
  assert.ok(Math.abs(orbit.targetRadius - 4) < 1e-10);
  for (let i = 0; i < 50; i++) zoom(1);
  assert.equal(orbit.targetRadius, 0.9);
  for (let i = 0; i < 50; i++) zoom(-1);
  assert.equal(orbit.targetRadius, 18);
  applyHandOrbit(orbit, null);
  applyHandOrbit(orbit, { kind: "wrist_dial", delta: [0, 0, 1] });
  assert.equal(orbit.targetRadius, 18);
});

test("layer peek eases in, preserves disparity, leaves text fixed and returns to rest", () => {
  const peek = new HandPeek();
  for (let i = 0; i < 10; i++) peek.ingest({ kind: "pinch_drag", delta: [0.05, -0.05] });
  peek.update(0.05);
  assert.ok(peek.x > 0 && peek.x < 0.35);
  assert.equal(peek.x, -peek.y);
  const shift = (eyeSign, depth) => computeLayerShiftPx({ depth, eyeSign, headX: peek.x, headY: peek.y });
  assert.equal(shift(1, 0).dx, 0);
  assert.equal(shift(1, 0).dy, 0);
  assert.equal(shift(1, 1).dy, shift(-1, 1).dy);
  assert.ok(Math.abs(shift(1, 1).dx - shift(-1, 1).dx + 18) < 1e-10);
  peek.ingest(null);
  peek.update(1);
  assert.ok(Math.abs(peek.x) < 0.00001);
  assert.ok(Math.abs(peek.y) < 0.00001);
});

test("swipes are edge-triggered with cooldown, game mode receives only raw input", (t) => {
  let now = 0;
  t.mock.method(performance, "now", () => now);
  const tracker = new HeadTrackerClient();
  const steps = [];
  let motion;
  let received;
  let hud;
  const viewer = {
    hud: { setHands: (hands) => { hud = hands; } },
    onHands: (fn) => tracker.onHands(fn),
    nextStep: () => steps.push(1),
    prevStep: () => steps.push(-1),
  };
  bindHandGestures(viewer, (gesture) => { motion = gesture; });
  const unsubscribe = viewer.onHands((frame) => { received = frame; });
  const send = (kind, extra = {}) => tracker._emitHands({
    type: "hands", mode: "spatial", hands: [{ id: 0 }], active: true,
    gesture: { kind, active: true }, ...extra,
  });
  send("swipe_left");
  now = 1000;
  send("swipe_left"); // held
  send("none");
  send("swipe_right");
  now += 10;
  send("swipe_left"); // cooldown
  now += 1000;
  send("swipe_right", { sleeping: true });
  send("swipe_left", { active: false });
  send("swipe_right", { mode: "desktop" });
  assert.equal(motion, null);
  viewer.gameMode = true;
  send("swipe_left");
  assert.deepEqual(steps, [-1, 1]);
  assert.equal(received.gesture.kind, "swipe_left");
  assert.equal(hud, received.hands);
  assert.equal(motion, null);
  unsubscribe();
  send("pinch_drag");
  assert.equal(received.gesture.kind, "swipe_left");
  tracker.dispose();
  assert.equal(tracker.handListeners.size, 0);
});

test("HUD draws 21 identical joints per eye and hides on missing or incomplete landmarks", () => {
  const makeEye = () => {
    const joints = [];
    const ctx = {
      clearRect() {}, beginPath() {}, moveTo() {}, lineTo() {}, stroke() {}, fill() {},
      arc(x, y) { joints.push([x, y]); },
    };
    return { joints, ghost: { width: 352, height: 192, hidden: true, getContext: () => ctx } };
  };
  const eyes = [makeEye(), makeEye()];
  const hud = Object.assign(Object.create(HolofactHud.prototype), { eyes, hands: [] });
  const landmarks = Array.from({ length: 21 }, (_, i) => [i / 21, (i % 5) / 5, 0.1]);
  hud.setHands([{ landmarks }]);
  assert.deepEqual(eyes[0].joints, eyes[1].joints);
  assert.equal(eyes[0].joints.length, 21);
  assert.ok(eyes.every((eye) => !eye.ghost.hidden));
  hud.setHands([]);
  assert.ok(eyes.every((eye) => eye.ghost.hidden));
  hud.setHands([{ landmarks: landmarks.slice(1) }]);
  assert.ok(eyes.every((eye) => eye.ghost.hidden));
});
