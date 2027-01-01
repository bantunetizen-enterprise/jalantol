const crypto = require("node:crypto"),
  fs = require("node:fs"),
  os = require("node:os"),
  path = require("node:path"),
  assert = require("node:assert/strict");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright-core");
const { spawn } = require("node:child_process");
const { createInterface } = require("node:readline");

// Minimal 1x1 PNG and 0.05s silent PCM WAV fixtures for browser media tests.
const PNG_1X1 = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
  "base64",
);
function tinyWav() {
  const samples = 400; // 0.05s @ 8kHz mono 8-bit PCM
  const buf = Buffer.alloc(44 + samples);
  buf.write("RIFF", 0);
  buf.writeUInt32LE(36 + samples, 4);
  buf.write("WAVEfmt ", 8);
  buf.writeUInt32LE(16, 16);
  buf.writeUInt16LE(1, 20);
  buf.writeUInt16LE(1, 22);
  buf.writeUInt32LE(8000, 24);
  buf.writeUInt32LE(8000, 28);
  buf.writeUInt16LE(1, 32);
  buf.writeUInt16LE(8, 34);
  buf.write("data", 36);
  buf.writeUInt32LE(samples, 40);
  buf.fill(128, 44);
  return buf;
}

(async () => {
  const bin = process.argv[2];
  assert(bin, "Usage: node scripts/share-ui.cjs <path-to-jalantol>");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "jalantol-share-ui-"));
  const source = fs.mkdtempSync(path.join(os.tmpdir(), "jalantol-share-ui-src-"));
  const key = crypto.randomBytes(24).toString("hex");
  fs.writeFileSync(path.join(dir, "readme.txt"), "hello from share ui");
  fs.writeFileSync(
    path.join(dir, "notes.md"),
    "# Release Notes\n\n- **Fast** local transfer\n- Check `jalantol verify` works\n",
  );
  fs.writeFileSync(path.join(dir, "config.json"), '{"mode":"fast","port":7433}');
  fs.writeFileSync(path.join(dir, "metrics.csv"), "name,score\nalpha,98\nbeta,87\n");
  fs.writeFileSync(path.join(dir, "pixel.png"), PNG_1X1);
  fs.writeFileSync(
    path.join(dir, "icon.svg"),
    '<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16" fill="green"/></svg>',
  );
  fs.writeFileSync(path.join(dir, "a-tone.wav"), tinyWav());
  fs.writeFileSync(path.join(dir, "b-tone.wav"), tinyWav());
  fs.mkdirSync(path.join(dir, "sub"));
  fs.writeFileSync(path.join(dir, "sub", "nested.txt"), "inside subfolder");

  const server = spawn(bin, ["serve", dir, "--port", "0", "--write"], {
    windowsHide: true,
    env: { ...process.env, JALANTOL_TOKEN: key },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const browser = await chromium.launch({
    headless: true,
    executablePath: process.env.CHROMIUM_PATH,
  });
  const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
  try {
    let url;
    for await (const line of createInterface({ input: server.stdout })) {
      if (line.startsWith("Open: http://")) {
        url = line.slice("Open: ".length).trim();
        break;
      }
    }
    assert(url, "jalantol serve did not print an Open: URL");
    server.stdout.resume();

    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    page.setDefaultTimeout(12000);

    await page.goto(url);
    await page.fill("#key", "wrong-key");
    await page.click("#connect button.primary");
    await page.waitForSelector("#error:not(:empty)");

    await page.fill("#key", key);
    await page.click("#connect button.primary");
    await page.waitForSelector("#browser:not([hidden])");
    await page.getByText("readme.txt").waitFor();

    // Theme & Compact toggles update DOM attributes cleanly.
    await page.click("#themeBtn");
    assert.equal(
      await page.evaluate(() => document.documentElement.dataset.theme),
      "dark",
    );
    await page.click("#compactBtn");
    assert(await page.evaluate(() => document.body.classList.contains("compact")));
    await page.click("#compactBtn");

    // Category filter pills & clickable Folder Composition bar filter cleanly.
    await page.waitForSelector("#catBar:not([hidden])");
    await page.waitForSelector("#compBar:not([hidden])");
    await page.click("#catBar button:has-text('Media')");
    assert.equal(await page.locator("#rows .item").count(), 2);
    await page.click("#compBar button.seg-doc");
    assert.equal(await page.locator("#rows .item").count(), 4);
    await page.click("#compBar button.seg-doc");
    assert.equal(await page.locator("#rows .item").count(), 9);

    // Keyboard J + Enter opens focused folder, and Backspace returns to parent even with row focused.
    await page.keyboard.press("j");
    await page.keyboard.press("Enter");
    await page.locator("#rows .item").getByText("nested.txt").waitFor();
    await page.keyboard.press("j");
    await page.keyboard.press("Backspace");
    await page.locator("#rows .item").getByText("readme.txt").waitFor();

    // Navigating A -> B -> A -> B must always render B (never get stuck on A via ETag 304).
    await page.locator('#rows .item:has-text("sub") .row').click();
    await page.locator("#rows .item").getByText("nested.txt").waitFor();
    await page.click('#crumbs button:has-text("Home")');
    await page.locator("#rows .item").getByText("readme.txt").waitFor();
    await page.locator('#rows .item:has-text("sub") .row').click();
    await page.locator("#rows .item").getByText("nested.txt").waitFor();
    await page.click('#crumbs button:has-text("Home")');
    await page.locator("#rows .item").getByText("readme.txt").waitFor();

    // Grid view lazy-loads raster images via /stream/{ticket} and keeps SVG as badge tile.
    await page.click("#viewMode");
    await page.waitForSelector("#rows.grid-view");
    await page.waitForSelector('#rows.grid-view img[src^="/stream/"]');
    assert.equal(await page.locator('#rows.grid-view img[alt="icon.svg"]').count(), 0);
    await page.click("#viewMode");
    await page.waitForSelector("#rows:not(.grid-view)");

    // Text preview opens directly on row click (consistent with Grid view), with Download on .row-action.
    await page.locator('#rows .item:has-text("readme.txt") .row').click();
    await page.waitForSelector("#previewModal[open]");
    await page.locator("#previewBody pre").getByText("hello from share ui").waitFor();
    assert(await page.locator("#previewCopy").isVisible());
    assert(await page.locator("#previewGuest").isVisible());
    await page.click("#previewGuest");
    await page.waitForSelector("#guestQrBox:not([hidden])");
    await page.waitForSelector("#guestQrBox .qr-svg svg");
    await page.click('#guestQrBox button:has-text("Revoke")');
    await page.waitForSelector("#guestQrBox[hidden]", { state: "attached" });
    await page.click("#previewClose");
    await page.waitForSelector("#previewModal:not([open])", { state: "attached" });

    // Markdown preview renders Formatted view by default, toggles to Raw, and highlights Find-in-file matches.
    await page.locator('#rows .item:has-text("notes.md") .row').click();
    await page.waitForSelector("#previewModal[open]");
    await page.locator("#previewBody .md-view h1").getByText("Release Notes").waitFor();
    await page.click('#previewBody button:has-text("Formatted")');
    await page.locator("#previewBody pre").getByText("# Release Notes").waitFor();
    await page.fill("#previewBody .find-bar input", "verify");
    await page.waitForSelector("#previewBody mark.hit");
    await page.click("#previewClose");
    await page.waitForSelector("#previewModal:not([open])", { state: "attached" });

    // JSON preview starts Pretty, toggles to Raw, and Find-in-file searches the active Raw text.
    await page.locator('#rows .item:has-text("config.json") .row').click();
    await page.waitForSelector("#previewModal[open]");
    await page.click('#previewBody button:has-text("Pretty JSON")');
    await page.fill("#previewBody .find-bar input", "7433");
    await page.waitForSelector("#previewBody mark.hit");
    assert.equal(
      await page.locator("#previewBody pre").textContent(),
      '{"mode":"fast","port":7433}',
    );
    await page.click("#previewClose");
    await page.waitForSelector("#previewModal:not([open])", { state: "attached" });

    // CSV preview renders a sortable HTML table and toggles cleanly to raw text.
    await page.locator('#rows .item:has-text("metrics.csv") .row').click();
    await page.waitForSelector("#previewModal[open]");
    await page.waitForSelector("#previewBody table.csv-table");
    await page.locator("#previewBody table.csv-table td").getByText("alpha").waitFor();
    await page.click('#previewBody table.csv-table th:has-text("score")');
    assert.equal(
      await page.locator("#previewBody table.csv-table tbody tr:first-child td:first-child").textContent(),
      "beta",
    );
    await page.click('#previewBody button:has-text("Table view")');
    await page.waitForSelector("#previewBody pre");
    await page.click("#previewClose");
    await page.waitForSelector("#previewModal:not([open])", { state: "attached" });

    // SVG preview safely falls back to a Blob URL rather than /stream/{ticket}.
    await page.locator('#rows .item:has-text("icon.svg") .row').click();
    await page.waitForSelector("#previewModal[open]");
    await page.waitForSelector('#previewBody img[src^="blob:"]');
    await page.click("#previewClose");

    // Audio streaming via /stream/{ticket}, visualizer, Voice Boost, Timestamp, and Mini-Player playlist skipping.
    await page.locator('#rows .item:has-text("a-tone.wav") .row').click();
    await page.waitForSelector("#previewModal[open]");
    await page.waitForSelector('#previewBody audio[src^="/stream/"]');
    await page.waitForSelector("#previewBody canvas.audio-viz");
    await page.waitForSelector('#previewBody button:has-text("Voice boost")');
    await page.waitForSelector('#previewBody button:has-text("A–B")');
    await page.click('#previewBody button:has-text("Voice boost")');
    assert(await page.locator('#previewBody button:has-text("Voice boost").active').isVisible());
    await page.waitForSelector('#previewBody button:has-text("@ 00:00")');
    await page.click('#previewBody button:has-text("Play in bar")');
    await page.waitForSelector("#miniPlayer:not([hidden])");
    assert.equal(await page.textContent("#miniTitle"), "a-tone.wav");
    assert(await page.locator("#miniNext").isVisible());
    await page.click("#miniNext");
    await page.waitForFunction(
      () => document.getElementById("miniTitle")?.textContent === "b-tone.wav",
    );
    await page.click("#miniClose");
    await page.waitForSelector("#miniPlayer[hidden]", { state: "attached" });

    // Quick text note upload writes verified file to the share.
    await page.click("#sendNote");
    await page.waitForSelector("#noteModal[open]");
    await page.fill("#noteName", "e2e-note.txt");
    await page.fill("#noteText", "uploaded from playwright");
    await page.click('#noteForm button[type="submit"]');
    await page.locator("#rows .item").getByText("e2e-note.txt").waitFor();
    assert.equal(
      fs.readFileSync(path.join(dir, "e2e-note.txt"), "utf8"),
      "uploaded from playwright",
    );

    // "Optimize photos & strip GPS" sends no photo with its metadata, whatever its
    // size, keeps the folders of a picked folder, and refuses what it cannot clean.
    const photo = async (width) => Buffer.from(await page.evaluate(async (w) => {
      const c = document.createElement("canvas");
      c.width = w; c.height = Math.round(w / 2);
      const ctx = c.getContext("2d");
      const noise = ctx.createImageData(c.width, c.height);
      for (let i = 0; i < noise.data.length; i++) noise.data[i] = i % 4 === 3 ? 255 : Math.random() * 256;
      ctx.putImageData(noise, 0, 0);
      const blob = await new Promise((r) => c.toBlob(r, "image/jpeg", 0.6));
      return Array.from(new Uint8Array(await blob.arrayBuffer()));
    }, width));
    const tagged = (jpeg) => {
      const tag = Buffer.concat([Buffer.from("Exif\0\0"), Buffer.from("GPSLatitude-secret")]);
      const head = Buffer.from([0xff, 0xe1, 0, tag.length + 2]);
      return Buffer.concat([jpeg.subarray(0, 2), head, tag, jpeg.subarray(2)]);
    };
    const trip = path.join(source, "Trip");
    fs.mkdirSync(path.join(trip, "day1"), { recursive: true });
    fs.mkdirSync(path.join(trip, "day2"), { recursive: true });
    const small = tagged(await photo(64));
    const large = tagged(await photo(2400));
    assert(small.length < 300 * 1024 && large.length > 300 * 1024);
    fs.writeFileSync(path.join(trip, "day1", "IMG_1.jpg"), small);
    fs.writeFileSync(path.join(trip, "day2", "IMG_1.jpg"), large);
    fs.writeFileSync(path.join(trip, "day2", "IMG_2.heic"), "ftypheic Exif GPS");
    fs.writeFileSync(path.join(trip, "day2", "plan.txt"), "Exif is only a word here");
    await page.check("#optPhotos");
    await page.setInputFiles("#folderPicker", trip);
    await page.locator("#failures").getByText("IMG_2.heic").waitFor();
    const arrived = (...p) => path.join(dir, "Trip", ...p);
    for (const day of ["day1", "day2"]) {
      const sent = fs.readFileSync(arrived(day, "IMG_1.jpg"));
      assert(!sent.includes("Exif") && !sent.includes("secret"), day + " kept its metadata");
      assert.equal(sent.readUInt16BE(0), 0xffd8);
    }
    assert.equal(fs.readFileSync(arrived("day2", "plan.txt"), "utf8"), "Exif is only a word here");
    assert(!fs.existsSync(arrived("day2", "IMG_2.heic")));
    // Sending it as it is takes an explicit choice.
    await page.uncheck("#optPhotos");
    await page.click("#retry");
    await page.waitForFunction(() => !document.getElementById("failures").textContent);
    await page.getByText("Uploaded 1 of 1").waitFor();
    assert(fs.existsSync(arrived("day2", "IMG_2.heic")));

    // Disconnect clears session, reloads, and returns to access-key gate.
    await Promise.all([
      page.waitForEvent("load"),
      page.click("#leave"),
    ]);
    await page.waitForSelector("#gate:not([hidden])");
    assert.deepEqual(errors, []);
    console.log("Web share UI flow passed");
  } catch (e) {
    console.error("Web share UI flow failed: " + (e?.stack || e));
    process.exitCode = 1;
  } finally {
    const exited = new Promise((r) => server.once("exit", r));
    server.kill();
    await Promise.race([exited, new Promise((r) => setTimeout(r, 3000))]);
    await browser.close();
    for (const made of [dir, source]) {
      try { fs.rmSync(made, { recursive: true, force: true }); } catch {}
    }
  }
})();
