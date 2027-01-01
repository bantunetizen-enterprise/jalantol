// Captures the browser share page (the page a phone or laptop opens) for the
// install posts: the key prompt, the file list, a folder, a ticked selection,
// the grid view and the image preview. The share is a real `jalantol serve`
// on 127.0.0.1 with demo files and a random access key; nothing leaves the
// computer and the data lives in a folder under %TEMP% that is removed at the end.
// Usage:
//   node scripts/docs/web-share-shots.cjs <jalantol.exe> <out-dir> [spark]
// With `spark` the demo is a DGX Spark training folder (for the Spark install post).
const fs = require("node:fs"),
  os = require("node:os"),
  path = require("node:path");
const { spawn } = require("node:child_process");
const { createInterface } = require("node:readline");
const { chromium } = require(process.env.PLAYWRIGHT_CORE || "playwright-core");

const [bin, outDir, flavor] = process.argv.slice(2);
if (!bin || !outDir) {
  console.error("Usage: node scripts/docs/web-share-shots.cjs <jalantol-bin> <out-dir> [spark]");
  process.exit(2);
}
const spark = flavor === "spark";
fs.mkdirSync(outDir, { recursive: true });

// A small scenic picture drawn by the browser, so the thumbnails and the preview show something.
async function picture(browser, file, w, h, [a, b, c], type) {
  const page = await browser.newPage({ viewport: { width: w, height: h } });
  await page.setContent(
    `<body style="margin:0;width:${w}px;height:${h}px;background:linear-gradient(${a} 0%,${b} 62%,${c} 62%,${c} 100%);position:relative;overflow:hidden">` +
      `<div style="position:absolute;left:62%;top:18%;width:${h * 0.2}px;height:${h * 0.2}px;border-radius:50%;background:#fff3b8;opacity:.9"></div>` +
      `<div style="position:absolute;left:-10%;top:48%;width:70%;height:40%;border-radius:50%;background:${c};filter:brightness(1.2)"></div></body>`,
  );
  await page.screenshot({ path: file, type });
  await page.close();
}

async function makeDemo(browser, dir) {
  const w = (rel, data) => {
    fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
    fs.writeFileSync(path.join(dir, rel), data);
  };
  if (spark) {
    w("README-eksperimen.txt", "Eksperimen fine-tune v2 di DGX Spark.\nEpoch terbaik: 30 (val_loss 0.214).\n");
    w("metrics.csv", "epoch,train_loss,val_loss,accuracy\n10,0.412,0.445,0.841\n20,0.238,0.291,0.903\n30,0.142,0.214,0.936\n");
    w("checkpoint-epoch30.safetensors", Buffer.alloc(4_800_000, 0x5a));
    w("laporan-evaluasi.pdf", Buffer.alloc(640_000, 0x25));
    fs.mkdirSync(path.join(dir, "sampel-gambar"), { recursive: true });
    await picture(browser, path.join(dir, "sampel-gambar", "epoch30-grid.jpg"), 900, 560, ["#2b3a67", "#496a9b", "#1c2a48"], "jpeg");
    await picture(browser, path.join(dir, "sampel-gambar", "epoch10-grid.jpg"), 900, 560, ["#43335b", "#7a5c92", "#2a1f3d"], "jpeg");
    fs.mkdirSync(path.join(dir, "logs"), { recursive: true });
    w("logs/train.log", "step 12000 loss 0.142\nstep 12100 loss 0.139\n");
    return;
  }
  w("README.txt", "Folder contoh untuk tutorial Jalantol.\n");
  fs.mkdirSync(path.join(dir, "Dokumen"), { recursive: true });
  fs.mkdirSync(path.join(dir, "Inbox"), { recursive: true });
  fs.mkdirSync(path.join(dir, "Video"), { recursive: true });
  w("Dokumen/Catatan-rapat.txt", "Rapat Senin: bahas jadwal rilis.\n");
  w("Dokumen/Anggaran.csv", "bulan,biaya\nJan,1200000\nFeb,980000\n");
  w("Video/klip-pantai.mp4", Buffer.alloc(150_000, 0x11));
  const fotos = path.join(dir, "Foto Liburan");
  fs.mkdirSync(fotos, { recursive: true });
  await picture(browser, path.join(fotos, "keluarga.jpg"), 1200, 760, ["#ffd9a0", "#f08a5d", "#3d5a80"], "jpeg");
  await picture(browser, path.join(fotos, "pantai-kuta.jpg"), 1200, 760, ["#9fd8ef", "#e9f6fb", "#d9b878"], "jpeg");
  await picture(browser, path.join(fotos, "sunset-tanah-lot.jpg"), 1200, 760, ["#ff9966", "#ff5e62", "#2b2d42"], "jpeg");
}

