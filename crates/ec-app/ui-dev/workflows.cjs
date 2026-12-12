// Smoke-test the actual shipped pages with an in-memory device fixture, no HTTP server.
// Run from the repository root with Node and Playwright installed.
const path = require("node:path");
const check = require("node:assert/strict");

async function workflows(page) {
  const errors = [];
  page.setDefaultTimeout(4500);
  page.on("pageerror", e => errors.push(e.message));
  page.on("console", m => { if (m.type() === "error") errors.push(m.text()); });
  const base = path.resolve("crates/ec-app");
  await page.route("**/*", async route => {
    const url = new URL(route.request().url());
    if (url.origin !== "https://app.test" || !/^\/(ui|ui-dev)\//.test(url.pathname)) return route.abort();
    await route.fulfill({
      path: path.join(base, url.pathname),
      headers: { "Content-Security-Policy": "default-src 'self'; style-src 'self'; script-src 'self'; img-src 'self' data:" },
    });
  });
  const button = name => page.getByRole("button", { name, exact: true });
  const open = async (sample, width = 1120, height = 900, file = "index") => {
    await page.setViewportSize({ width, height });
    await page.goto("https://app.test/ui/" + file + ".html?fake=" + sample);
    await page.waitForSelector(file === "index" ? "#page > *" : file === "quick" ? ".qm-head" : ".home-top");
    await page.evaluate(async () => {
      await document.fonts.ready;
      window.calls = [];
      const real = backend.call;
      backend.call = (name, args) => {
        window.calls.push({ name, args });
        return real(name, args);
      };
    });
  };
  const last = name => page.evaluate(name => window.calls.filter(c => c.name === name).at(-1)?.args, name);
  const changePreset = () => page.evaluate(() => {
    const orig = backend.call;
    backend.call = async (name, args) => {
      const result = await orig(name, args);
      if (name === "app_saved_computers") result.keys[result.local_slot] = "Ctrl+Shift+4";
      return result;
    };
    window.dispatchEvent(new Event("focus"));
  });
  const fit = async () => {
    const sizes = await page.evaluate(() => [document.documentElement.scrollWidth, innerWidth]);
    check.ok(sizes[0] <= sizes[1], page.url() + " exceeded viewport " + sizes);
  };
  await open("down", 360, 540);
  await page.evaluate(() => {
    const orig = backend.call;
    const failures = [
      "Couldn’t reach 192.168.1.20:47900 over UDP. Check sharing and the LAN or Tailscale address. On macOS, check that the firewall allows incoming connections for Ecran comun.",
      "pairing failed: wrong PIN or the connection is intercepted",
      "invalid host address. Use an IP address.",
    ];
    backend.call = (name, args) => name === "pair_host" ? Promise.reject(failures.shift()) : orig(name, args);
  });
  await button("Pair a computer").click();
  const address = page.getByLabel("Computer address");
  const code = page.getByLabel("6-digit PIN");
  await address.fill("192.168.1.20");
  await code.fill("123456");
  await button("Pair").click();
  const warning = page.getByRole("dialog").getByRole("alert");
  await warning.filter({ hasText: "over UDP" }).waitFor();
  check.equal(await page.locator('.dlg [aria-invalid="true"]').count(), 0);
  check.equal(await address.inputValue(), "192.168.1.20");
  check.equal(await code.inputValue(), "");
  check.ok(await address.evaluate(e => e === document.activeElement));
  await fit();
  await code.fill("123456");
  await page.keyboard.press("Enter");
  await warning.filter({ hasText: "wrong PIN" }).waitFor();
  check.equal(await warning.count(), 1);
  check.equal(await code.getAttribute("aria-invalid"), "true");
  await code.fill("123456");
  await button("Pair").click();
  await warning.filter({ hasText: "invalid host address" }).waitFor();
  check.equal(await code.getAttribute("aria-invalid"), "false");
  check.equal(await address.getAttribute("aria-invalid"), "true");
  await button("Cancel").click();
  await open("down");
  await button("Pair a computer").click();
  await button("Pair").click();
  await page.getByText("Enter the IP shown on the other computer.").waitFor();
  await page.getByLabel("Computer address").fill("192.168.1.20");
  await page.getByLabel("6-digit PIN").fill("123");
  await button("Pair").click();
  await page.getByText("Enter all six digits.").waitFor();
  await page.getByLabel("6-digit PIN").fill("012345");
  await page.keyboard.press("Enter");
  await page.locator(".computer-list .computer").waitFor();
  check.deepEqual(await last("pair_host"), { address: "192.168.1.20", pin: "012345" });
  await page.locator(".computer-list .computer").click();
  await button("Return to desktop").click();
  await button("Stop viewer").click();
  await page.locator("#sharing").click();
  await button("Display to share").click();
  await page.getByRole("menuitemradio", { name: /HDMI-A-1/ }).click();
  await button("Start sharing").click();
  await button("Pair device").waitFor();
  check.deepEqual(await last("app_host_start"), { output: "HDMI-A-1" });
  await button("Pair device").click();
  await page.getByRole("timer").waitFor();
  await button("Revoke access for Laptop").focus();
  await page.waitForTimeout(1150);
  check.equal(await page.evaluate(() => document.activeElement.getAttribute("aria-label")), "Revoke access for Laptop");
  await button("Revoke access for Laptop").click();
  await page.keyboard.press("Escape");
  check.equal(await last("app_host_revoke"), undefined);
  await button("Revoke access for Laptop").click();
  await page.getByRole("dialog").getByText("Revoke", { exact: true }).click();
  await button("Revoke access for Laptop").waitFor({ state: "detached" });
  await button("Stop sharing").click();
  await button("Start sharing").waitFor();
  // A temporary choice from the previous session must not override a saved output.
  await button("Display to share").filter({ hasText: "DP-1" }).waitFor();

  // A late pairing reply must not resurrect the PIN on an inactive panel.
  await button("Start sharing").click();
  await page.evaluate(() => {
    const call = backend.call;
    backend.call = (name, args) => name === "app_host_pair"
      ? new Promise(resolve => {
          window.finishPair = () => resolve({ running: true, pairing: { pin: "654321", seconds_left: 1 } });
        })
      : call(name, args);
  });
  await button("Pair device").click();
  await page.locator("#computers").click();
  const stale = await page.evaluate(async () => {
    window.finishPair();
    await new Promise(resolve => setTimeout(resolve, 0));
    document.querySelector("#sharing").click();
    return document.body.innerText.includes("654321");
  });
  check.equal(stale, false);
  await button("Pair device").waitFor();

  await open("quick", 860, 680);
  check.equal(await page.locator(".stage").getByText("Phone", { exact: true }).count(), 0);
  check.equal(await button("Unpin Phone").count(), 0);
  await page.locator(".standalone").getByText("Server", { exact: true }).waitFor();
  await page.getByRole("radiogroup", { name: "Phone mode" }).getByRole("radio", { name: "Full screen", checked: true }).waitFor();
  await open("saved");
  await page.getByText("Ctrl+Alt+1").waitFor();
  check.equal(await last("primary"), undefined);
  await page.keyboard.press("Control+Alt+2"); // the saved binding for 2 was changed
  await page.keyboard.press("Control+Shift+Alt+1");
  await button("Pair a computer").click();
  await page.getByLabel("6-digit PIN").focus();
  await page.keyboard.press("Control+Alt+1");
  await page.keyboard.press("Escape");
  check.equal(await last("primary"), undefined);
  await page.keyboard.press("Control+Shift+m");
  await page.getByRole("heading", { name: "Server" }).waitFor();
  check.deepEqual(await last("primary"), { host: "b2".repeat(32) });
  // The running viewer owns its bindings. The page must not dispatch twice.
  await page.keyboard.press("Control+Alt+1");
  check.equal(await page.evaluate(() => calls.filter(c => c.name === "primary").length), 1);
  const slowStart = async () => {
    await open("saved");
    await page.getByText("Ctrl+Alt+1").waitFor();
    await page.evaluate(() => {
      const orig = backend.call;
      backend.call = (name, args) => name === "app_start_station"
        ? new Promise(resolve => { window.completeStart = () => resolve(orig(name, args)); })
        : orig(name, args);
    });
  };
  await slowStart();
  await page.keyboard.press("Control+Alt+1");
  await page.getByText(/Opening Mac mini.*Ctrl\+Alt\+4/).waitFor();
  await page.keyboard.press("Control+Alt+4");
  await page.getByText(/Choose a computer or use its shortcut/).waitFor();
  await page.evaluate(() => window.completeStart());
  await page.locator(".workspace").waitFor();
  check.equal(await last("primary"), undefined);
  await slowStart();
  await page.keyboard.press("Control+Alt+1");
  await page.keyboard.press("Control+Shift+m");
  await page.evaluate(() => window.completeStart());
  await page.getByRole("heading", { name: "Server" }).waitFor();
  check.deepEqual(await page.evaluate(() => calls.filter(c => c.name === "primary").map(c => c.args.host)), ["b2".repeat(32)]);
  await open("saved");
  await page.locator(".saved-list .computer").filter({ hasText: "Server" }).click();
  await page.getByRole("heading", { name: "Server" }).waitFor();
  check.deepEqual(await last("primary"), { host: "b2".repeat(32) });
  await open("full-desk");
  await page.getByText(/All 8 computers/).waitFor();
  await page.getByText("Ctrl+Alt+9").waitFor();
  await changePreset();
  await page.getByText("Ctrl+Shift+4").waitFor();
  check.equal(await button("Pair a computer").count(), 0);
  await button("Options for Travel").click();
  await page.getByRole("menuitem", { name: "Connection details" }).click();
  await button("Pair again").click();
  await page.getByRole("heading", { name: "Pair Travel again" }).waitFor();
  check.equal(await page.getByLabel("Computer address").inputValue(), "192.0.2.19:47900");
  check.equal(await page.getByLabel("Computer address").isEditable(), false);
  await page.getByText(/All slots are full/).waitFor();
  check.equal(await page.getByLabel("6-digit PIN").inputValue(), "");
  check.equal(await last("pair_host"), undefined);
  await page.keyboard.press("Escape");
  await open("window");
  await button("Options for Mac mini").click();
  await page.getByRole("menuitem", { name: "Connection details" }).click();
  await page.keyboard.press("Escape");
  check.ok(await button("Options for Mac mini").evaluate(b => b === document.activeElement));
  await button("Use as second screen").click();
  await page.getByRole("dialog").getByText("Use this screen for Mac mini?").waitFor();
  await page.keyboard.press("Escape");
  // A pin follows the original source through keyboard switches. Batch
  // controls must preserve the layout and leave the inactive phone alone.
  await page.locator(".computer").filter({ hasText: "Server" }).click();
  await page.getByText(/Tablet stays on Mac mini/).waitFor();
  await page.locator(".computer").filter({ hasText: "Mac mini" }).click();
  await button("Pin Laptop").click();
  await button("Unpin Laptop").waitFor();
  check.deepEqual(await last("screen"), {
    name: "Laptop", mode: "extend", place: 2, side: "left", target: { stay: "a1".repeat(32) },
  });
  await button("Follow all").click();
  await button("Pin all").waitFor();
  check.deepEqual((await last("screens")).screens.map(d => d.name), ["Laptop", "Tablet"]);
  await button("Arrange pair").click();
  await page.getByLabel("Left screen").selectOption("Tablet");
  check.equal(await page.getByLabel("Right screen").inputValue(), "Laptop");
  await button("Apply layout").click();
  await page.locator(".display-unit").first().filter({ hasText: "Tablet" }).waitFor();
  check.deepEqual((await last("screens")).screens.map(d => [d.name, d.place, d.side, d.target]), [
    ["Tablet", 3, "left", "follow"], ["Laptop", 2, "right", "follow"],
  ]);
  await open("window");
  await page.locator(".computer").filter({ hasText: "Server" }).click();
  await page.getByRole("heading", { name: "Server" }).waitFor();
  await button("Return to desktop").click();
  await page.getByRole("heading", { name: "Desk Linux" }).waitFor();
  await button("Options for Mac mini").click();
  await page.getByRole("menuitem", { name: "Use as second screen" }).click();
  await button("Pair screen").click();
  await page.getByLabel("6-digit PIN").fill("112233");
  await button("Pair").click();
  await page.getByText("Second screen paired.").waitFor();
  check.equal((await last("pair_extender")).host, "a1".repeat(32));
  await page.getByRole("dialog").getByText("Extend Mac mini onto this screen now?").waitFor();
  await button("Extend").click();
  check.deepEqual(await last("extend_here"), { host: "a1".repeat(32) });
  await page.locator(".movable").first().press("ArrowRight");
  await page.locator(".screen-row").filter({ hasText: "Laptop" }).getByText("Right of main").waitFor();
  check.equal((await last("screen")).side, "right");
  const mode = page.getByRole("radiogroup", { name: "Tablet mode" });
  await mode.getByRole("radio", { name: "Mirror" }).click();
  await mode.getByRole("radio", { name: "Mirror", checked: true }).waitFor();
  await page.keyboard.press("ArrowLeft");
  await mode.getByRole("radio", { name: "Off", checked: true }).waitFor();
  await button("Computer settings").click();
  await page.getByLabel("Computer name").fill("desk-2");
  await page.keyboard.press("Tab");
  check.equal(await page.evaluate(() => document.activeElement.id), "product");
  await page.keyboard.press("Shift+Tab");
  check.equal(await page.evaluate(() => document.activeElement.value), "desk-2");
  await button("Save").click();
  await page.getByText("desk-2", { exact: true }).first().waitFor();

  for (const width of [360, 390, 710, 861, 1120]) {
    await open("window", width, 800);
    await fit();
    const box = await page.locator(".stage").boundingBox();
    check.ok(box.height < 330, "layout canvas should fit above controls");
    await page.locator("#sharing").click();
    await button("Pair device").waitFor();
    await fit();
  }
  await open("mac", 360);
  await page.locator("#sharing").click();
  await page.getByText("Mac permissions").waitFor();
  await page.getByText("Can’t reach this Mac?").click();
  await page.getByText(/check Local Network/).waitFor();
  await page.getByText(/Network → Firewall/).waitFor();
  await fit();
  await open("quick", 420, 700, "quick");
  await page.getByRole("radiogroup", { name: "Laptop" }).getByRole("radio", { name: "Follow" }).press("ArrowRight");
  await page.getByRole("radiogroup", { name: "Laptop" }).getByRole("radio", { checked: true, name: /Stay/ }).waitFor();
  check.ok(await page.locator(":focus").evaluate(b => b.getAttribute("role") === "radio"));
  await page.getByText("1 of 2 follow Mac mini").waitFor();
  await button("Switch computer").click();
  await page.getByRole("menuitemradio", { name: /Server/ }).click();
  await button("Switch computer").filter({ hasText: "Server" }).waitFor();
  await button("Return to desktop").getByText("Ctrl+Alt+4").waitFor();
  await changePreset();
  await button("Return to desktop").getByText("Ctrl+Shift+4").waitFor();
  await button("Return to desktop").click();
  check.deepEqual(await last("primary"), { host: "this" });
  await button("Return to desktop").waitFor({ state: "hidden" });
  await open("quick-many", 380, 520, "quick");
  await button("Open main window").waitFor();
  check.ok(await page.locator(".qm-list").evaluate(n => n.scrollHeight > n.clientHeight));
  check.ok(await page.locator(".qm-foot").evaluate(n => n.getBoundingClientRect().bottom <= innerHeight));
  for (const [sample, w, h] of [["home", 360, 740], ["home-many", 820, 390], ["tablet", 1000, 620], ["home-empty", 390, 844], ["home-empty", 1024, 600]]) {
    await open(sample, w, h, "home");
    await fit();
    if (sample === "home-empty") continue;
    if (sample === "home-many") await page.getByText(/Offline · last seen .*LAN · 192\.0\.2\.29/).waitFor();
    await button("Extend Mac mini").click();
    check.deepEqual(await last("extend_here"), { host: "a1".repeat(32) });
    await button("Open Mac mini").click();
    check.equal((await last("show")).host, "a1".repeat(32));
    await button("Mirror Mac mini").click();
    check.equal((await last("app_open_screen")).mode, "mirror");
    await button("More for Mac mini").click();
    await page.getByRole("menuitem", { name: "Extend on the left" }).click();
    check.deepEqual(await last("screen"), { name: sample === "tablet" ? "Tablet" : "This phone", mode: "extend", side: "left", target: { stay: "a1".repeat(32) }, place: 3 });
    await page.getByText("Mac mini · Left of main").waitFor();
    if (sample === "tablet") {
      const picture = page.locator(".status .desk-picture");
      const tabletIsLeft = () => picture.evaluate(n =>
        n.querySelector(".tablet").getBoundingClientRect().x < n.querySelector(".desktop").getBoundingClientRect().x);
      check.equal(await tabletIsLeft(), true);
      await button("More for Mac mini").click();
      await page.getByRole("menuitem", { name: "Extend on the right" }).click();
      await page.getByText("Mac mini · Right of main").waitFor();
      check.equal(await tabletIsLeft(), false);
    }
    await button("Updates").click();
    await page.getByText("App updates").waitFor();
    check.equal(await page.evaluate(() => calls.some(c => c.name === "app_update_check")), false);
    await button("Check for updates").click();
    await button("Download APK · 12.0 MB").click();
    await page.getByText(/queued. Open Downloads/).waitFor();
    check.deepEqual(await last("app_update_download"), { version: "v0.2.0" });
  }
  await open("home", 360, 640, "home");
  await page.evaluate(() => {
    const call = backend.call;
    const replies = ["offline", "none", "current"];
    backend.call = (name, args) => {
      if (name !== "app_update_check") return call(name, args);
      const status = replies.shift();
      return status === "offline" ? Promise.reject("Offline") : Promise.resolve({ status, version: "v0.1.0" });
    };
  });
  await button("Updates").click();
  await button("Check for updates").click();
  await page.getByText("Offline", { exact: true }).waitFor();
  await button("Check again").click();
  await page.getByText(/No public Android release/).waitFor();
  await button("Check again").click();
  await page.getByText(/up to date/).waitFor();
  await open("home-update", 640, 320, "home");
  await button("More for Mac mini").click();
  await page.evaluate(() => backend._emit("update", { available: { build: "b42" }, busy: true, progress: .8, enabled: true }));
  await page.getByRole("menu").waitFor();
  check.equal(await page.locator("progress").evaluate(p => p.value), .8);
  await page.keyboard.press("Escape");
  await button("Updates").click();
  await page.getByLabel("Update address").waitFor();
  await open("home-saved", 390, 844, "home");
  await button("Open Mac mini").click();
  await page.getByText("Desk Linux · Right of main").waitFor();
  await button("Extend Mac mini").click();
  await button("Open saved layout").click();
  check.deepEqual(await last("app_open_screen"), { host: "d1".repeat(32), mode: "extend", place: 3 });
  check.deepEqual(errors, []);
  console.log("Passed cold launch, pairing, revocation, display selection, switching, layout, quick menu and Android workflows");
}

module.exports = workflows;
if (require.main === module) {
  const { chromium } = require("playwright");
  (async () => {
    const browser = await chromium.launch({ executablePath: process.env.CHROMIUM || undefined });
    try { await workflows(await browser.newPage()); } finally { await browser.close(); }
  })().catch(error => { console.error(error); process.exitCode = 1; });
}
