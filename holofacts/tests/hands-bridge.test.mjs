import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";
import test from "node:test";

import { HeadTrackerClient } from "../runtime/holofact-core.js";
import { DisplayLifecycle, resolveHolosCommands } from "../lib/lifecycle.mjs";
import {
  SenseWsBridge,
  compactHandsMessage,
  compactSenseMessage,
  defaultSenseSocketPath,
  resolveHolosSocketPath,
} from "../lib/ws-bridge.mjs";

const state = {
  type: "state", ts_ms: 123, connected: true, worn: { worn: true },
  hands: {
    enabled: true, active: true, mode: "desktop", source: "webcam", sleeping: false, fps: 30,
    hands: [{ id: 1, landmarks: Array.from({ length: 21 }, (_, i) => [i / 21, 0.4, 0.1]) }],
    gesture: { kind: "pinch_drag", active: true, delta: [0.01, 0, 0] },
  },
};

function runtimeDir(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "holos-test-"));
  const old = process.env.XDG_RUNTIME_DIR;
  process.env.XDG_RUNTIME_DIR = dir;
  t.after(() => {
    if (old === undefined) delete process.env.XDG_RUNTIME_DIR;
    else process.env.XDG_RUNTIME_DIR = old;
    fs.rmSync(dir, { force: true, recursive: true });
  });
  return dir;
}

test("socket discovery prefers Holos, falls back to legacy, and honors XDG_RUNTIME_DIR", (t) => {
  const dir = runtimeDir(t);
  const old = path.join(dir, "xreal-sense.sock");
  const current = path.join(dir, "holos.sock");
  assert.equal(defaultSenseSocketPath(), old);
  fs.writeFileSync(old, "");
  assert.equal(resolveHolosSocketPath(), old);
  fs.writeFileSync(current, "");
  assert.equal(defaultSenseSocketPath(), current);
  assert.equal(resolveHolosSocketPath(), current);
  delete process.env.XDG_RUNTIME_DIR;
  assert.equal(path.dirname(defaultSenseSocketPath()), "/run/user/" + process.getuid());
});

test("lifecycle independently resolves executable Holos and display CLIs on PATH", async (t) => {
  const dir = runtimeDir(t);
  const holos = path.join(dir, "holos");
  fs.writeFileSync(holos, "", { mode: 0o600 });
  assert.deepEqual(resolveHolosCommands(dir), { holosCmd: "xreal-sense", displayCmd: "xreal" });
  fs.chmodSync(holos, 0o700);
  assert.deepEqual(resolveHolosCommands(dir), { holosCmd: "holos", displayCmd: "xreal" });
  fs.writeFileSync(path.join(dir, "holos-display"), "", { mode: 0o700 });
  const calls = [];
  const lc = new DisplayLifecycle({
    searchPath: dir,
    runCmd: async (cmd) => {
      calls.push(cmd);
      return { ok: true, stdout: cmd === "hyprctl" ? '[{"name":"eDP-1","width":1200}]' : "{}" };
    },
  });
  await lc.getGlassesStatus();
  await lc.ensureLaptopSafetyOn();
  assert.deepEqual(calls, ["holos", "holos-display", "hyprctl"]);
});

test("compact hands keeps landmarks, gesture and timestamp separate from pose and events", () => {
  assert.deepEqual(compactHandsMessage(state), {
    type: "hands", enabled: true, active: true, mode: "desktop", fps: 30, sleeping: false,
    hands: state.hands.hands, gesture: state.hands.gesture, ts: 123,
  });
  assert.deepEqual(compactSenseMessage(state), {
    type: "pose", connected: true, worn: true, quat: [1, 0, 0, 0], rel: [0, 0, 0], gyro: [0, 0, 0], ts: 123,
  });
  for (const raw of [null, {}, { type: "state" }, { type: "state", hands: [] }, { ...state, type: "event" }]) {
    assert.equal(compactHandsMessage(raw), null);
  }
  assert.deepEqual(compactHandsMessage({ type: "state", ts_ms: 0, hands: {} }), {
    type: "hands", enabled: false, active: false, mode: "desktop", fps: 0, sleeping: false,
    hands: [], gesture: null, ts: 0,
  });
});

