import "./select-menu.css";

/** A single-select popup backed by a native select for values, forms and change events. */
export class SelectMenu {
  private static current: SelectMenu | undefined;
  readonly button = document.createElement("button");
  private readonly menu = document.createElement("div");
  private readonly label = document.createElement("span");
  private readonly listeners = new AbortController();
  private readonly observer: MutationObserver;
  private readonly labels: HTMLLabelElement[];
  private options: HTMLElement[] = [];
  private optionsKey = "";
  private selected = "";
  private active = -1;
  private readonly originallyHidden: boolean;

  constructor(readonly source: HTMLSelectElement) {
    if (!source.id || source.multiple) throw new Error("SelectMenu requires an id and a single-select source.");
    this.originallyHidden = source.hidden;
    const id = source.id;
    this.button.id = id + "-trigger";
    this.button.type = "button";
    this.button.className = "select-trigger";
    this.button.classList.toggle("compact", source.dataset.selectVariant === "compact");
    this.button.setAttribute("role", "combobox");
    this.button.setAttribute("aria-haspopup", "listbox");
    this.button.setAttribute("aria-expanded", "false");
    this.button.setAttribute("aria-controls", id + "-menu");
    this.label.id = id + "-value";
    this.label.className = "select-value";
    const arrows = document.createElement("span");
    arrows.className = "select-arrows";
    arrows.setAttribute("aria-hidden", "true");
    this.button.append(this.label, arrows);
    this.menu.id = id + "-menu";
    this.menu.className = "select-menu";
    this.menu.classList.toggle("selection-mark", source.dataset.selectionMark !== "none");
    this.menu.setAttribute("role", "listbox");
    this.menu.hidden = true;
    this.labels = [...source.labels ?? []];
    for (const [index, label] of this.labels.entries()) {
      label.id ||= id + "-label-" + index;
      label.htmlFor = this.button.id;
    }
    const labelledBy = this.labels.map(label => label.id).join(" ");
    this.button.setAttribute("aria-labelledby", (labelledBy + " " + this.label.id).trim());
    if (labelledBy) this.menu.setAttribute("aria-labelledby", labelledBy);
    if (source.hasAttribute("aria-label")) {
      this.button.setAttribute("aria-label", source.getAttribute("aria-label")!);
      this.menu.setAttribute("aria-label", source.getAttribute("aria-label")!);
    }
    if (source.hasAttribute("aria-describedby")) {
      this.button.setAttribute("aria-describedby", source.getAttribute("aria-describedby")!);
    }
    source.hidden = true;
    source.after(this.button);
    document.body.append(this.menu);
    const signal = this.listeners.signal;
    this.button.addEventListener("click", () => this.menu.hidden ? this.open() : this.close(), { signal });
    this.button.addEventListener("keydown", event => this.keydown(event), { signal });
    this.button.addEventListener("blur", () => this.close(), { signal });
    this.button.addEventListener("focus", () => source.dispatchEvent(new Event("focus")), { signal });
    this.menu.addEventListener("pointerdown", event => event.preventDefault(), { signal });
    this.menu.addEventListener("pointermove", event => {
      const index = this.optionIndex(event.target);
      if (index >= 0) this.highlight(index);
    }, { signal });
    this.menu.addEventListener("click", event => {
      const index = this.optionIndex(event.target);
      if (index >= 0) this.choose(index);
    }, { signal });
    source.addEventListener("change", () => this.refresh(), { signal });
    source.form?.addEventListener("reset", () => queueMicrotask(() => this.refresh()), { signal });
    document.addEventListener("pointerdown", event => {
      if (event.target instanceof Node && !this.menu.contains(event.target)
        && !this.button.contains(event.target)) this.close();
    }, { signal });
    document.addEventListener("scroll", event => {
      if (event.target instanceof Node && !this.menu.contains(event.target)) this.close();
    }, { capture: true, signal });
    window.addEventListener("resize", () => this.close(), { signal });
    window.addEventListener("blur", () => this.close(), { signal });
    this.observer = new MutationObserver(() => this.refresh());
    this.observer.observe(source, { childList: true, subtree: true, characterData: true, attributes: true });
    this.refresh();
  }

  get value(): string { return this.source.value; }
  set value(value: string) { this.source.value = value; this.refresh(); }
  get disabled(): boolean { return this.source.disabled; }
  set disabled(disabled: boolean) { this.source.disabled = disabled; this.refresh(); }

