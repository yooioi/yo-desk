import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { type Language, setLanguage, t } from "./i18n";
import "./tray.css";

type Theme = "system" | "light" | "dark";
type Submenu = "language" | "theme";
type MenuView = {
  ticket: number; language: Language; theme: Theme; host: boolean;
  paused: boolean; muted: boolean; width: number; side: "left" | "right" | "overlay";
};

const root = document.getElementById("tray-root") as HTMLElement;
const error = document.getElementById("tray-error") as HTMLElement;
const triggers = {
  language: document.getElementById("language-trigger") as HTMLButtonElement,
  theme: document.getElementById("theme-trigger") as HTMLButtonElement,
};
const menus = {
  language: document.getElementById("language-menu") as HTMLElement,
  theme: document.getElementById("theme-menu") as HTMLElement,
};
const systemDark = matchMedia("(prefers-color-scheme: dark)");
let current: MenuView | undefined;
let openMenu: Submenu | undefined;
let hoverTimer = 0;
let acting = false;

function theme(): void {
  const selected = current?.theme ?? "system";
  document.documentElement.dataset.theme = selected === "system"
    ? (systemDark.matches ? "dark" : "light") : selected;
}

systemDark.addEventListener("change", theme);

function setSharing(id: string, label: string, icon: string, enabled: boolean): void {
  const button = document.getElementById(id) as HTMLButtonElement;
  button.disabled = !enabled;
  button.querySelector("span")!.textContent = t(label);
  button.querySelector("use")!.setAttribute("href", "#" + icon);
}

function items(panel: HTMLElement): HTMLButtonElement[] {
  return [...panel.querySelectorAll<HTMLButtonElement>("button:not(:disabled):not([hidden])")];
}

function showSubmenu(next?: Submenu, focus = false): void {
  window.clearTimeout(hoverTimer);
  root.classList.toggle("covered", !!next && current?.side === "overlay");
  for (const name of ["language", "theme"] as const) {
    const expanded = name === next;
    triggers[name].setAttribute("aria-expanded", String(expanded));
    menus[name].hidden = !expanded;
  }
  openMenu = next;
  if (!next) return;
  alignSubmenu(next);
  if (focus) items(menus[next])[0]?.focus();
}

function leaveSubmenu(): void {
  const trigger = openMenu && triggers[openMenu];
  showSubmenu();
  if (trigger) trigger.focus();
}

function alignSubmenu(name: Submenu): void {
  if (current?.side === "overlay") {
    menus[name].style.top = "";
    return;
  }
  const pad = root.offsetTop;
  const top = Math.max(pad, Math.min(triggers[name].getBoundingClientRect().top,
    window.innerHeight - pad - menus[name].offsetHeight));
  menus[name].style.top = top + "px";
}

window.addEventListener("resize", () => {
  if (openMenu) alignSubmenu(openMenu);
});

function prepare(view: MenuView): void {
  current = view;
  acting = false;
  showSubmenu();
  error.hidden = true;
  setLanguage(view.language);
  theme();
  document.documentElement.dataset.side = view.side;
  document.documentElement.style.setProperty("--main-width", view.width + "px");
  setSharing("input-action", view.paused ? "恢复键鼠共享" : "暂停键鼠共享",
    view.paused ? "play" : "pause", view.host);
  setSharing("audio-action", view.muted ? "取消远端音频静音" : "静音远端音频",
    view.muted ? "speaker" : "speaker-off", view.host);
  for (const name of ["language", "theme"] as const) {
    menus[name].querySelector<HTMLButtonElement>(".submenu-back")!.hidden = view.side !== "overlay";
    for (const item of menus[name].querySelectorAll<HTMLButtonElement>("[data-value]")) {
      item.setAttribute("aria-checked", String(item.dataset.value === view[name]));
    }
  }
  root.focus({ preventScroll: true });
  void invoke("tray_present", { ticket: view.ticket }).catch(() => {});
}

async function activate(kind: string, value?: string): Promise<void> {
  if (!current || acting) return;
  const { ticket } = current;
  acting = true;
  try {
    await invoke("tray_action", { ticket, action: { kind, value } });
  } catch {
    if (current?.ticket === ticket) {
      error.textContent = t("操作未完成，请重试。");
      error.hidden = false;
    }
  } finally {
    if (current?.ticket === ticket) acting = false;
  }
}

for (const item of document.querySelectorAll<HTMLButtonElement>("[data-action]")) {
  item.addEventListener("click", () => {
    void activate(item.dataset.action!, item.dataset.value);
  });
}

for (const item of root.querySelectorAll<HTMLButtonElement>("button")) {
  const submenu = item.dataset.submenu as Submenu | undefined;
  item.addEventListener("pointerenter", (event) => {
    if (event.pointerType !== "mouse") return;
    window.clearTimeout(hoverTimer);
    hoverTimer = window.setTimeout(() => showSubmenu(submenu), 120);
  });
  item.addEventListener("pointerleave", () => window.clearTimeout(hoverTimer));
  if (submenu) {
    item.addEventListener("click", (event) => {
      showSubmenu(submenu, event.detail === 0 || current?.side === "overlay");
    });
  }
}

for (const menu of Object.values(menus)) {
  menu.addEventListener("pointerenter", () => window.clearTimeout(hoverTimer));
  menu.querySelector(".submenu-back")!.addEventListener("click", leaveSubmenu);
}

document.addEventListener("pointerdown", (event) => {
  if (event.target instanceof Element && !event.target.closest(".tray-panel")) void activate("dismiss");
});
document.addEventListener("contextmenu", (event) => event.preventDefault());

document.addEventListener("keydown", (event) => {
  const active = document.activeElement;
  const inside = openMenu && (menus[openMenu].contains(active) || current?.side === "overlay");
  const key = event.key;
  const outward = current?.side === "left" ? "ArrowLeft" : "ArrowRight";
  const inward = outward === "ArrowLeft" ? "ArrowRight" : "ArrowLeft";
  if (key === "Escape" || (openMenu && inside && key === inward)) {
    if (openMenu) {
      leaveSubmenu();
    } else {
      void activate("dismiss");
    }
  } else if (!inside && (key === outward || key === "ArrowRight")) {
    const next = (active as HTMLElement | null)?.dataset.submenu as Submenu | undefined;
    if (!next) return;
    showSubmenu(next, true);
  } else if (["ArrowDown", "ArrowUp", "Tab", "Home", "End"].includes(key)) {
    const group = items(inside && openMenu ? menus[openMenu] : root);
    if (!inside && openMenu) showSubmenu();
    const index = group.indexOf(active as HTMLButtonElement);
    const step = key === "ArrowUp" || (key === "Tab" && event.shiftKey) ? -1 : 1;
    const next = key === "Home" ? 0 : key === "End" ? group.length - 1
      : (Math.max(index, step === -1 ? 0 : -1) + step + group.length) % group.length;
    group[next]?.focus();
  } else {
    return;
  }
  event.preventDefault();
});

void listen<MenuView>("tray-menu-prepare", (event) => prepare(event.payload))
  .then(() => invoke("tray_ready")).catch(() => {});
