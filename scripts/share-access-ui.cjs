// The share page in a real browser: a folder, a one-file link, an inbox and the
// Indonesian texts. Usage: node scripts/share-access-ui.cjs target/release/jalantol
const assert = require("node:assert/strict"),
  fs = require("node:fs"),
  os = require("node:os"),
  path = require("node:path");
const { spawn, execFileSync } = require("node:child_process");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright-core");
const bin = path.resolve(process.argv[2]);
(async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "jalantol-page-")), dir = path.join(root, "share");
  fs.mkdirSync(dir);
  fs.writeFileSync(path.join(dir, "hello.txt"), "hello");
  // Named like a text of the page: a translation must leave it alone.
  fs.mkdirSync(path.join(dir, "Read"));
  fs.writeFileSync(path.join(dir, "Read", "inside.txt"), "in a folder");
  const env = { ...process.env, JALANTOL_STATE_DIR: path.join(root, "state"), JALANTOL_CACHE_DIR: path.join(root, "cache") };
  delete env.JALANTOL_TOKEN;
  const kids = [], errors = [];
  const start = (...args) => new Promise((ok, no) => {
    const p = spawn(bin, ["serve", dir, "--port", start.port || "0", ...args], { env: { ...env, ...start.env } });
    kids.push(p);
    let out = "";
    p.stdout.on("data", (d) => {
      out += d;
      if (/Press Ctrl/.test(out)) ok({ p, url: out.match(/Open: (\S+)/)[1], key: out.match(/Access key: (\S+)/)[1] });
    });
    p.stderr.on("data", (d) => (out += d));
    p.on("exit", () => no(Error(out)));
  });
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM_PATH });
  const open = async (url, locale = "en-US") => {
    const page = await (await browser.newContext({ locale })).newPage();
    page.on("pageerror", (e) => errors.push(e.message));
    page.setDefaultTimeout(8000);
    await page.goto(url);
    return page;
  };
  try {
    const share = await start("--write");
    const folder = await open(share.url + "#k=" + share.key);
    await folder.getByText("hello.txt").first().waitFor();
    assert(!folder.url().includes(share.key), "the key stays in the address");

    // Indonesian by the browser's language; names stay as they are.
    const local = await open(share.url, "id-ID");
    await local.getByText("Buka folder bersama").waitFor();
    await local.fill("#key", share.key);
    await local.keyboard.press("Enter");
    await local.locator(".row", { hasText: "hello.txt" }).waitFor();
    assert.equal(await local.locator(".row span", { hasText: "Read" }).textContent(), "Read");
    await local.getByText("2 item", { exact: true }).waitFor();
    assert.equal(await local.getAttribute("#filter", "placeholder"), "Cari di folder ini");
    await local.click("#lang");
    await local.getByText("Upload files").waitFor();

    // A phone: nothing is cut off, the files are on the first screen, and what
    // is used less is behind two buttons.
    for (const [locale, width] of [["en-US", 390], ["id-ID", 360], ["id-ID", 620]]) {
      const context = await browser.newContext({ locale, viewport: { width, height: 740 }, isMobile: width < 500, hasTouch: width < 500 });
      const phone = await context.newPage();
      await phone.goto(share.url + "#k=" + share.key);
      await phone.locator(".row", { hasText: "hello.txt" }).waitFor();
      const seen = () => phone.evaluate(() => ({
        over: document.documentElement.scrollWidth - document.documentElement.clientWidth,
        top: document.querySelector("#rows").getBoundingClientRect().top,
      }));
      const now = await seen();
      assert.equal(now.over, 0, `${locale} ${width}: too wide`);
      assert(now.top < 460, `${locale} ${width}: files start at ${now.top}`);
      if (width < 500) assert(await phone.locator("#drop").isHidden(), "a phone cannot drop files");
      assert(await phone.locator("#sendNote").isHidden());
      await phone.click("#moreBtn");
      await phone.click("#menuBtn");
      assert(await phone.locator("#sendNote").isVisible());
      assert(await phone.locator("#leave").isVisible());
      assert.equal((await seen()).over, 0, `${locale} ${width}: too wide with menus`);
      // A preview: its buttons take little room, and Back closes only it.
      await phone.locator(".row", { hasText: "Read" }).click();
      const inside = phone.url();
      await phone.locator(".row", { hasText: "inside.txt" }).click();
      const modal = phone.locator("#previewModal[open]");
      await modal.locator("pre", { hasText: "in a folder" }).waitFor();
      const head = await phone.locator("#previewModal .preview-head").evaluate((e) => e.getBoundingClientRect().height);
      assert(head < 115, `${locale} ${width}: the preview's buttons are ${head} px high`);
      assert(await phone.locator("#previewCopy").isHidden());
      await phone.click("#previewMoreBtn");
      assert(await phone.locator("#previewCopy").isVisible());
      assert.equal((await seen()).over, 0, `${locale} ${width}: too wide with a preview`);
      await phone.goBack();
      await modal.waitFor({ state: "detached" });
      assert.equal(phone.url(), inside, "Back left the folder too");
      await phone.locator(".row", { hasText: "inside.txt" }).click();
      await modal.waitFor();
      await phone.click("#previewClose");
      await modal.waitFor({ state: "detached" });
      await phone.waitForFunction(() => !history.state?.preview);
      await phone.goBack();
      await phone.locator(".row", { hasText: "hello.txt" }).waitFor();
      await context.close();
    }

    const made = execFileSync(bin, ["link", dir, "hello.txt", "--once"], { env }).toString();
    const link = await open(made.match(/http:\S+/)[0]);
    await link.waitForSelector("#link:not([hidden])");
    assert.equal(await link.textContent("#linkName"), "hello.txt");
    const [file] = await Promise.all([link.waitForEvent("download"), link.click("#linkGet")]);
    assert.equal(fs.readFileSync(await file.path(), "utf8"), "hello");
    const again = await open(made.match(/http:\S+/)[0]);
    await again.waitForSelector("#gate:not([hidden]) #error:not(:empty)");
    share.p.kill();
    await new Promise((r) => share.p.on("exit", r));

    // An upload goes on when the share comes back, from where it was.
    const big = path.join(root, "big.bin"), bytes = Buffer.alloc(30 << 20, "jalantol ");
    fs.writeFileSync(big, bytes);
    start.env = { JALANTOL_TOKEN: "0123456789abcdef0123456789abcdef0123456789abcdef" };
    const first = await start("--write", "--limit", "10M");
    const up = await open(first.url + "#k=" + start.env.JALANTOL_TOKEN);
    await up.locator(".row", { hasText: "hello.txt" }).waitFor();
    await up.setInputFiles("#picker", big);
    await up.getByText(/ left$/).waitFor();
    first.p.kill("SIGKILL");
    await up.getByText("Reconnecting…").waitFor();
    start.port = new URL(first.url).port;
    const second = await start("--write");
    start.port = "";
    await up.getByText(/Uploaded 1 of 1/).waitFor({ timeout: 20000 });
    assert(fs.readFileSync(path.join(dir, "big.bin")).equals(bytes));
    second.p.kill();

    // Where downloads are limited, a file opens only after a question.
    const few = await start("--max-downloads", "1");
    const once = await open(few.url + "#k=" + start.env.JALANTOL_TOKEN);
    await once.locator(".row", { hasText: "hello.txt" }).click();
    await once.getByText(/allows 1 more download, and opening a file counts/).waitFor();
    assert.equal(few.p.exitCode, null);
    const ended = new Promise((r) => few.p.on("exit", r));
    await once.getByText("Open anyway").click();
    await once.locator("#previewBody pre", { hasText: "hello" }).waitFor();
    await ended;
    start.env = {};

    const inbox = await start("--drop-only");
    const drop = await open(inbox.url + "#k=" + inbox.key);
    await drop.waitForSelector("#browser:not([hidden])");
    await drop.getByText(/Drop-only/).first().waitFor();
    assert(await drop.locator(".tools").isHidden());
    const upload = { name: "hello.txt", mimeType: "text/plain", buffer: Buffer.from("second") };
    await drop.setInputFiles("input[type=file]", upload);
    await drop.getByText(/Uploaded 1 of 1/).waitFor();
    // The name was taken: both files are kept.
    assert.equal(fs.readFileSync(path.join(dir, "hello.txt"), "utf8"), "hello");
    assert.equal(fs.readFileSync(path.join(dir, "hello (2).txt"), "utf8"), "second");
    assert.deepEqual(errors, []);
    console.log("Share access flow passed");
  } catch (e) {
    console.error("Share access flow failed: " + (e?.stack || e), errors);
    process.exitCode = 1;
  } finally {
    kids.forEach((k) => k.kill());
    await browser.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
})();
