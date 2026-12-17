const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { chromium, webkit } = require("playwright");

const origin = "https://slateyard.nheer.io";
const live = process.argv.includes("--live");
const policy = fs.readFileSync(path.join(__dirname, "public/_headers"), "utf8")
  .match(/Content-Security-Policy: (.*)/)[1];
const errors = [];

async function open(browser, options, mode) {
  const page = await browser.newPage({ reducedMotion: "reduce", ...options });
  page.setDefaultTimeout(5000);
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("request", (r) => {
    const url = new URL(r.url());
    if (url.origin !== origin || url.pathname.startsWith("/_events/")) errors.push(url.pathname);
  });
  if (live) {
    await page.route("**/_events/**", route => route.abort());
  } else {
    // All non-static requests are errors, including any real counter calls.
    await page.route("**/*", (route) => {
      const url = new URL(route.request().url());
      if (url.origin !== origin || url.pathname.startsWith("/_events/")) return route.abort();
      const file = path.join(__dirname, "dist", url.pathname === "/" ? "index.html" : url.pathname);
      return route.fulfill({ path: file, headers: { "content-security-policy": policy } });
    });
  }
  if (mode) await page.addInitScript((mode) => {
    Object.defineProperties(navigator, {
      webdriver: { value: mode === "automated" },
      doNotTrack: { value: mode === "dnt" ? "1" : "0" },
      globalPrivacyControl: { value: mode === "gpc" },
    });
    if (mode === "hidden") Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
    window.sent = [];
    window.fetch = (url, init) => {
      window.sent.push([url, init]);
      return Promise.reject(Error("Offline"));
    };
    document.addEventListener("click", (e) => { if (e.target.closest("a")) e.preventDefault(); });
  }, mode);
  const response = await page.goto(origin + "/#demo");
  assert.equal(response.status(), 200);
  assert.equal(response.headers()["content-security-policy"], policy);
  if (live) {
    assert.equal(response.headers()["referrer-policy"], "no-referrer");
    assert.equal(response.headers()["x-frame-options"], undefined);
    assert.equal(response.headers()["set-cookie"], undefined);
  }
  await page.waitForSelector("#board");
  return page;
}

async function accessibility(page) {
  await page.evaluate(fs.readFileSync(require.resolve("axe-core/axe.min.js"), "utf8"));
  const issues = await page.evaluate(async () =>
    (await window.axe.run()).violations.map((v) => [v.id, v.nodes.map((n) => n.target)]));
  assert.deepEqual(issues, []);
}

async function desktop(browser) {
  const page = await open(browser, { viewport: { width: 1440, height: 980 } });
  assert.equal(await page.locator("link[rel=canonical]").getAttribute("href"), origin + "/");
  for (const href of ["https://nheer.io/?v=1", "https://github.com/niklas-heer/slateyard",
    "https://github.com/niklas-heer/slateyard/blob/main/docs/cli.md",
    "https://github.com/niklas-heer/slateyard#quick-start"])
    assert.ok(await page.locator('a[href="' + href + '"]').count(), href);
  assert.match(await page.innerText("#times tr:first-child"), /Bamberg/);
  await accessibility(page);
  await page.focus("#restart");
  await page.keyboard.press("Tab");
  await page.keyboard.press("Enter");
  assert.equal(await page.innerText("#leases"), "1 active lease");
  await page.keyboard.press("Space");
  assert.equal(await page.innerText("#leases"), "2 active leases");
  assert.ok(await page.locator("#question").isVisible());
  await accessibility(page);
  await page.keyboard.press("Tab");
  await page.keyboard.press("Enter");
  assert.match(await page.innerText("#times tr:first-child"), /2:05 PM.*Ansbach/);
  await page.keyboard.press("Enter");
  assert.equal(await page.innerText("#leases"), "0 active leases");
  assert.match(await page.innerText("#done"), /released/);
  for (const [view, expected] of [["main", /14:38:00.*Bamberg/], ["finch", /14:05:00.*Ansbach/],
    ["kite", /2:38 PM.*Bamberg/], ["both", /2:05 PM.*Ansbach/]]) {
    await page.click("[data-change=" + view + "]");
    assert.match(await page.innerText("#times tr:first-child"), expected);
  }
  await page.click(".finch summary");
  await page.click(".kite summary");
  for (const i of [1, 2]) {
    const text = await page.locator("article").nth(i - 1).innerText();
    assert.ok(text.includes("slateyard/" + i + "-") && text.includes("Lease released"));
  }
  await accessibility(page);
  await page.click("#replay");
  assert.equal(await page.locator("[data-assign]").count(), 2);
  assert.match(await page.innerText("#times tr:first-child"), /Bamberg/);
  for (const name of ["thread", "automations", "stats", "overview"]) {
    await page.click("[data-image=" + name + "]");
    const href = "/screenshot-" + name + ".png";
    const image = page.locator("#screenshot img");
    await image.scrollIntoViewIfNeeded();
    await image.evaluate((img) => img.decode());
    assert.equal(await image.getAttribute("src"), href);
    assert.equal(await page.locator("#screenshot").getAttribute("href"), href);
    assert.ok(await image.evaluate((img) => img.naturalWidth > 900));
  }
  for (const width of [320, 360, 390, 430, 640, 740, 741, 768, 900, 1024, 1440, 1920]) {
    await page.setViewportSize({ width, height: 900 });
    for (const action of ["#restart", "[data-assign=kite]", "[data-assign=finch]", ".finch summary",
      '[data-answer="12h"]', "#finish", ".kite summary"]) {
      await page.click(action);
      const overflow = await page.evaluate(() => Array.from(document.querySelectorAll(
        "body, .hero, h1, header, .bar, #demo, .threads, .preview, .station, article, details, .commands, pre, .tour, footer",
      )).filter((el) => el.scrollWidth > el.clientWidth + 1).map((el) => el.id || el.className || el.nodeName));
      assert.deepEqual(overflow, [], width + " " + action + " " + overflow);
    }
  }
  if (live) assert.equal((await page.request.get(origin + "/unknown-page/")).status(), 404);
  assert.deepEqual(await page.context().cookies(), []);
  await page.close();
}

