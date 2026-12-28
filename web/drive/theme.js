"use strict";
// Shared Dark / Light / Auto theme sync across setup.html, share.html, sync.html, and index.html.
(function () {
  const KEY = "jtTheme";
  const apply = (mode) => {
    const clean = mode === "dark" || mode === "light" ? mode : "auto";
    if (clean === "auto") delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = clean;
    try { localStorage.setItem(KEY, clean); } catch {}
    const btn = document.getElementById("themeToggle");
    if (btn) {
      btn.textContent = clean === "dark" ? "Dark" : clean === "light" ? "Light" : "Auto";
      btn.title = `Theme: ${btn.textContent} (click to switch Auto / Dark / Light)`;
    }
    window.dispatchEvent(new CustomEvent("jt-theme", { detail: clean }));
  };
  let saved = "auto";
  try { saved = localStorage.getItem(KEY) || "auto"; } catch {}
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
      const cur = document.documentElement.dataset.theme || "auto";
      apply(cur === "auto" ? "dark" : cur === "dark" ? "light" : "auto");
    };
    const status = document.getElementById("status");
    if (status && status.parentNode === header) header.insertBefore(btn, status);
    else header.append(btn);
    apply(saved);
  });
})();
