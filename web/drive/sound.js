"use strict";
// Shared click-free singleton AudioContext chimes & lightweight inline SVG sparkline.
(() => {
  let ctx = null, idle = null;
  function ensure() {
    if (!window.AudioContext) return null;
    if (!ctx || ctx.state === "closed") ctx = new AudioContext();
    clearTimeout(idle);
    idle = setTimeout(() => {
      if (ctx && ctx.state === "running") ctx.suspend().catch(() => {});
    }, 15000);
    return ctx;
  }
  function cancelSpeech() {
    try { window.speechSynthesis?.cancel(); } catch {}
  }
  addEventListener("pagehide", () => {
    clearTimeout(idle);
    cancelSpeech();
    if (ctx && ctx.state !== "closed") ctx.close().catch(() => {});
    ctx = null;
  });
  for (const ev of ["pointerdown", "keydown"]) {
    addEventListener(ev, () => {
      if (localStorage.jtSound === "1" && ctx?.state === "suspended") ctx.resume().catch(() => {});
    }, { passive: true });
  }
  function schedule(c, kind) {
    const notes = kind === "alert"
      ? [[330, 0, 0.14], [262, 0.16, 0.18]]
      : kind === "attention"
        ? [[440, 0, 0.11], [440, 0.14, 0.11]]
        : [[523.25, 0, 0.12], [783.99, 0.11, 0.18]];
    const now = c.currentTime + 0.01;
    for (const [freq, offset, dur] of notes) {
      const osc = c.createOscillator();
      const gain = c.createGain();
      osc.type = "sine";
      osc.frequency.setValueAtTime(freq, now + offset);
      gain.gain.setValueAtTime(0.0001, now + offset);
      gain.gain.linearRampToValueAtTime(0.045, now + offset + 0.015);
      gain.gain.exponentialRampToValueAtTime(0.0001, now + offset + dur);
      osc.connect(gain).connect(c.destination);
      osc.start(now + offset);
      osc.stop(now + offset + dur + 0.01);
    }
  }
  window.jtSound = {
    cancelSpeech,
    play(kind = "complete", speech = "", force = false) {
      if (force || localStorage.jtSound === "1") {
        const c = ensure();
        if (c) {
          if (c.state === "suspended") {
            c.resume().then(() => { if (c.state === "running") schedule(c, kind); }).catch(() => {});
          } else if (c.state === "running") {
            schedule(c, kind);
          }
        }
      }
      if (speech && localStorage.jtSpeech === "1" && window.speechSynthesis) {
        try {
          window.speechSynthesis.cancel();
          const u = new SpeechSynthesisUtterance(speech);
          u.rate = 1.05;
          window.speechSynthesis.speak(u);
        } catch {}
      }
    },
  };
  window.jtSparkline = (svg, samples) => {
    if (!svg) return;
    if (!samples || samples.length < 2) { svg.hidden = true; return; }
    const w = 220, h = 28, pad = 2;
    const max = Math.max(0.5, ...samples);
    const step = (w - pad * 2) / (samples.length - 1);
    const pts = samples.map((v, i) => `${(pad + i * step).toFixed(1)},${(h - pad - (v / max) * (h - pad * 2)).toFixed(1)}`).join(" ");
    svg.innerHTML = `<polyline fill="none" stroke="var(--accent)" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" points="${pts}"/>`;
    svg.hidden = false;
  };
})();
