// Drives the built Windows app through the "For the TV" mode (TV build workflow only).
//   node scripts/tv-check.mjs <prism.exe> <dataDir> <outDir> <film.mkv> [more videos]
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const { chromium } = createRequire(join(root, "extension", "package.json"))("playwright");
const [exe, dataDir, outDir, ...films] = process.argv.slice(2);
const wait = (ms) => new Promise((r) => setTimeout(r, ms));

const app = spawn(exe, [], {
  stdio: "ignore",
  env: { ...process.env, PRISM_DATA_DIR: dataDir, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: "--remote-debugging-port=9333" },
});
let failed = false;
try {
  let browser;
  for (let i = 0; i < 80 && !browser; i++) browser = await chromium.connectOverCDP("http://127.0.0.1:9333").catch(() => wait(500));
  if (!browser) throw new Error("no DevTools endpoint");
  const find = async (test, what) => {
    for (let i = 0; i < 80; i++) {
      const p = browser.contexts().flatMap((c) => c.pages()).find((pg) => test(pg.url()));
      if (p) return p;
      await wait(500);
    }
    throw new Error("no window: " + what);
  };
  const call = (page, cmd, args) => page.evaluate(([c, a]) => window.__TAURI_INTERNALS__.invoke(c, a), [cmd, args]);
  const main = await find((u) => /tauri\.localhost\/(#\/?)?$/.test(u), "main");
  await wait(3000);
  await call(main, "update_settings", { patch: { general: { language: "ru" } } });
  await call(main, "open_tools", { request: { tab: "convert", paths: films } });
  const tools = await find((u) => u.includes("#/tools"), "tools");
  const card = tools.locator(".tchoice", { hasText: "Для телевизора" });
  await card.waitFor({ timeout: 240_000 });
  await card.click();
  await wait(800);
  await tools.screenshot({ path: join(outDir, "ui-1.png") });
  await tools.locator(".ttv").getByText("Вшить в картинку").click();
  await tools.locator(".ttv p").first().scrollIntoViewIfNeeded();
  await wait(500);
  await tools.screenshot({ path: join(outDir, "ui-2.png") });
  await tools.getByRole("button", { name: "Подготовить для ТВ" }).click();
  let jobs = [];
  for (let i = 0; i < 240; i++) {
    jobs = await call(tools, "media_jobs", {});
    if (jobs.length && jobs.every((j) => ["done", "failed", "cancelled"].includes(j.state))) break;
    await wait(500);
  }
  await wait(500);
  await tools.screenshot({ path: join(outDir, "ui-3.png") });
  for (const j of jobs) console.log("JOB", j.state, j.problem ?? "", j.detail ?? "", j.output ?? "");
  failed = !jobs.length || jobs.some((j) => j.state !== "done");
} catch (e) {
  console.log("FAILED", e);
  failed = true;
} finally {
  app.kill();
}
process.exit(failed ? 1 : 0);
