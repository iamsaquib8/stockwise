// Records assets/dashboard.gif from the real page. Needs Node 22, Google Chrome and ffmpeg.
//   node assets/dashboard.mjs "<address printed by stockwise dashboard --no-open>"
import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const address = process.argv[2];
const chrome = process.env.CHROME ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const WIDTH = 1200;
const HEIGHT = 760;
const FPS = 10;
const folder = mkdtempSync(join(tmpdir(), "stockwise-gif-"));
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

const browser = spawn(chrome, [
  "--headless=new",
  "--remote-debugging-port=0",
  `--user-data-dir=${join(folder, "profile")}`,
  "--hide-scrollbars",
  "about:blank",
]);
const endpoint = await new Promise((done) => {
  let text = "";
  browser.stderr.on("data", (chunk) => {
    text += chunk;
    const found = text.match(/ws:\/\/([^/]+)/);
    if (found) done(found[1]);
  });
});
const [tab] = (await (await fetch(`http://${endpoint}/json`)).json()).filter((t) => t.type === "page");
const socket = new WebSocket(tab.webSocketDebuggerUrl);
await new Promise((done) => socket.addEventListener("open", done));
let count = 0;
const send = (method, params = {}) =>
  new Promise((done) => {
    const id = ++count;
    const hear = ({ data }) => {
      const answer = JSON.parse(data);
      if (answer.id !== id) return;
      socket.removeEventListener("message", hear);
      done(answer.result);
    };
    socket.addEventListener("message", hear);
    socket.send(JSON.stringify({ id, method, params }));
  });
const run = (expression) => send("Runtime.evaluate", { expression, awaitPromise: true });

let frames = 0;
async function film(seconds) {
  for (let i = 0; i < seconds * FPS; i += 1) {
    const start = Date.now();
    const { data } = await send("Page.captureScreenshot", { format: "png" });
    writeFileSync(join(folder, `${String(frames).padStart(4, "0")}.png`), data, "base64");
    frames += 1;
    await sleep(Math.max(0, 1000 / FPS - (Date.now() - start)));
  }
}
// Through the page, because headless Chrome can wait for ever on simulated keys.
const press = (key) =>
  run(
    key === "Enter"
      ? "document.activeElement.click()"
      : `document.dispatchEvent(new KeyboardEvent("keydown", { key: "${key}", bubbles: true }))`,
  );
async function scrollTo(selector) {
  await run(`document.querySelector("${selector}").scrollIntoView({ behavior: "smooth", block: "start" })`);
  await film(1);
}

await send("Emulation.setDeviceMetricsOverride", { width: WIDTH, height: HEIGHT, deviceScaleFactor: 1, mobile: false });
await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: "dark" }] });
await send("Page.navigate", { url: address });
await sleep(4000);
await film(3);
await press("j");
await film(0.7);
await press("Enter");
await film(3);
await press("Enter");
await scrollTo(".attention");
await film(2);
await scrollTo(".strategy");
await film(4);
await run("scrollTo({ top: 0, behavior: 'smooth' })");
await film(1.5);

browser.kill();
const made = spawnSync("ffmpeg", [
  "-v", "error", "-y", "-framerate", String(FPS), "-i", join(folder, "%04d.png"),
  "-vf", "split[a][b];[a]palettegen=max_colors=64:stats_mode=diff[p];[b][p]paletteuse=dither=none:diff_mode=rectangle",
  "assets/dashboard.gif",
], { stdio: "inherit" });
rmSync(folder, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
process.exit(made.status ?? 1);
