import assert from "node:assert/strict";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";
import { chromium } from "playwright";
import { freePort } from "./lib/free-port.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const previousDemo = process.env.VITE_DEMO;
process.env.VITE_DEMO = "1";
let server, browser;
try {
  server = await createServer({ root, server: { host: "127.0.0.1", port: await freePort(), strictPort: true, hmr: false } });
  await server.listen();
  browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem("shieldopt.recentNetworkDevices", JSON.stringify([
      { address: "198.51.100.40:5555", name: "Saved test TV", last_seen_at: Date.now() },
    ]));
  });
  const base = `http://127.0.0.1:${server.httpServer.address().port}`;
  await page.goto(base, { waitUntil: "networkidle" });
  await page.getByRole("button", { name: "Clear Saved test TV from recent devices", exact: true }).click();
  assert.equal(await page.locator('[data-recent-address="198.51.100.40:5555"]').count(), 0);
  assert.equal(await page.evaluate(() => JSON.parse(localStorage.getItem("shieldopt.recentNetworkDevices")).some(item => item.address === "198.51.100.40:5555")), false);

  await page.goto(`${base}/devices/${encodeURIComponent("192.168.1.42:5555")}`, { waitUntil: "networkidle" });
  await page.locator("#tab-apps").click();
  await page.getByRole("button", { name: "All apps", exact: true }).click();
  await page.locator(".kind-chips").waitFor();
  await page.locator(".app-table tbody tr").first().waitFor();
  assert.ok(await page.getByRole("button", { name: /^Curated/ }).count());
  await page.locator("#tab-settings").click();
  for (const section of ["display", "audio", "input", "device", "advanced"]) {
    await page.locator(`#subtab-${section}`).click();
    assert.equal(await page.locator(`#subtab-${section}`).getAttribute("aria-pressed"), "true");
  }
  await page.locator("#tab-tools").click();
  await page.getByRole("heading", { name: "Storage by category", exact: true }).waitFor();
  await page.getByRole("button", { name: "Scan storage", exact: true }).click();
  await page.getByRole("heading", { name: "Largest files", exact: true }).waitFor();
  await page.locator("#tab-sideload").click();
  await page.getByRole("heading", { name: "Quick install", exact: true }).waitFor();
  await page.locator("summary").filter({ hasText: "APK folder and versions" }).click();
  await page.locator("details[open]").getByRole("button", { name: "Choose folder…", exact: true }).waitFor();
  const shizukuButton = page.getByRole("button", { name: "Install and start Shizuku Next", exact: true });
  await shizukuButton.waitFor();
  const quickInstallHeight = await page.locator(".catalog-list button").first().evaluate(button => button.offsetHeight);
  const shortButtons = await page.locator("button:visible").evaluateAll(
    (buttons, minimum) => buttons.filter(button => button.offsetHeight < minimum)
      .map(button => button.getAttribute("aria-label") || button.textContent.trim()),
    quickInstallHeight,
  );
  assert.deepEqual(shortButtons, [], `Buttons below Quick install height (${quickInstallHeight}px): ${shortButtons.join(", ")}`);
  await page.setViewportSize({ width: 720, height: 900 });
  await page.evaluate(() => { document.documentElement.style.fontSize = "125%"; });
  const setupHelp = page.locator("summary").filter({ hasText: "Shizuku Next setup help" });
  await setupHelp.focus();
  await page.keyboard.press("Enter");
  await page.getByText(/Uninstalling clears its settings and app permissions/).waitFor();
  for (const colorScheme of ["light", "dark"]) {
    await page.emulateMedia({ colorScheme });
    const bounds = await shizukuButton.boundingBox();
    assert.ok(bounds && bounds.x >= 0 && bounds.x + bounds.width <= 720, `Shizuku Next button clipped in ${colorScheme} theme`);
  }
  await page.evaluate(() => {
    const bridge = window.__TAURI_INTERNALS__;
    const invoke = bridge.invoke.bind(bridge);
    window.shizukuSetupCalls = [];
    bridge.invoke = async (command, args) => {
      if (command === "shizuku_status") return { installed: false, running: false, other_installed: true };
      if (command === "setup_shizuku") {
        window.shizukuSetupCalls.push(args);
        return { ok: true, message: "Shizuku Next installed and started." };
      }
      return invoke(command, args);
    };
  });
  let replacementPrompt;
  page.once("dialog", async dialog => {
    replacementPrompt = dialog.message();
    await dialog.dismiss();
  });
  await shizukuButton.click();
  await page.getByText("Another Shizuku version is installed", { exact: true }).waitFor();
  assert.match(replacementPrompt ?? "", /clears its settings and app permissions/);
  assert.deepEqual(await page.evaluate(() => window.shizukuSetupCalls), []);
  page.once("dialog", dialog => dialog.accept());
  await shizukuButton.click();
  await page.getByText("Shizuku Next installed and started.", { exact: false }).waitFor();
  assert.deepEqual(await page.evaluate(() => window.shizukuSetupCalls), [
    { serial: "192.168.1.42:5555", replaceExisting: true },
  ]);
  assert.deepEqual(errors, []);
  console.log("Fork tools passed: recent-address Clear, unified apps, grouped settings, storage, quick install and folder manager.");
} finally {
  await browser?.close();
  await server?.close();
  if (previousDemo === undefined) delete process.env.VITE_DEMO;
  else process.env.VITE_DEMO = previousDemo;
}
