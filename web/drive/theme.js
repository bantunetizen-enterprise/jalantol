"use strict";
// Shared Dark / Light / Auto theme sync across setup.html, share.html, sync.html, and index.html.
(function () {
  const KEY = "jtTheme";
  const apply = (mode) => {
    const clean = mode === "dark" || mode === "light" ? mode : "system";
    if (clean === "system") document.documentElement.dataset.theme = "system";
    else document.documentElement.dataset.theme = clean;
    try { localStorage.setItem(KEY, clean); } catch {}
    const btn = document.getElementById("themeToggle");
    if (btn) {
      btn.textContent = clean === "dark" ? "Dark" : clean === "light" ? "Light" : "Auto";
      btn.title = `Theme: ${btn.textContent} (click to switch Auto / Dark / Light)`;
    }
    window.dispatchEvent(new CustomEvent("jt-theme", { detail: clean }));
  };
  let saved = "system";
  try { saved = localStorage.getItem(KEY) || "system"; } catch {}
  apply(saved);
  addEventListener("DOMContentLoaded", () => {
    const header = document.querySelector("header");
    if (!header || document.getElementById("themeToggle")) return;
    const btn = document.createElement("button");
    btn.id = "themeToggle";
    btn.type = "button";
    btn.className = "theme-btn";
    btn.setAttribute("aria-label", "Switch theme");
    btn.onclick = () => {
      const cur = document.documentElement.dataset.theme || "system";
      apply(cur === "dark" ? "light" : cur === "light" ? "system" : "dark");
    };
    const status = document.getElementById("status");
    if (status && status.parentNode === header) header.insertBefore(btn, status);
    else header.append(btn);
    apply(saved);
  });
})();
