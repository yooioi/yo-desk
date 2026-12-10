# Development instructions

These instructions apply to the entire repository. Read this file before changing code or documentation. The current implementation is the source of truth; distinguish implemented behavior, plans, and measured results.

## Project boundaries

- The application is yo-desk. Do not rename it without an explicit request.
- Repository: https://github.com/yooioi/yo-desk. License: GPL-3.0-only; include LICENSE in distributions. Windows target: Windows 10/11 x64; do not claim all historical builds were tested.
- Rust owns discovery, pairing, sessions, audio, input forwarding and screen routing. Tauri IPC carries commands and state; do not move audio samples or input event streams through the frontend.
- The frontend uses TypeScript and Vite without a UI framework. Windows is the implemented platform backend. macOS and Linux are future work; do not advertise them as supported.
- Preserve existing UI styling, translations, behavior and unrelated local changes. Do not stage, commit, push or publish without user authorization.

## Shared single-select component

All single-value dropdowns in the main window MUST use `SelectMenu` from `web/components/select-menu.ts` and its shared stylesheet. Do not add a visible native dropdown, copy the popup markup, or implement a separate picker in a page.

### Declaration and initialization

1. Declare a native single `select` with a unique `id`, unique option values and an explicitly associated `label for="…"`. Keep option values stable and independent of their translated labels.
2. Use a `.select-field` wrapper for a vertically arranged label and field. Do not wrap the generated button inside a label.
3. `web/main.ts` initializes all existing selects once. Static selects added to `index.html` are automatically enhanced. Do not instantiate them again.
4. For dynamically mounted controls, create one `SelectMenu(source)` and call `destroy()` when unmounting. The component owns the trigger, body-level popup, listeners and mutation observer.

```html
<div class="select-field">
  <label for="example">Example</label>
  <select id="example">
    <option value="default">Default</option>
    <option value="other">Other</option>
  </select>
</div>
```

### Values and saving

- The native select remains the value and form data source. Listen to its bubbling `change` event for business actions.
- `picker.value = value` updates source and display without emitting `change`. Use it for snapshot updates, reset and rollback. If assigning `source.value` directly, call `picker.refresh()` afterward.
- Option/text/disabled mutations are observed automatically. `picker.disabled` synchronizes immediately. Preserve unsaved form drafts during periodic state refreshes.
- The component must not invoke Tauri commands. Theme and zoom save immediately; shortcut and logging choices save on form submission. Preserve these distinctions.
- Output device changes retain interruption confirmation. Cancel or save failure must restore the previous value and visible label. Show save errors through the existing dismissible notification flow.
- Translate static options through `web/i18n.ts`, dynamic UI labels through `t()`, and refresh the displayed selection after a language change. Never translate device names or use option labels as stored values.

### Appearance

- Default: full-width form field, left-aligned label, neutral fill, minimum trigger height 36px, font 12px, circular up/down arrows.
- `data-select-variant="compact"`: transparent, right-aligned settings trigger with font 16px and maximum width 200px.
- `data-menu-width="188"` specifies popup width in CSS pixels; absent means at least 188px and as wide as the trigger, within viewport limits. Theme uses 188px, zoom uses 120px.
- Selection checkmarks are on by default. `data-selection-mark="none"` hides the visual check only; zoom uses this option. Always retain `aria-selected`.
- Shared popup: 15px corner radius, 6px padding, 18px backdrop blur, shadow, option font 16px, minimum option height 34px and option radius 8px. Use existing `--labels-primary` and `--fills-opaque-*` tokens with light/dark support.
- Trigger clicks must not show a border or outline. Keep neutral background feedback for keyboard focus; do not remove focus feedback entirely.
- Long trigger text truncates with a full-text title; menu labels wrap and are rendered as text, never HTML.

### Interaction and accessibility

- Only one picker can be open. Click outside, blur, navigation, viewport resize and outer scrolling close it.
- Enter/Space opens or commits; arrows move through enabled choices; Home/End move to the ends; Escape cancels uncommitted navigation; Tab closes and follows normal focus order.
- Hover/navigation does not change the value. Committing a changed value emits one `change`; choosing the current value emits none. Disabled controls/options do not commit.
- Keep `combobox`, `listbox`, `option`, label associations, `aria-expanded`, `aria-selected` and `aria-activedescendant` synchronized.
- Popup attaches to `body`, keeps an 8px viewport margin, flips above when necessary and clamps to the visible area. Maximum list height is 320px. Keyboard navigation scrolls only the list.
- Current scope is flat single selection. Do not assume support for multiple selection, groups, searching or pagination; extend the shared component deliberately if required.

## Documentation and private material

- `README.md` is English; `README.zh-CN.md` is Simplified Chinese. Keep reciprocal language links, capabilities, defaults, paths and commands synchronized.
- Public README files describe the product, practical usage, source setup, architecture and troubleshooting. Never include workstation paths, local cache/registry setup, internal acceptance targets, unpublished validation records or internal planning.
- Private notes belong under `docs/internal/`, ignored by Git. Do not force-add them or link to them from public README files. `.gitignore` does not untrack a file that is already tracked; report such a case instead of treating it as hidden.
- Detailed local notes may exist in `docs/internal/ui-components.md` and `docs/internal/MAINTENANCE.md`. They are optional in a fresh clone; this AGENTS file contains the component rules needed to continue development.
- Packaging uses an explicit public file allowlist. Never recursively package `docs/`, the workspace, caches, settings, identity keys or logs. Update the allowlist deliberately when public documentation is added.
- Do not invent repository URLs, a license, support platforms, test outcomes or performance guarantees.

## Verification

- Frontend changes: run `npm.cmd run build`; verify changed interactions and translations. Picker changes should cover mouse/keyboard selection, cancel, disabled state, drafts, dynamic options, long labels, viewport boundaries, internal scrolling and light/dark themes.
- Rust changes: run relevant `cargo test --locked` checks and, when appropriate, `cargo clippy --locked --all-targets -- -D warnings`. Tauri is a separate manifest at `src-tauri/Cargo.toml`.
- Do not disturb a user-running instance or invoke hardware/input smoke tests without considering their effect on the active desktop. Automated simulation is not evidence of two-computer hardware acceptance.
- Documentation changes: check local links/anchors, bilingual command parity, PowerShell syntax, `git diff --check`, ignore rules and packaged file contents where affected. Do not run unrelated hardware tests for documentation-only work.
- Build the portable ZIP with `npm.cmd run portable`. Inspect the archive to ensure both public README files and LICENSE are present and private material is absent. Do not claim unperformed checks.

## Rename compatibility

Keep the legacy `local.msv.link` application identifier/data directory and singleton mutex to preserve existing settings, pairing and running-instance exclusion. New diagnostic files use the yo-desk prefix. Continue reading legacy diagnostic files. Only the startup migration should refer to the former Chinese name. Product text, package names, artifacts and repository links use `yo-desk`.