async function startShare(dir) {
  const args = ["serve", dir, "--bind", "127.0.0.1", "--port", "0"];
  if (!spark) args.push("--write");
  const child = spawn(bin, args, { windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
  let url = "", key = "";
  for await (const line of createInterface({ input: child.stdout })) {
    const u = line.match(/http:\/\/127\.0\.0\.1:\d+\//);
    if (u) url = u[0];
    const k = line.match(/Access key:\s*([0-9A-Za-z]{32,})/);
    if (k) key = k[1];
    if (url && key) break;
  }
  if (!url || !key) {
    child.kill();
    throw Error("could not read the share address and key");
  }
  return { child, url, key };
}

(async () => {
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM_PATH });
  const demo = fs.mkdtempSync(path.join(os.tmpdir(), "jalantol-web-shots-"));
  const share = path.join(demo, spark ? "hasil-spark" : "Berbagi");
  fs.mkdirSync(share);
  await makeDemo(browser, share);
  const { child, url, key } = await startShare(share);
  const shown = spark ? "100.64.0.10:7433" : "127.0.0.1:7433";
  const rewrite = (page) =>
    page.evaluate(
      ([h, t]) => {
        document.querySelectorAll(".host").forEach((el) => (el.textContent = h));
        const title = document.getElementById("title");
        if (title) title.textContent = t;
      },
      [shown, spark ? "hasil-spark" : "Berbagi"],
    );
  const errors = [];
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 }, colorScheme: "light", reducedMotion: "reduce" });
    page.on("pageerror", (e) => errors.push(e.message));
    await page.goto(url);
    await page.waitForSelector("#gate:not([hidden])");
    await rewrite(page);
    await page.waitForTimeout(250);
    await page.screenshot({ path: path.join(outDir, spark ? "07-browser-kunci.png" : "06-browser-minta-kunci.png") });
    await page.fill("#key", key);
    await page.click("#connect button.primary");
    await page.waitForSelector("#browser:not([hidden])");
    await page.waitForSelector("#rows .row, #rows input[type='checkbox']");
    await rewrite(page);
    await page.waitForTimeout(400);
    await page.screenshot({ path: path.join(outDir, spark ? "08-browser-file.png" : "07-browser-daftar-file.png") });
    if (!spark) {
      await page.getByText("Foto Liburan", { exact: true }).first().click();
      await page.waitForSelector("#rows >> text=pantai-kuta.jpg");
      await rewrite(page);
      await page.waitForTimeout(400);
      await page.screenshot({ path: path.join(outDir, "08-browser-isi-folder.png") });
      const boxes = page.locator("#rows input[type='checkbox']");
      await boxes.nth(1).check();
      await boxes.nth(2).check();
      await page.waitForSelector("#selection:not([hidden])");
      await page.waitForTimeout(250);
      await page.screenshot({ path: path.join(outDir, "19-browser-pilih-zip.png") });
      await page.click("#clear");
      await page.click("#viewMode");
      await page.waitForTimeout(900);
      await page.screenshot({ path: path.join(outDir, "22-browser-tampilan-grid.png") });
      await page.click("#viewMode");
      await page.locator("#rows .row-action", { hasText: "Preview" }).nth(1).click();
      await page.waitForSelector("#previewModal[open]");
      await page.waitForTimeout(900);
      await page.screenshot({ path: path.join(outDir, "23-browser-preview-gambar.png") });
    }
    await page.close();
  } finally {
    child.kill();
    await browser.close();
    fs.rmSync(demo, { recursive: true, force: true });
  }
  if (errors.length) throw Error("page errors: " + errors.join("; "));
  console.log("web-share-shots done");
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