  /** Call after assigning source.value; option/text/disabled mutations are observed automatically. */
  refresh(): void {
    const options = [...this.source.options];
    const key = JSON.stringify(options.map(option => [option.value, option.textContent, option.disabled]));
    const changed = this.selected !== this.value;
    const activeValue = this.options[this.active]?.dataset.value;
    const rebuilt = key !== this.optionsKey;
    if (rebuilt) {
      this.optionsKey = key;
      this.options = options.map((option, index) => {
        const row = document.createElement("div");
        row.id = this.source.id + "-option-" + index;
        row.dataset.value = option.value;
        row.setAttribute("role", "option");
        row.setAttribute("aria-disabled", String(option.disabled));
        row.textContent = option.textContent;
        row.title = option.textContent ?? "";
        return row;
      });
      this.menu.replaceChildren(...this.options);
    }
    this.selected = this.value;
    this.label.textContent = this.source.selectedOptions[0]?.textContent ?? "";
    this.button.title = this.label.textContent;
    this.button.disabled = this.disabled || !options.some(option => !option.disabled);
    this.button.setAttribute("aria-required", String(this.source.required));
    this.options.forEach((row, index) => row.setAttribute("aria-selected", String(options[index].selected)));
    if (this.button.disabled) this.close();
    else if (!this.menu.hidden) {
      if (changed || rebuilt) {
        const index = this.options.findIndex(row => row.dataset.value === (changed ? this.value : activeValue)
          && row.getAttribute("aria-disabled") !== "true");
        this.highlight(index >= 0 ? index : this.firstEnabled(), false);
      }
      this.position();
    }
  }

  close(): void {
    this.menu.hidden = true;
    this.button.setAttribute("aria-expanded", "false");
    this.button.removeAttribute("aria-activedescendant");
    if (SelectMenu.current === this) SelectMenu.current = undefined;
  }

  destroy(): void {
    this.close();
    this.listeners.abort();
    this.observer.disconnect();
    this.button.remove();
    this.menu.remove();
    this.source.hidden = this.originallyHidden;
    this.labels.forEach(label => { label.htmlFor = this.source.id; });
  }

  private optionIndex(target: EventTarget | null): number {
    const row = target instanceof Element ? target.closest<HTMLElement>("[role=option]") : null;
    return row && row.getAttribute("aria-disabled") !== "true" ? this.options.indexOf(row) : -1;
  }

  private firstEnabled(): number {
    return this.options.findIndex(row => row.getAttribute("aria-disabled") !== "true");
  }

  private open(): void {
    this.refresh();
    if (this.button.disabled) return;
    SelectMenu.current?.close();
    SelectMenu.current = this;
    this.menu.hidden = false;
    this.button.setAttribute("aria-expanded", "true");
    this.position();
    const index = this.options.findIndex(row => row.dataset.value === this.value && row.getAttribute("aria-disabled") !== "true");
    this.highlight(index >= 0 ? index : this.firstEnabled(), false);
  }

  private position(): void {
    const anchor = this.button.getBoundingClientRect();
    const margin = 8;
    const gap = 5;
    const requested = Number(this.source.dataset.menuWidth) || Math.max(188, anchor.width);
    this.menu.style.width = Math.min(requested, window.innerWidth - margin * 2) + "px";
    this.menu.style.maxHeight = Math.min(320, window.innerHeight - margin * 2) + "px";
    const bounds = this.menu.getBoundingClientRect();
    const below = window.innerHeight - anchor.bottom - margin - gap;
    const above = anchor.top - margin - gap;
    const down = below >= bounds.height || below >= above;
    const height = Math.min(bounds.height, Math.max(0, down ? below : above));
    this.menu.style.maxHeight = height + "px";
    const left = this.button.classList.contains("compact") ? anchor.right - bounds.width : anchor.left;
    this.menu.style.left = Math.max(margin, Math.min(left, window.innerWidth - bounds.width - margin)) + "px";
    const top = down ? anchor.bottom + gap : anchor.top - height - gap;
    this.menu.style.top = Math.max(margin, Math.min(top, window.innerHeight - height - margin)) + "px";
  }

  private highlight(index: number, emphasize = true): void {
    if (index < 0) return;
    this.active = index;
    this.options.forEach((row, position) => row.classList.toggle("active", emphasize && position === index));
    const option = this.options[index];
    this.button.setAttribute("aria-activedescendant", option.id);
    if (option.offsetTop < this.menu.scrollTop) this.menu.scrollTop = option.offsetTop;
    else if (option.offsetTop + option.offsetHeight > this.menu.scrollTop + this.menu.clientHeight) {
      this.menu.scrollTop = option.offsetTop + option.offsetHeight - this.menu.clientHeight;
    }
  }

  private choose(index: number): void {
    if (this.button.disabled || this.options[index]?.getAttribute("aria-disabled") !== "false") return;
    const value = this.options[index].dataset.value!;
    this.close();
    if (value === this.value) return;
    this.value = value;
    this.source.dispatchEvent(new Event("change", { bubbles: true }));
  }

  private keydown(event: KeyboardEvent): void {
    const open = !this.menu.hidden;
    if (event.key === "Tab") { this.close(); return; }
    if (event.key === "Escape") {
      if (!open) return;
      this.close();
    } else if (event.key === "Enter" || event.key === " ") {
      if (open) this.choose(this.active);
      else this.open();
    } else if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
      if (!open) this.open();
      const enabled = this.options.map((row, index) => row.getAttribute("aria-disabled") !== "true" ? index : -1).filter(index => index >= 0);
      if (!enabled.length) return;
      const step = event.key === "ArrowUp" ? -1 : 1;
      const position = enabled.indexOf(this.active);
      const index = event.key === "Home" ? enabled[0] : event.key === "End" ? enabled.at(-1)!
        : open ? enabled[(position + step + enabled.length) % enabled.length] : this.active;
      this.highlight(index);
    } else return;
    event.preventDefault();
  }
}