async function touch(browser) {
  const page = await open(browser, { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
  await page.tap("[data-assign=kite]");
  await page.tap("[data-assign=finch]");
  await page.tap('[data-answer="24h"]');
  assert.match(await page.innerText("#times tr:first-child"), /14:05.*Ansbach/);
  await page.tap("#finish");
  assert.ok(await page.locator("#done").isVisible());
  await page.tap("[data-change=kite]");
  assert.match(await page.innerText("#times tr:first-child"), /14:38.*Bamberg/);
  await page.tap("#restart");
  assert.equal(await page.locator("[data-assign]").count(), 2);
  await page.close();
}

async function privacy(browser) {
  for (const mode of ["normal", "automated", "dnt", "gpc", "hidden"]) {
    const page = await open(browser, {}, mode);
    if (mode === "hidden") {
      assert.deepEqual(await page.evaluate(() => window.sent), []);
      await page.evaluate(() => {
        delete document.visibilityState;
        document.dispatchEvent(new Event("visibilitychange"));
      });
    }
    await page.evaluate(() => Object.defineProperty(navigator, "clipboard",
      { value: { writeText: async (value) => { window.copiedCommand = value; } } }));
    for (const format of ["12h", "24h"]) {
      await page.click("[data-assign=finch]");
      await page.click("[data-assign=kite]");
      await page.click('[data-answer="' + format + '"]');
      await page.click("#finish");
      await page.click("#restart");
    }
    await page.click("#copy");
    assert.equal(await page.evaluate(() => window.copiedCommand), await page.textContent("#source"));
    await page.evaluate(() => { navigator.clipboard.writeText = async () => { throw Error("blocked"); }; });
    await page.click("#copy");
    assert.equal(await page.evaluate(() => getSelection().toString()), await page.textContent("#source"));
    await page.click("[data-event=docs]");
    await page.click("[data-event=github]");
    const expected = ["normal", "hidden"].includes(mode)
      ? ["view", "assign", "answer", "complete", "install", "docs", "github"] : [];
    assert.deepEqual(await page.evaluate(() => window.sent), expected.map((name) => ["/_events/" + name, {
      method: "POST", headers: { "X-Site-Event": "1" }, keepalive: true,
      credentials: "omit", referrerPolicy: "no-referrer", redirect: "error",
    }]));
    await page.close();
  }
}

(async () => {
  for (const engine of [chromium, webkit]) {
    const browser = await engine.launch();
    try {
      if (engine === chromium) {
        await desktop(browser);
        if (!live) await privacy(browser);
      }
      await touch(browser);
    } finally { await browser.close(); }
    assert.deepEqual(errors, []);
    console.log(engine.name(), live ? "live" : "local", "passed");
  }
})().catch((e) => { console.error(e); process.exitCode = 1; });
