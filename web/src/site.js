import {
  ArrowRight,
  BadgeInfo,
  Check,
  Copy,
  ExternalLink,
  GitBranch,
  Menu,
  Play,
  Search,
  TriangleAlert,
  X,
  createIcons,
} from "lucide";
import { localPath, withBase } from "./base.js";

export const icons = {
  ArrowRight,
  BadgeInfo,
  Check,
  Copy,
  ExternalLink,
  GitBranch,
  Menu,
  Play,
  Search,
  TriangleAlert,
  X,
};

export function renderIcons(root = document) {
  createIcons({ icons, attrs: { "stroke-width": 1.8 }, root });
}

const navigation = [
  ["Overview", "/"],
  ["Language", "/language.html"],
  ["Compare", "/compare.html"],
  ["Demos", "/demos.html"],
  ["Projects", "/lilastro.html"],
  ["Playground", "/playground.html"],
];

function navigationSection(pathname) {
  const path = localPath(pathname);
  if (path === "/" || path.endsWith("/index.html")) return "/";
  if (path.endsWith("/language.html") || path.endsWith("/docs.html")) return "/language.html";
  if (
    [
      "/compare.html",
      "/benchmarks.html",
      "/explorer.html",
      "/libraries.html",
      "/benchmark-detail.html",
      "/roadmap.html",
    ].some((href) => path.endsWith(href))
  ) {
    return "/compare.html";
  }
  if (path.endsWith("/demos.html") || path.endsWith("/marketplace.html")) return "/demos.html";
  if (["/lilastro.html", "/lastro.html", "/solidlil.html", "/delivery.html"].some((href) => path.endsWith(href))) {
    return "/lilastro.html";
  }
  if (path.endsWith("/playground.html")) return "/playground.html";
  return "";
}

function setupGlobalNavigation() {
  const nav = document.querySelector(".site-nav");
  if (!nav) return;
  const active = navigationSection(window.location.pathname);
  nav.innerHTML = navigation
    .map(([label, href]) => `<a${active === href ? ' class="active" aria-current="page"' : ""} href="${withBase(href)}">${label}</a>`)
    .join("");
  document.querySelector(".wordmark")?.setAttribute("aria-label", "LilScript home");
}

function setupNavigation() {
  const toggle = document.querySelector(".nav-toggle");
  const nav = document.querySelector(".site-nav");
  if (!toggle || !nav) return;

  toggle.addEventListener("click", () => {
    const open = nav.classList.toggle("open");
    toggle.setAttribute("aria-expanded", String(open));
    toggle.innerHTML = `<i data-lucide="${open ? "x" : "menu"}" aria-hidden="true"></i>`;
    renderIcons(toggle);
  });
}

function setupVariationToolbars() {
  const toolbars = [...document.querySelectorAll('[data-variation-toolbar]')];
  if (!toolbars.length) return;
  const nativeFocusgroup = 'focusGroup' in HTMLElement.prototype;
  const applyMode = (mode) => {
    for (const bar of toolbars) {
      const targetId = bar.getAttribute('aria-controls');
      const target = targetId ? document.getElementById(targetId) : null;
      if (target) target.dataset.variationView = mode;
      for (const btn of bar.querySelectorAll('button[data-variation-mode]')) {
        btn.setAttribute('aria-pressed', String(btn.dataset.variationMode === mode));
      }
    }
  };
  for (const bar of toolbars) {
    const items = [...bar.querySelectorAll('button[data-variation-mode]')];
    bar.addEventListener('click', (event) => {
      const btn = event.target.closest('button[data-variation-mode]');
      if (!btn || btn.getAttribute('aria-disabled') === 'true') return;
      applyMode(btn.dataset.variationMode);
    });
    if (!nativeFocusgroup && items.length) {
      items.forEach((b, i) => { b.tabIndex = i ? -1 : 0; });
      bar.addEventListener('focusin', ({ target }) => {
        if (items.includes(target)) items.forEach((b) => { b.tabIndex = b === target ? 0 : -1; });
      });
      bar.addEventListener('keydown', (event) => {
        const current = items.indexOf(document.activeElement);
        if (current < 0) return;
        const rtl = getComputedStyle(bar).direction === 'rtl';
        let next = -1;
        if (event.key === 'ArrowRight') next = (current + (rtl ? -1 : 1) + items.length) % items.length;
        else if (event.key === 'ArrowLeft') next = (current + (rtl ? 1 : -1) + items.length) % items.length;
        else if (event.key === 'Home') next = 0;
        else if (event.key === 'End') next = items.length - 1;
        if (next >= 0) {
          event.preventDefault();
          items[next].focus();
        }
      });
    }
  }
}

setupGlobalNavigation();
setupNavigation();
setupVariationToolbars();
renderIcons();
