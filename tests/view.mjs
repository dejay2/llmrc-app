// The live view in a real browser: an agent and a person take turns.
//   node --experimental-websocket tests/view.mjs <llmrc>
// Needs Linux with Xvfb, xterm and Google Chrome. Takes about a minute.
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const program = path.resolve(process.argv[2]), dir = fs.mkdtempSync(path.join(os.tmpdir(), "llmrc-view-"));
const display = ":78", port = 9333;
const env = who => ({ ...process.env, DISPLAY: display, LLMRC_HOME: path.join(dir, who) });
const running = [];
const sleep = ms => new Promise(r => setTimeout(r, ms));
const start = (what, args, options = {}) => { const p = spawn(what, args, { stdio: "ignore", ...options }); running.push(p); return p; };
const run = (who, ...args) => {
  const r = spawnSync(program, args, { env: env(who), encoding: "utf8" });
  return r.stdout + r.stderr;
};
const check = (what, is, but = "") => {
  if (!is) throw Error(`not so: ${what} ${but}`);
  console.log(`ok: ${what}`);
};

try {
  start("Xvfb", [display, "-screen", "0", "1280x720x24"]);
  await sleep(1500);
  const typed = path.join(dir, "typed");
  start("xterm", ["-geometry", "200x50+0+0", "-e", `stty raw -echo; cat > ${typed}`], { env: env("office") });
  for (const who of ["office", "me"]) run(who, "relay", "none");
  start(program, ["host", "--service"], { env: env("office") });
  await sleep(3000);
  run("me", "add", run("office", "pair").match(/llmrc-[a-z2-7]{50,}/)[0], "--name", "office", "--mine");
  const view = start(program, ["view", "office", "--no-open"], { env: env("me"), stdio: "pipe" });
  const url = await new Promise(r => {
    let said = "";
    view.stdout.on("data", d => { said += d; const m = said.match(/http:\S+/); if (m) r(m[0]); });
  });
  start("google-chrome", ["--headless=new", "--no-sandbox", `--remote-debugging-port=${port}`, `--user-data-dir=${dir}/chrome`, "--window-size=1300,800", "about:blank"]);
  let tab;
  for (let i = 0; i < 60 && !tab; i++) {
    await sleep(300);
    const all = await fetch(`http://127.0.0.1:${port}/json`).then(r => r.json()).catch(() => []);
    tab = all.find(t => t.type === "page");
  }
  const ws = new WebSocket(tab.webSocketDebuggerUrl);
  await new Promise(r => { ws.onopen = r; });
  const waiting = new Map();
  let next = 0;
  ws.onmessage = e => { const m = JSON.parse(e.data); waiting.get(m.id)?.(m.result); };
  const ask = (method, params = {}) => new Promise(r => { waiting.set(++next, r); ws.send(JSON.stringify({ id: next, method, params })); });
  const js = async expression => (await ask("Runtime.evaluate", { expression, awaitPromise: true })).result.value;
  const info = () => js(`document.getElementById("info").textContent`);
  const mouse = type => ask("Input.dispatchMouseEvent", { type, x: 500, y: 400, button: type === "mouseMoved" ? "none" : "left", clickCount: 1 });
  const key = (type, code, key, modifiers = 0) => ask("Input.dispatchKeyEvent", { type, code, key, modifiers, text: type === "keyDown" && key.length === 1 ? key : undefined });
  const held = () => run("me", "move", "office", "5", "5").includes("HUMAN_IN_CONTROL");
  const free = async () => { for (let i = 0; i < 60; i++) { if (!held()) return; await sleep(300); } throw Error("control is never given back"); };
  const heard = () => fs.readFileSync(typed, "latin1");

  run("me", "shot", "office", "-o", path.join(dir, "a.png"));
  await ask("Page.navigate", { url });
  await sleep(3000);
  check("it shows the picture", (await info()).startsWith("Watching. Click"), await info());
  check("the picture fits, with the buttons in sight", await js(`(() => { const c = document.getElementById("c"); return document.documentElement.scrollHeight <= innerHeight && Math.abs(c.clientWidth / c.clientHeight - 16 / 9) < 0.02; })()`));
  await mouse("mouseMoved");
  await js(`document.getElementById("c").focus()`);
  await key("keyDown", "AltLeft", "Alt", 1);
  await key("keyUp", "AltLeft", "Alt");
  await key("keyDown", "Tab", "Tab");
  await key("keyUp", "Tab", "Tab");
  await sleep(500);
  check("watching, Alt and Tab leave the agent alone", !held());

  await mouse("mousePressed");
  await mouse("mouseReleased");
  await sleep(1200);
  check("a click gives control", (await info()).startsWith("You are in control") && held(), await info());
  const since = Date.now();
  await key("keyDown", "Digit1", "1");
  await key("keyDown", "ShiftLeft", "Shift", 8);
  await key("keyUp", "Digit1", "!", 8);
  await key("keyUp", "ShiftLeft", "Shift");
  await sleep(6500);
  check("the agent waits while the person may go on", held());
  await free();
  const after = (Date.now() - since) / 1000;
  check("after ten seconds of rest it can go on", after > 9 && after < 14, `${after} s`);

  await js(`document.getElementById("c").focus()`);
  const before = heard();
  await key("keyDown", "ControlLeft", "Control", 2);
  await key("keyDown", "KeyB", "b", 2);
  await key("keyUp", "KeyB", "b", 2);
  await key("keyUp", "ControlLeft", "Control");
  await sleep(1000);
  check("a shortcut steps in, and arrives whole", held() && heard().slice(before.length) === "\x02", JSON.stringify(heard()));
  await js(`document.getElementById("keep").click()`);
  await sleep(12000);
  check("kept control stays", held() && (await info()).startsWith("You keep"), await info());
  await js(`document.getElementById("keep").click()`);
  await sleep(500);
  check("until the person lets go", !held());

  await mouse("mousePressed");
  await sleep(11500);
  check("a button held down keeps control", held());
  await mouse("mouseReleased");
  check("nothing went wrong meanwhile", await js(`document.getElementById("msg").textContent`) === "");
} finally {
  for (const p of running.reverse()) p.kill();
  await sleep(700);
  fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
}
process.exit();