async function mockHolos(t) {
  const dir = runtimeDir(t);
  const commands = [];
  const sockets = new Set();
  let subscription;
  const daemon = net.createServer((sock) => {
    sockets.add(sock);
    sock.once("close", () => sockets.delete(sock));
    createInterface({ input: sock }).on("line", (line) => {
      const cmd = JSON.parse(line);
      if (cmd.cmd === "subscribe") subscription = sock;
      commands.push(cmd);
    });
  });
  daemon.listen(path.join(dir, "holos.sock"));
  await once(daemon, "listening");
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    daemon.close();
  });
  return {
    commands,
    publish: (hands) => subscription.write(JSON.stringify({ ...state, hands }) + "\n"),
    disconnect: () => subscription.end(),
  };
}

async function startBridge(t, options) {
  const mock = await mockHolos(t);
  const bridge = new SenseWsBridge(options);
  const server = http.createServer();
  server.on("upgrade", (req, sock) => bridge.handleUpgrade(req, sock));
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(async () => {
    await bridge.stop();
    server.close();
  });
  bridge.start();
  await t.waitFor(() => assert.ok(mock.commands.length > 0));
  const wsUrl = "ws://127.0.0.1:" + server.address().port + "/ws/pose";
  const connect = () => {
    const ws = new WebSocket(wsUrl);
    const messages = [];
    ws.onmessage = (ev) => messages.push(JSON.parse(ev.data));
    return { ws, messages };
  };
  return { ...mock, bridge, connect, wsUrl };
}

test("v2 subscription relays and caches both frames, forwards validated hands_set and clears stale hands", async (t) => {
  const { commands, publish, connect, disconnect } = await startBridge(t);
  assert.deepEqual(commands[0], {
    cmd: "subscribe", rate_hz: 60, events_only: false, topics: ["pose", "hands", "gestures", "acoustic"],
  });
  const { ws, messages } = connect();
  await once(ws, "open");
  publish(state.hands);
  await t.waitFor(() => assert.ok(messages.length === 2));
  assert.deepEqual(messages, [compactSenseMessage(state), compactHandsMessage(state)]);
  const late = connect();
  await t.waitFor(() => assert.ok(late.messages.length === 2));
  assert.deepEqual(late.messages, messages);
  ws.send(JSON.stringify({ cmd: "hands_set", enabled: "yes", mode: "invalid" }));
  ws.send(JSON.stringify({ cmd: "hands_set", enabled: false, extra: "ignored" }));
  ws.send(JSON.stringify({ cmd: "hands_set", mode: "desktop" }));
  ws.send(JSON.stringify({ cmd: "hands_set", mode: "spatial", enabled: true }));
  await t.waitFor(() => assert.ok(commands.length >= 4));
  assert.deepEqual(commands.slice(1), [
    { cmd: "hands_set", enabled: false },
    { cmd: "hands_set", mode: "desktop" },
    { cmd: "hands_set", mode: "spatial", enabled: true },
  ]);
  disconnect();
  await t.waitFor(() => assert.ok(messages.length === 3));
  assert.deepEqual(messages[2].hands, []);
  assert.equal(messages[2].active, false);
});

test("auto-spatial leaves disabled tracking off, changes only mode once and restores desktop once", async (t) => {
  const { commands, publish, bridge } = await startBridge(t, { autoSpatialHands: true });
  publish({ enabled: false, mode: "desktop" });
  await t.waitFor(() => assert.ok(bridge.lastHandsJson));
  assert.equal(commands.length, 1);
  publish(state.hands);
  publish(state.hands);
  await t.waitFor(() => assert.ok(commands.length >= 2));
  publish({ enabled: false, mode: "spatial" });
  await t.waitFor(() => assert.equal(JSON.parse(bridge.lastHandsJson).enabled, false));
  await bridge.stop();
  await bridge.stop();
  await t.waitFor(() => assert.ok(commands.length >= 3));
  assert.deepEqual(commands.slice(1), [
    { cmd: "hands_set", mode: "spatial" }, { cmd: "hands_set", mode: "desktop" },
  ]);
});

test("explicit --hands works without head tracking and restores a disabled tracker", async (t) => {
  const { commands, publish, bridge } = await startBridge(t, { enableHands: true, headTrack: false });
  publish({ enabled: false, mode: "desktop" });
  await t.waitFor(() => assert.ok(bridge.lastHandsJson));
  assert.equal(bridge.lastPoseJson, null);
  await bridge.stop();
  await t.waitFor(() => assert.ok(commands.length >= 3));
  assert.deepEqual(commands.slice(1), [
    { cmd: "hands_set", enabled: true, mode: "spatial" },
    { cmd: "hands_set", enabled: false, mode: "desktop" },
  ]);
});

test("no auto-spatial override when tracking is already spatial", async (t) => {
  const { commands, publish, bridge } = await startBridge(t, { autoSpatialHands: true });
  publish({ ...state.hands, mode: "spatial" });
  await t.waitFor(() => assert.ok(bridge.lastHandsJson));
  await bridge.stop();
  assert.equal(commands.length, 1);
});

test("crash recovery replays the saved hand override before removing the display state", async (t) => {
  const { commands } = await mockHolos(t);
  const lc = new DisplayLifecycle({ runCmd: async () => ({ ok: true, stdout: "[]" }), log: () => {} });
  lc.writeState({ pid: 99999999, restore2d: false });
  lc.saveHandsOverride({ enabled: false, mode: "desktop" });
  assert.equal(await lc.recoverStaleIfNeeded(), true);
  await t.waitFor(() => assert.ok(commands.length === 1));
  assert.deepEqual(commands[0], { cmd: "hands_set", enabled: false, mode: "desktop" });
  assert.equal(fs.existsSync(lc.stateFile), false);
});

test("viewer --hands restores disabled tracking on SIGTERM with --no-head-track", async (t) => {
  const { commands, publish } = await mockHolos(t);
  const dir = process.env.XDG_RUNTIME_DIR;
  const browser = path.join(dir, "browser");
  fs.writeFileSync(browser, "#!" + process.execPath + "\nsetInterval(() => {}, 1000);\n", { mode: 0o700 });
  const child = spawn(process.execPath, [
    path.join(import.meta.dirname, "../bin/holofact-view"),
    "--mode", "mono", "--hands", "--no-head-track", "--browser", browser,
    path.join(import.meta.dirname, "../templates/layers-architecture.html"),
  ], {
    env: { ...process.env, PATH: dir, TMPDIR: dir },
    stdio: "ignore",
  });
  t.after(() => child.kill());
  const exit = once(child, "exit");
  await t.waitFor(() => assert.equal(commands[0]?.cmd, "subscribe"));
  publish({ enabled: false, mode: "desktop" });
  await t.waitFor(() => assert.equal(commands[1]?.enabled, true));
  child.kill("SIGTERM");
  assert.deepEqual(await exit, [0, null]);
  await t.waitFor(() => assert.equal(commands.length, 3));
  assert.deepEqual(commands.slice(1), [
    { cmd: "hands_set", enabled: true, mode: "spatial" },
    { cmd: "hands_set", enabled: false, mode: "desktop" },
  ]);
  assert.equal(fs.existsSync(path.join(dir, "holofact-view.state.json")), false);
});

test("runtime delivers hands over the shared WebSocket, unsubscribes and clears on disconnect", async (t) => {
  const { wsUrl, publish, bridge } = await startBridge(t);
  const tracker = new HeadTrackerClient({ wsUrl });
  t.after(() => tracker.dispose());
  const frames = [];
  tracker.onHands((frame) => frames.push(frame));
  let count = 0;
  const unsubscribe = tracker.onHands(() => count++);
  tracker.start();
  await once(tracker.ws, "open");
  publish({ ...state.hands, mode: "spatial" });
  await t.waitFor(() => assert.equal(frames.length, 1));
  assert.equal(tracker.getPose().active, true);
  assert.deepEqual(frames[0].hands, state.hands.hands);
  assert.deepEqual(frames[0].gesture, state.hands.gesture);
  unsubscribe();
  await bridge.stop();
  await t.waitFor(() => assert.equal(frames.length, 2));
  assert.deepEqual(frames[1].hands, []);
  assert.equal(count, 1);
});
