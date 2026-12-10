import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { type Language, setLanguage, t } from "./i18n";
import { SelectMenu } from "./components/select-menu";
import draftFileIcon from "./icons/quick-files.svg";
import draftFolderIcon from "./icons/quick-folders.svg";
import draftImageIcon from "./icons/draft-image.svg";
import draftTextIcon from "./icons/quick-text.svg";
import "./style.css";

type Role = "unset" | "host" | "peer";
type Point = { x: number; y: number };
type Rect = Point & { width: number; height: number };
type Monitor = { id: string; rect: Rect; primary: boolean };
type Device = { address: string; name: string; fingerprint: number[] };
type Shortcuts = { switch: number; return_home: number };
type LogLevel = "debug" | "info" | "warn" | "error";
type Logging = { level: LogLevel; directory: string | null };
type NetworkSettings = { control_port: number; audio_port: number; discovery_port: number; discovery_timeout_ms: number };
type Theme = "system" | "light" | "dark";
type Preferences = { language: Language; theme: Theme; font: string | null; zoom: number; silent_start: boolean; clipboard: boolean; keep_send_draft: boolean; file_offer_timeout_secs: number; auto_save_received: boolean };
type PreferenceChange = { [Key in keyof Preferences]: { kind: Key; value: Preferences[Key] } }[keyof Preferences];
type Problem = "connection" | "pairing" | "listening" | "discovery" | "input";
type Config = {
  role: Role; peer: Device | null; volume: number; muted: boolean; keyboard_paused: boolean;
  output: string | null; offset: Point | null; interface: string | null;
  network: NetworkSettings;
  receive_directory: string | null;
  peer_alias: string | null; shortcuts: Shortcuts; logging: Logging; preferences: Preferences;
};
type DraftFile = { id: number; name: string; size: number; folder_file_count: number | null };
type Snapshot = {
  send_draft: DraftFile[];
  shell_import?: [number, string | null];
  host_input_helper: boolean;
  peer_input_helper: boolean;
  peer_input_grant: boolean;
  sharing_supported: boolean;
  receive_directory: string | null;
  sharing: {
    available: boolean; folders_supported: boolean; clipboard_active: boolean; clipboard_notice: number;
    clipboard_too_large: boolean; transfer: Transfer | null; history: Transfer[];
  };
  config: Config; name: string; address: string | null; connected: boolean; listening: boolean;
  remote_focus: boolean; pairing_open: boolean; pairing: { code: string; name: string; confirmed: boolean; fingerprint: string } | null;
  input_unavailable: boolean;
  elevated_input: boolean;
  fingerprint: string;
  audio: "idle" | "streaming" | "retrying"; error: Problem | null; offset: Point;
  error_revision: number;
  connection_paused: boolean;
  peer_offline: boolean;
  listener_stopped: boolean;
  local_desktop: { monitors: Monitor[] }; remote_desktop: { monitors: Monitor[] };
};
type TransferStatus = "offered" | "waiting" | "transferring" | "complete" | "rejected" | "cancelled" | "expired" | "failed";
type Transfer = { id: number[]; attempt: number[]; retryable: boolean; status: TransferStatus; incoming: boolean; names: string[]; sizes: number[]; folder_file_counts: (number | null)[]; total: number; bytes: number; bytes_per_second: number; completed_files: number; destination: string | null; confirmation_secs_remaining: number | null };
type AudioDevice = { id: string; name: string };
type LogEntry = { time_ms: number; level: LogLevel; message: string };
type LogView = {
  settings: Logging; default_directory: string; effective_directory: string | null;
  storage_warning: string | null; entries: LogEntry[];
};
type AppInfo = { app_version: string; runtime_platform: string; elevated: boolean };
type Page = "devices" | "troubleshooting" | "layout" | "controls" | "transfer" | "logs" | "settings";
type View = { scale: number; x: number; y: number };
type Drag = { pointer: number; start: Point; offset: Point; candidate: Point; view: View };

function get<T extends HTMLElement>(id: string): T {
  const element = document.getElementById(id);
  if (!element) throw new Error("Missing UI element: " + id);
  return element as T;
}

const volume = get<HTMLInputElement>("volume");
const output = get<HTMLSelectElement>("output");
const sound = get<HTMLInputElement>("sound-enabled");
const input = get<HTMLInputElement>("input-enabled");
const canvas = get("layout-canvas");
const localScreens = get("local-screens");
const remoteScreens = get("remote-screens");
const screenMenu = get("screen-menu");
const screenRename = get<HTMLButtonElement>("screen-rename");
const dialog = get<HTMLDialogElement>("pair-dialog");
const interruptDialog = get<HTMLDialogElement>("interrupt-dialog");
const aliasDialog = get<HTMLDialogElement>("alias-dialog");
const aliasName = get<HTMLInputElement>("alias-name");
const switchKey = get<HTMLSelectElement>("switch-select");
const homeKey = get<HTMLSelectElement>("home-select");
const logLevel = get<HTMLSelectElement>("log-level");
const logDirectory = get<HTMLInputElement>("log-directory");
const languageButtons = document.querySelectorAll<HTMLButtonElement>("[data-language]");
const pickers = new Map([...document.querySelectorAll<HTMLSelectElement>("select")]
  .map(source => [source.id, new SelectMenu(source)]));
const themePicker = pickers.get("pref-theme")!;
const fontPicker = pickers.get("pref-font")!;
const zoomPicker = pickers.get("pref-zoom")!;
get("settings").addEventListener("click", event => {
  // Keep explicit labels accessible without forwarding clicks to their controls.
  if (event.target instanceof Element && event.target.closest("label[for]")) {
    event.preventDefault();
  }
});
const fileOfferTimeoutPicker = pickers.get("pref-file-offer-timeout")!;
const silentStart = get<HTMLInputElement>("pref-silent");
const clipboardSwitch = get<HTMLInputElement>("pref-clipboard");
const transferFiles = get<HTMLUListElement>("transfer-files");
const transferProgress = get("transfer-progress");
const transferProgressFill = get("transfer-progress-fill");
const addDraftFiles = get<HTMLButtonElement>("add-draft-files");
const addDraftFolders = get<HTMLButtonElement>("add-draft-folders");
const addDraftClipboard = get<HTMLButtonElement>("add-draft-clipboard");
const sendDraftButton = get<HTMLButtonElement>("send-draft-submit");
const sendDraftFiles = get<HTMLUListElement>("send-draft-files");
const addDraftText = get<HTMLButtonElement>("add-draft-text");
const editDraftText = get<HTMLButtonElement>("draft-edit-text");
const draftTextDialog = get<HTMLDialogElement>("draft-text-dialog");
const draftText = get<HTMLTextAreaElement>("draft-text");
const saveDraftText = get<HTMLButtonElement>("draft-text-save");
const draftTextName = get<HTMLInputElement>("draft-text-name");
const draftTextFile = get<HTMLLIElement>("draft-text-file");
const textEncoder = new TextEncoder();
const TEXT_FILE_LIMIT = 256 * 1024;
const FILE_LIMIT = 64;
let draftTextBody = "";
let draftTextBytes = 0;
let editorTextBytes = 0;
let textEditorTrigger: HTMLButtonElement | null = null;
const keepSendDraft = get<HTMLInputElement>("pref-keep-draft");
const autoSaveReceived = get<HTMLInputElement>("pref-auto-save");
const editedNames = new Map<number, string>();
let draftRenderKey = "";
let draftOpen = false;
let draftBusy = false;
let elevated = false;
const adminSwitch = get<HTMLInputElement>("pref-admin");
const fingerprintDialog = get<HTMLDialogElement>("local-fingerprint-dialog");
const showFingerprint = get<HTMLButtonElement>("show-local-fingerprint");
let restartingAdmin = false;
let inputHelperBusy = false;
let choosingTransferFiles = false;
let choosingReceiveDirectory = false;
type SharingDrag = "idle" | "hover" | "preparing";
let sharingDrag: SharingDrag = "idle";
let renderedTransfer = "";
let dismissedTransfer = "";
let historySignature = "";
const submittedText = new Map<string, { name: string; body: string }>();
let receiveSettingsOpen = false;
let receiveOverride: { id: string; path: string | null } | null = null;
let transferActionPending = false;
const directoryButtons = document.querySelectorAll<HTMLButtonElement>("[data-receive-directory]");
const interfaceIp = get<HTMLInputElement>("interface-ip");
const networkForm = get<HTMLFormElement>("network-form");
const networkFields = {
  control_port: get<HTMLInputElement>("control-port"),
  audio_port: get<HTMLInputElement>("audio-port"),
  discovery_port: get<HTMLInputElement>("discovery-port"),
  discovery_timeout_ms: get<HTMLInputElement>("discovery-timeout"),
};
const defaultNetwork: NetworkSettings = { control_port: 24860, audio_port: 24861, discovery_port: 24862, discovery_timeout_ms: 700 };
const networkKeys = Object.keys(networkFields) as (keyof NetworkSettings)[];
let networkDraft = 0;

function fillNetwork(settings: NetworkSettings): void {
  for (const key of networkKeys) {
    const value = String(settings[key]);
    if (networkFields[key].value !== value) networkFields[key].value = value;
  }
}
const autoStart = get<HTMLInputElement>("pref-startup");
const systemDark = matchMedia("(prefers-color-scheme: dark)");
const defaultPreferences: Preferences = { language: "zh_cn", theme: "system", font: null, zoom: 100, silent_start: false, clipboard: false, keep_send_draft: false, file_offer_timeout_secs: 60, auto_save_received: false };
const problemMessages: Record<Problem, string> = {
  connection: "无法建立副机连接。请核对副机 IPv4 地址、角色和网卡设置，并检查防火墙是否允许 yo-desk 的局域网连接。若副机尚未配对，请先开启配对。",
  pairing: "配对未完成。请在副机重新开启配对，再在两台电脑上核对并确认配对码。",
  listening: "副机暂时无法接收连接。请检查本机网络和网卡设置。",
  discovery: "暂时无法自动查找设备。可以在主机上填写副机显示的 IPv4 地址。",
  input: "键鼠暂时无法控制副机。请解锁副机并打开普通应用窗口。",
};
const levelLabels: Record<LogLevel, string> = { debug: "调试", info: "信息", warn: "警告", error: "错误" };
const pages: Record<Page, { title: string; detail: string }> = {
  devices: { title: "设备与配对", detail: "连接同一局域网里的两台电脑。" },
  troubleshooting: { title: "故障排除", detail: "按连接失败的现象检查网络和防火墙。" },
  layout: { title: "屏幕布局", detail: "设置鼠标从哪一侧切换到副机。" },
  controls: { title: "音频与键鼠", detail: "调整副机声音的播放方式和键鼠共享。" },
  transfer: { title: "文件传输", detail: "" },
  logs: { title: "日志", detail: "查看连接进度和运行异常。" },
  settings: { title: "设置", detail: "管理界面外观、启动行为和接收目录。" },
};
let page: Page = "devices";
let snapshot: Snapshot | undefined;
let dragging: Drag | undefined;
let view: View = { scale: 1, x: 0, y: 0 };
let layoutKey = "";
let outputKey = "";
let outputDevices: AudioDevice[] = [];
let localError = "";
let busy = 0;
let refreshing = false;
let guarding = false;
let logsKey = "";
let loggingKey = "";
let shortcutKey = "";
let logPickerDirectory = "";
let preferences = defaultPreferences;
let installedFonts: string[] = [];
let loadingFonts = false;
let fontListFailed = false;
let fontListLoaded = false;
let dismissedMessage = "";
let displayedMessage = "";

function applyTheme(): void {
  document.documentElement.dataset.theme = preferences.theme === "system"
    ? (systemDark.matches ? "dark" : "light") : preferences.theme;
}

function renderFont(): void {
  const saved = preferences.font;
  const missing = saved && fontListLoaded && !installedFonts.includes(saved) ? saved : "";
  const missingOption = fontPicker.source.querySelector<HTMLOptionElement>("[data-missing-font]");
  if (missingOption && missingOption.value !== missing) missingOption.remove();
  if (missing && missingOption?.value !== missing) {
    const option = new Option(missing, missing);
    option.disabled = true;
    option.dataset.missingFont = "";
    fontPicker.source.add(option);
  }
  const available = saved && installedFonts.includes(saved) ? saved : "";
  fontPicker.value = available || missing;
  document.documentElement.style.setProperty("--selected-font", available ? `"${CSS.escape(available)}",` : "");
  const hint = fontListFailed ? "无法读取 Windows 字体列表。" : missing ? "此字体未安装，当前使用默认字体。" : "";
  setText("pref-font-hint", t(hint));
  show("pref-font-hint", !!hint);
}

async function refreshFonts(): Promise<void> {
  if (loadingFonts) return;
  loadingFonts = true;
  try {
    const fonts = await invoke<string[]>("installed_fonts");
    const collator = new Intl.Collator(preferences.language === "en" ? "en" : "zh-CN");
    installedFonts = fonts.sort(collator.compare);
    const defaultOption = fontPicker.source.options[0];
    fontPicker.source.replaceChildren(defaultOption, ...installedFonts.map(name => new Option(name, name)));
    fontListLoaded = true;
    fontListFailed = false;
  } catch {
    fontListFailed = true;
  } finally {
    loadingFonts = false;
    renderFont();
  }
}

applyTheme();
systemDark.addEventListener("change", applyTheme);

for (const select of [switchKey, homeKey]) {
  for (let key = 1; key <= 12; key++) select.add(new Option("F" + key, String(key)));
}

function refreshPickers(): void { for (const picker of pickers.values()) picker.refresh(); }

document.addEventListener("contextmenu", (event) => event.preventDefault(), { capture: true });

function setText(id: string, text: string): void {
  const element = get(id);
  if (element.textContent !== text) element.textContent = text;
}
function show(id: string, visible: boolean): void { get(id).hidden = !visible; }

function renderMessage(): void {
  const problem = snapshot?.error;
  const notice = snapshot?.sharing.clipboard_notice;
  const clipboardMessage = snapshot?.sharing.clipboard_too_large
    ? "文字超过 256 KiB，未同步。" : "暂时无法访问系统剪贴板。";
  const message = localError || (problem ? problemMessages[problem] || "操作暂时无法完成，请重试。" : notice ? clipboardMessage : "");
  if (!message) dismissedMessage = "";
  displayedMessage = localError ? "local:" + localError
    : problem ? "runtime:" + problem + ":" + snapshot?.error_revision
    : notice ? "clipboard:" + notice + ":" + clipboardMessage : "";
  setText("message-text", t(message));
  show("message", message !== "" && displayedMessage !== dismissedMessage);
  show("message-logs", page !== "logs");
}

let shellImportRevision = 0;
async function refresh(): Promise<void> {
  if (refreshing || busy > 0) return;
  refreshing = true;
  try {
    snapshot = await invoke<Snapshot>("snapshot");
    const imported = snapshot.shell_import;
    if (imported && imported[0] !== shellImportRevision) {
      shellImportRevision = imported[0];
      localError = imported[1] ?? "";
      dismissedMessage = "";
      draftOpen = true;
      navigate("transfer");
    }
    render(snapshot);
    if (page === "logs") await refreshLogs();
  } catch {
    localError = "暂时无法读取应用状态。请重试或重新打开程序。";
    renderMessage();
  } finally {
    refreshing = false;
  }
}

type Confirmation = { title: string; detail: string; accept: string; destructive?: boolean };

function confirmAction(copy: Confirmation): Promise<boolean> {
  setText("interrupt-title", t(copy.title));
  setText("interrupt-detail", t(copy.detail));
  setText("interrupt-accept", t(copy.accept));
  get("interrupt-accept").classList.toggle("destructive", copy.destructive === true);
  interruptDialog.showModal();
  return new Promise((resolve) => {
    const listeners = new AbortController();
    const finish = (accepted: boolean) => {
      listeners.abort();
      interruptDialog.close(accepted ? "accept" : "cancel");
      resolve(accepted);
    };
    interruptDialog.addEventListener("submit", (event) => {
      event.preventDefault();
      finish((event.submitter as HTMLButtonElement | null)?.value === "accept");
    }, { signal: listeners.signal });
    interruptDialog.addEventListener("cancel", (event) => {
      event.preventDefault();
      finish(false);
    }, { signal: listeners.signal });
  });
}

function activeSession(state: Snapshot): boolean {
  return state.connected || state.pairing_open || !!state.pairing;
}

async function guardedAction(prepare: (state: Snapshot) => {
  command: string; args?: Record<string, unknown>; confirmation?: Confirmation;
} | undefined): Promise<boolean> {
  if (guarding || busy > 0) return false;
  guarding = true;
  try {
    const current = await invoke<Snapshot>("snapshot");
    const next = prepare(current);
    if (next && (!next.confirmation || await confirmAction(next.confirmation))) {
      return await action(next.command, next.args);
    }
    return false;
  } catch {
    localError = "暂时无法读取当前连接状态。请稍后重试。";
    renderMessage();
    return false;
  } finally {
    guarding = false;
  }
}

async function action<T = void>(command: string, args?: Record<string, unknown>, onSuccess?: (result: T) => void): Promise<boolean> {
  busy++;
  localError = "";
  if (dismissedMessage.startsWith("local:")) dismissedMessage = "";
  try {
    const result = await invoke<T>(command, args);
    onSuccess?.(result);
    return true;
  } catch (error) {
    localError = typeof error === "string" ? error : "操作暂时无法完成，请稍后重试。";
    return false;
  } finally {
    busy--;
    renderMessage();
    await refresh();
  }
}

const transferMessages: Record<Exclude<TransferStatus, "offered" | "transferring">, string> = {
  waiting: "等待对方确认",
  complete: "文件传输完成",
  rejected: "接收请求已拒绝",
  cancelled: "文件传输已取消",
  expired: "文件接收请求已过期",
  failed: "文件传输失败，已完成的文件仍保留。",
};

function sizeLabel(bytes: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
  let index = 0;
  while (bytes >= 1024 && index < units.length - 1) {
    bytes /= 1024;
    index++;
  }
  return new Intl.NumberFormat(document.documentElement.lang, { maximumFractionDigits: index ? 2 : 0 })
    .format(bytes) + " " + units[index];
}

function fileCountLabel(count: number): string {
  return t(count === 1 ? "1 个文件" : "{count} 个文件").replace("{count}", String(count));
}

function folderLabel(count: number): string {
  return t("文件夹") + " · " + fileCountLabel(count);
}

const draftThumbnails = new Map<number, Promise<string | null>>();

function draftFilePreview(file: DraftFile): HTMLSpanElement {
  const preview = document.createElement("span");
  preview.className = "draft-file-preview";
  preview.setAttribute("aria-hidden", "true");
  const icon = document.createElement("img");
  icon.alt = "";
  icon.draggable = false;
  const isFolder = file.folder_file_count != null;
  const isImage = !isFolder && /\.(?:avif|bmp|dib|gif|hei[cf]|ico|jpe?g|jfif|jxr|png|svg|tiff?|webp|wdp)$/i.test(file.name);
  const isText = /\.(?:txt|md|log|csv|tsv|rtf)$/i.test(file.name);
  icon.src = isFolder ? draftFolderIcon : isImage ? draftImageIcon : isText ? draftTextIcon : draftFileIcon;
  preview.append(icon);
  if (!isImage) return preview;

  let thumbnail = draftThumbnails.get(file.id);
  if (!thumbnail) {
    thumbnail = invoke<string | null>("draft_image_thumbnail", { id: file.id }).catch(() => null);
    draftThumbnails.set(file.id, thumbnail);
  }
  void thumbnail.then((url) => {
    if (!url || !preview.isConnected) return;
    const image = document.createElement("img");
    image.className = "draft-file-thumbnail";
    image.alt = "";
    image.draggable = false;
    image.onload = () => icon.replaceWith(image);
    image.src = url;
  });
  return preview;
}

function renderDraft(files: DraftFile[]): void {
  const key = JSON.stringify([preferences.language, files]);
  if (draftRenderKey !== key) {
    draftRenderKey = key;
    const ids = new Set(files.map((file) => file.id));
    for (const id of editedNames.keys()) if (!ids.has(id)) editedNames.delete(id);
    for (const id of draftThumbnails.keys()) if (!ids.has(id)) draftThumbnails.delete(id);
    const rows = files.map((file) => {
      const row = document.createElement("li");
      const label = document.createElement("label");
      const name = document.createElement("input");
      name.type = "text";
      name.autocomplete = "off";
      name.spellcheck = false;
      name.maxLength = 255;
      name.setAttribute("aria-label", t("发送名称：{name}").replace("{name}", () => file.name));
      name.value = editedNames.get(file.id) ?? file.name;
      name.addEventListener("input", () => { editedNames.set(file.id, name.value); });
      const details = document.createElement("small");
      details.className = "draft-file-metadata";
      details.id = "draft-file-details-" + file.id;
      details.textContent = (file.folder_file_count == null ? file.name : folderLabel(file.folder_file_count))
        + " · " + sizeLabel(file.size);
      name.setAttribute("aria-describedby", details.id);
      label.append(name);
      const remove = document.createElement("button");
      remove.type = "button";
      remove.className = "text-button";
      remove.textContent = t("移除");
      remove.setAttribute("aria-label", t("移除：{name}").replace("{name}", () => file.name));
      remove.addEventListener("click", async () => {
        await runDraftAction("remove_draft_file", { id: file.id });
        if (page === "transfer" && !get("transfer-compose").hidden) {
          addDraftFiles.focus();
        }
      });
      row.append(draftFilePreview(file), label, remove, details);
      return row;
    });
    for (const row of Array.from(sendDraftFiles.children)) if (row !== draftTextFile) row.remove();
    draftTextFile.before(...rows);
  }
  const hasText = draftTextBytes > 0;
  const totalFiles = files.length + Number(hasText);
  addDraftText.disabled = draftBusy;
  get("draft-guidance").classList.toggle("has-items", totalFiles > 0);
  setText("guidance-title", t(elevated ? "使用快速添加准备发送内容" : totalFiles ? "还可以继续拖入更多文件" : "拖放到窗口任意位置即可添加文件"));
  setText("guidance-note", t(totalFiles ? "准备好后，点击「发送」。" : "支持文件、文件夹、文本和剪贴板内容"));
  show("draft-text-file", hasText);
  show("send-draft-files", totalFiles > 0);
  setText("draft-text-file-size", sizeLabel(draftTextBytes));
  if (draftTextDialog.open) renderTextEditor();
  const count = files.some((file) => file.folder_file_count != null)
    ? t(totalFiles === 1 ? "1 项" : "{count} 项").replace("{count}", String(totalFiles))
    : fileCountLabel(totalFiles);
  const totalSize = files.reduce((total, file) => total + file.size, draftTextBytes);
  setText("send-draft-summary", totalFiles ? count + " · " + sizeLabel(totalSize) : t("待发送"));
  for (const control of sendDraftFiles.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input, button")) {
    control.disabled = draftBusy;
  }
}

async function runDraftAction<T = void>(command: string, args: Record<string, unknown>, onSuccess?: (result: T) => void): Promise<void> {
  if (!snapshot || draftBusy) return;
  draftBusy = true;
  renderSharing(snapshot);
  try {
    await action(command, args, onSuccess);
  } finally {
    draftBusy = false;
    if (snapshot) renderSharing(snapshot);
  }
}

function renderTransferHistory(records: Transfer[], canRetry: boolean): void {
  const signature = JSON.stringify([preferences.language, canRetry, records]);
  show("transfer-history", records.length > 0);
  if (signature === historySignature) return;
  historySignature = signature;
  get("transfer-history-list").replaceChildren(...records.map((transfer) => {
    const row = document.createElement("li");
    const details = document.createElement("div");
    const names = document.createElement("strong");
    names.textContent = transfer.names[0] + (transfer.names.length > 1 ? " · " + fileCountLabel(transfer.names.length) : "");
    names.title = transfer.names.join("\n");
    const status = document.createElement("small");
    const phase = transfer.status === "offered" || transfer.status === "transferring"
      ? (transfer.incoming ? "正在接收文件" : "正在发送文件") : transferMessages[transfer.status];
    status.textContent = t(transfer.incoming ? "接收文件" : "发送文件") + " · " + t(phase)
      + " · " + sizeLabel(transfer.bytes) + " / " + sizeLabel(transfer.total);
    details.append(names, status);
    row.append(details);
    if (transfer.retryable) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "secondary";
      button.textContent = t("重试传输");
      button.disabled = !canRetry;
      button.addEventListener("click", () => void runTransferAction("retry_file_transfer", { id: transfer.id }));
      row.append(button);
    }
    return row;
  }));
}

function renderSharing(state: Snapshot): void {
  const { available, folders_supported, clipboard_active: clipboardActive, transfer } = state.sharing;
  const unavailable = !state.connected ? "连接已配对的电脑后可共享。"
    : !state.sharing_supported ? "对方版本不支持剪贴板和文件共享。"
    : "正在连接共享通道…";
  const pending = transfer?.status === "offered" || transfer?.status === "waiting" || transfer?.status === "transferring";
  const history = state.sharing.history ?? [];
  const records = transfer && !pending ? [transfer, ...history] : history;
  for (const record of records) {
    const key = record.id.join(",");
    const text = submittedText.get(key);
    if (text && record.status === "complete") {
      if (text.body === draftTextBody && text.name === draftTextName.value + ".txt") clearTextDraft();
      submittedText.delete(key);
    }
  }
  renderTransferHistory(records, available && !pending && !transferActionPending);
  const preparing = choosingTransferFiles || sharingDrag === "preparing";
  const draftCount = state.send_draft.length + Number(draftTextBytes > 0);
  const tooManyFiles = draftCount > FILE_LIMIT;
  const missingName = draftTextBytes > 0 && !draftTextName.value.trim();
  const unsupportedFolders = available && !folders_supported
    && state.send_draft.some((item) => item.folder_file_count != null);
  addDraftFiles.disabled = draftBusy || preparing;
  addDraftFolders.disabled = draftBusy || preparing;
  addDraftClipboard.disabled = draftBusy || preparing;
  sendDraftButton.disabled = !available || pending || draftBusy || preparing || !draftCount || tooManyFiles || missingName || unsupportedFolders;
  setText("draft-recipient", state.config.peer_alias || state.config.peer?.name || t("尚未配对"));
  renderDraft(state.send_draft);
  const id = transfer?.attempt.join(",") ?? "";
  const offered = transfer?.status === "offered";
  if (!offered || receiveOverride?.id !== id) receiveOverride = null;
  const chosenDirectory = (receiveOverride ? receiveOverride.path : transfer?.status === "offered" ? transfer.destination : null) ?? state.receive_directory;
  const unavailableDirectory = t("默认目录暂不可用，请选择其他目录。");
  setText("receive-directory-path", state.receive_directory || unavailableDirectory);
  setText("offer-receive-directory-path", chosenDirectory || unavailableDirectory);
  get<HTMLButtonElement>("choose-transfer-directory").disabled = choosingReceiveDirectory || transferActionPending;
  const resetTransferDirectory = get<HTMLButtonElement>("reset-transfer-directory");
  resetTransferDirectory.hidden = !receiveOverride?.path && (!transfer?.destination || !!receiveOverride);
  resetTransferDirectory.disabled = choosingReceiveDirectory || transferActionPending;
  for (const button of directoryButtons) {
    button.disabled = choosingReceiveDirectory || transferActionPending;
    if (button.dataset.receiveDirectory === "reset") button.hidden = !state.config.receive_directory;
  }
  setText("transfer-drop-instructions", t(elevated
    ? "正在以管理员身份运行。请使用添加按钮选择文件或文件夹。"
    : "支持拖放到窗口任意位置"));
  const draftStatus = tooManyFiles ? "每批最多 64 项，包括生成的 TXT。"
    : missingName ? "请输入 TXT 文件名。" : !available ? unavailable
    : unsupportedFolders ? "对方版本不支持文件夹传输，请更新两端后重试。"
    : pending ? "请等待当前文件传输结束。"
    : preparing ? "正在准备文件…" : !draftCount ? "添加文件、文件夹或文本。" : "";
  setText("sharing-availability", t(draftStatus));
  show("sharing-availability", !!draftStatus);
  document.body.classList.toggle("sharing-drag-hover", sharingDrag === "hover");
  setText("sharing-drag-title", t(sharingDrag === "preparing" ? "正在准备文件…"
    : "松开鼠标，将文件或文件夹加入待发送列表。"));
  get("sharing-drag-feedback").classList.toggle("sharing-preparing", sharingDrag === "preparing");
  show("sharing-drag-feedback", sharingDrag !== "idle");
  const clipboardStatus = !available ? unavailable : clipboardActive ? ""
    : preferences.clipboard ? "等待对方开启文字剪贴板共享。" : "文字同步已关闭。";
  setText("clipboard-status", t(clipboardStatus));
  show("clipboard-status", !!clipboardStatus);

  const hasTransfer = !!transfer && id !== dismissedTransfer;
  const newTransfer = hasTransfer && renderedTransfer !== id;
  if (newTransfer || (hasTransfer && transfer.incoming && pending)) draftOpen = false;
  const showCompose = draftOpen || !hasTransfer;
  show("transfer-compose", showCompose);
  show("draft-current-actions", hasTransfer);
  show("transfer-details", !showCompose);
  show("transfer-draft-actions", hasTransfer && (!transfer.incoming || !pending));
  if (!transfer || !hasTransfer) {
    if (page === "transfer") renderPageHeading();
    return;
  }
  const { status } = transfer;
  if (newTransfer) {
    renderedTransfer = id;
    receiveSettingsOpen = false;
    setTransferAdvanced(false);
    transferFiles.replaceChildren(...transfer.names.map((name) => {
      const item = document.createElement("li");
      const label = document.createElement("span");
      label.className = "transfer-file-name";
      label.textContent = name;
      item.append(label, document.createElement("span"), document.createElement("span"));
      return item;
    }));
  }
  if (!offered) receiveSettingsOpen = false;
  const peer = state.config.peer_alias || state.config.peer?.name || t("对方设备");
  show("transfer-offer", offered && !receiveSettingsOpen);
  show("transfer-preferences", offered && receiveSettingsOpen);
  show("transfer-offer-actions", offered && !receiveSettingsOpen);
  show("transfer-progress-panel", !offered);
  setText("transfer-sender", peer);
  const fileCount = transfer.names.length;
  const hasFolders = transfer.folder_file_counts?.some((count) => count !== null);
  const offer = t(hasFolders
    ? fileCount === 1 ? "想向你发送 1 个文件夹" : "想向你发送 {count} 项"
    : fileCount === 1 ? "想向你发送 1 个文件" : "想向你发送 {count} 个文件");
  setText("transfer-offer-summary", offer.replace("{count}", String(fileCount)) + " · " + sizeLabel(transfer.total));
  setText("transfer-offer-directory", t("接收目录 ") + (chosenDirectory || unavailableDirectory));
  setText("transfer-destination", transfer.destination ? t("本批保存目录 ") + transfer.destination : "");
  show("transfer-destination", !offered && !!transfer.destination);

  const complete = transfer.status === "complete";
  const progressing = status === "transferring";
  const verifying = progressing && transfer.bytes === transfer.total && transfer.completed_files < transfer.names.length;
  const phase = status === "offered" ? "" : verifying ? "正在校验并保存文件…" : progressing
    ? (transfer.incoming ? "正在接收文件" : "正在发送文件") : transferMessages[status];
  setText("transfer-status", t(phase));
  const remaining = transfer.confirmation_secs_remaining;
  const remainingLabel = remaining == null ? "" : t("剩余 {time}").replace("{time}",
    Math.floor(remaining / 60) + ":" + String(remaining % 60).padStart(2, "0"));
  setText("transfer-offer-time", remainingLabel);
  show("transfer-offer-time", !!remainingLabel && offered);
  setText("transfer-wait-time", remainingLabel);
  show("transfer-wait-time", !!remainingLabel && status === "waiting");
  get("transfer-details").dataset.status = transfer.status;
  const measured = progressing || complete || transfer.bytes > 0 || transfer.completed_files > 0;
  const ratio = complete ? 1 : transfer.total > 0 ? transfer.bytes / transfer.total
    : transfer.completed_files / Math.max(1, transfer.names.length);
  const percent = complete ? 100 : Math.min(99, Math.floor(ratio * 100));
  const count = transfer.completed_files + " / " + transfer.names.length;
  const volume = sizeLabel(transfer.bytes) + " / " + sizeLabel(transfer.total);
  setText("transfer-count-label", t(hasFolders ? "项目" : "文件"));
  setText("transfer-count", count);
  setText("transfer-size", volume);
  setText("transfer-speed", transfer.bytes_per_second > 0
    ? t("{speed}/秒").replace("{speed}", sizeLabel(transfer.bytes_per_second)) : "—");
  const waiting = transfer.status === "waiting";
  transferProgress.hidden = !waiting && !measured;
  transferProgress.classList.toggle("transfer-progress-pending", waiting || verifying);
  transferProgress.classList.toggle("transfer-progress-verifying", verifying);
  if (waiting) transferProgress.removeAttribute("aria-valuenow");
  else transferProgress.setAttribute("aria-valuenow", String(percent));
  transferProgress.setAttribute("aria-valuetext", t(phase) + " · " + volume);
  transferProgressFill.style.setProperty("--transfer-ratio", String(percent / 100));
  setText("transfer-percent", percent + "%");
  show("transfer-percent", measured);

  for (const [index, item] of Array.from(transferFiles.children).entries()) {
    const done = index < transfer.completed_files;
    const current = progressing && index === transfer.completed_files;
    item.classList.toggle("transfer-file-complete", done);
    if (current) item.setAttribute("aria-current", "step");
    else item.removeAttribute("aria-current");
    const folderCount = transfer.folder_file_counts?.[index];
    const size = (folderCount == null ? "" : folderLabel(folderCount) + " · ") + sizeLabel(transfer.sizes[index]);
    const status = done ? t("已完成") : current ? t("正在传输") : pending && !offered ? t("等待中") : "";
    if (item.children[1].textContent !== size) item.children[1].textContent = size;
    if (item.children[2].textContent !== status) item.children[2].textContent = status;
    (item.children[2] as HTMLElement).hidden = !status;
  }
  get<HTMLButtonElement>("transfer-accept").disabled = choosingReceiveDirectory || transferActionPending || !chosenDirectory;
  get<HTMLButtonElement>("transfer-reject").disabled = transferActionPending;
  get<HTMLButtonElement>("transfer-cancel").disabled = transferActionPending;
  show("transfer-cancel", pending && !offered);
  show("transfer-dismiss", !pending);
  show("transfer-retry", transfer.retryable);
  get<HTMLButtonElement>("transfer-retry").disabled = !available || transferActionPending;
  if (newTransfer) {
    navigate("transfer");
    get(offered ? "transfer-sender" : "page-title").focus();
  } else if (page === "transfer") {
    renderPageHeading();
  }
}

function setTransferAdvanced(open: boolean): void {
  const button = get("transfer-advanced");
  button.setAttribute("aria-expanded", String(open));
  setText("transfer-advanced", t(open ? "隐藏详情" : "高级"));
  show("transfer-metrics", open);
}

function renderInputHelper(state: Snapshot): void {
  showFingerprint.disabled = !state.fingerprint;
  if (fingerprintDialog.open) setText("local-input-fingerprint", state.fingerprint || "—");
  const { role, peer } = state.config;
  const authorized = role === "host" ? state.host_input_helper : state.peer_input_helper;
  adminSwitch.checked = authorized;
  adminSwitch.disabled = elevated || inputHelperBusy || role === "unset" || (role === "peer" && !peer);
  setText("pref-admin-hint", t(role === "host"
    ? "让切屏和回到主机的快捷键在本机管理员窗口中响应。本次运行有效。"
    : "由键鼠助手处理管理员窗口，主窗口仍支持拖入文件。"));
  const status = inputHelperBusy ? "请完成本机的 Windows 授权提示…"
    : elevated ? "主窗口正以管理员身份运行。以普通权限重启后即可拖入文件。"
    : role === "host" && authorized ? "主机管理员键鼠助手已就绪。"
    : role === "peer" && authorized && state.elevated_input && !state.input_unavailable ? "管理员键鼠助手已连接。"
    : role === "peer" && authorized ? "已授权，等待获准的主机或键鼠助手连接。"
    : role === "peer" && !peer ? "请在副机完成配对后再授权。"
    : "";
  setText("input-helper-status", t(status));
  show("input-helper-status", status !== "");
  show("restart-standard-actions", elevated);
  get<HTMLButtonElement>("restart-standard").disabled = restartingAdmin;
  show("input-helper-actions", state.peer_input_grant && !state.peer_input_helper);
  get<HTMLButtonElement>("input-helper-remove").disabled = inputHelperBusy;
}

function render(state: Snapshot): void {
  const { config } = state;
  preferences = config.preferences ?? defaultPreferences;
  if (setLanguage(preferences.language)) {
    renderPageHeading();
    setTransferAdvanced(get("transfer-advanced").getAttribute("aria-expanded") === "true");
    renderOutputs();
    const empty = get("discovered").querySelector("p");
    if (empty) empty.textContent = t("未发现副机，可输入副机显示的 IPv4 地址。");
    if (aliasDialog.open && config.peer) setText("alias-original", t("设备原名 ") + config.peer.name);
  }
  applyTheme();
  for (const button of languageButtons) {
    button.setAttribute("aria-pressed", String(button.dataset.language === preferences.language));
  }
  themePicker.value = preferences.theme;
  renderFont();
  zoomPicker.value = String(preferences.zoom);
  fileOfferTimeoutPicker.value = String(preferences.file_offer_timeout_secs ?? defaultPreferences.file_offer_timeout_secs);
  silentStart.checked = preferences.silent_start;
  clipboardSwitch.checked = preferences.clipboard;
  keepSendDraft.checked = preferences.keep_send_draft;
  autoSaveReceived.checked = preferences.auto_save_received;
  renderSharing(state);
  renderInputHelper(state);
  const host = config.role === "host";
  const peer = config.role === "peer";
  setText("machine-name", state.name);
  setText("side-ip", state.address || t("等待局域网地址"));
  get("side-dot").classList.toggle("live", state.connected || state.listening);
  const pill = get("connection-pill");
  pill.classList.toggle("live", state.connected);
  pill.lastElementChild!.textContent = t(state.listener_stopped ? "已停止监听" : state.connected ? "已连接" : state.listening ? "监听中" : "未连接");
  setText("current-mode", t(host ? "在本机听音频和控制副机。" : peer ? "将本机声音和显示器接入主机。" : "选择本机负责的任务。"));
  get("role-host").setAttribute("aria-pressed", String(host));
  get("role-peer").setAttribute("aria-pressed", String(peer));
  show("choose-role", !host && !peer);
  show("host-setup", host && !config.peer);
  show("peer-setup", peer && !config.peer);
  setText("network-name", state.name);
  setText("network-address", state.address || "—");
  const listenStatus = state.listener_stopped ? "已停止监听" : state.listening ? "监听中" : "未监听";
  setText("network-listening", t(peer ? listenStatus : "仅副机监听"));
  show("listener-actions", peer);
  show("stop-listener", !state.listener_stopped);
  setText("start-listener", t(state.listener_stopped ? "开始监听" : "重启监听"));
  if (!networkDraft) {
    const address = config.interface || "";
    if (interfaceIp.value !== address) interfaceIp.value = address;
    fillNetwork(config.network);
  }
  show("paired-row", !!config.peer && (host || peer));
  show("reconnect", host && !!config.peer && !state.connected);
  show("disconnect", host && !!config.peer && state.connected);
  show("paired-status", host && !!config.peer && !state.connected);
  setText("paired-status", t(state.peer_offline ? "已离线" : state.connection_paused ? "已断开" : "已断连"));
  if (config.peer) {
    setText("paired-role", t(host ? "副机 1" : "主机"));
    setText("paired-name", config.peer_alias || config.peer.name);
    setText("paired-address", config.peer_alias ? config.peer.name + " · " + config.peer.address : config.peer.address);
    get("paired-row").querySelector(".status-dot")?.classList.toggle("live", state.connected);
  }
  setText("listen-address", state.address || t("等待本机局域网地址"));
  get<HTMLButtonElement>("allow-pairing").disabled = state.pairing_open || !state.listening;
  setText("allow-pairing", t(state.pairing_open ? "等待主机连接" : "开启配对"));

  sound.checked = !config.muted;
  input.checked = !config.keyboard_paused;
  sound.disabled = !host;
  volume.disabled = !host;
  output.disabled = !host;
  input.disabled = !host;
  if (document.activeElement !== volume) {
    volume.value = String(config.volume);
    setText("volume-value", volume.value + "%");
  }
  if (document.activeElement !== pickers.get("output")!.button) output.value = config.output || "";
  setText("audio-state", t(peer ? (state.audio === "streaming" ? "正在发送本机声音" : state.audio === "retrying" ? "正在恢复音频共享" : "连接后发送本机声音")
    : config.muted ? "远端声音已静音" : state.audio === "streaming" ? "已连接音频流"
    : state.audio === "retrying" ? "正在恢复远端音频。若持续无声，请检查两端的播放设备。" : "等待副机连接"));
  setText("focus", t(state.connected && state.input_unavailable ? "副机暂时无法接收键鼠，请在副机解锁或切回普通窗口。"
    : peer ? (state.connected ? "可接收主机键鼠" : "等待主机连接")
    : config.keyboard_paused ? "键鼠共享已暂停" : state.remote_focus ? "焦点在副机" : "焦点在主机"));
  setText("switch-key", "F" + config.shortcuts.switch);
  setText("home-key", "F" + config.shortcuts.return_home);
  const keys = JSON.stringify(config.shortcuts);
  if (shortcutKey !== keys) {
    shortcutKey = keys;
    switchKey.value = String(config.shortcuts.switch);
    homeKey.value = String(config.shortcuts.return_home);
  }
  switchKey.disabled = !host;
  homeKey.disabled = !host;
  get<HTMLButtonElement>("save-shortcuts").disabled = !host;
  get<HTMLButtonElement>("reset-shortcuts").disabled = !host;
  setText("shortcut-hint", t(host ? "两个操作请选择不同的功能键。" : "请在主机上修改快捷键。"));
  refreshPickers();

  renderMessage();
  const key = JSON.stringify([config.role, state.offset, state.local_desktop, state.remote_desktop,
    state.name, config.peer?.name, config.peer_alias, preferences.language]);
  if (key !== layoutKey && !dragging) {
    layoutKey = key;
    renderLayout();
  }

  if (state.pairing) {
    setText("pair-name", state.pairing.name);
    setText("pair-code", state.pairing.code);
    setText("pair-fingerprint", state.pairing.fingerprint);
    get<HTMLButtonElement>("pair-accept").disabled = state.pairing.confirmed;
    get<HTMLButtonElement>("pair-reject").disabled = state.pairing.confirmed;
    setText("pair-accept", t(state.pairing.confirmed ? "等待对方确认" : "确认一致"));
    if (!dialog.open && !interruptDialog.open && !aliasDialog.open && !draftTextDialog.open && !fingerprintDialog.open) dialog.showModal();
  } else if (dialog.open) dialog.close();
}

async function refreshLogs(): Promise<void> {
  let view: LogView;
  try { view = await invoke<LogView>("get_logs"); }
  catch { setText("logs-empty", t("暂时无法读取运行记录。")); show("logs-empty", true); logsKey = ""; return; }
  const { settings, entries } = view;
  const settingsKey = JSON.stringify(settings);
  if (loggingKey !== settingsKey) {
    loggingKey = settingsKey;
    logLevel.value = settings.level;
    logDirectory.value = settings.directory || "";
  }
  pickers.get("log-level")!.refresh();
  setText("log-default-directory", t("默认目录 ") + view.default_directory);
  setText("log-effective-directory", view.effective_directory ? t("当前保存到 ") + view.effective_directory : "");
  show("log-effective-directory", !!view.effective_directory && view.effective_directory !== view.default_directory);
  logPickerDirectory = view.effective_directory || view.default_directory;
  setText("log-storage-warning", t(view.storage_warning || ""));
  show("log-storage-warning", !!view.storage_warning);
  const key = JSON.stringify([preferences.language, entries]);
  if (key === logsKey) return;
  logsKey = key;
  setText("logs-empty", t("暂无运行记录。"));
  show("logs-empty", entries.length === 0);
  show("log-viewport", entries.length > 0);
  const clock = new Intl.DateTimeFormat(document.documentElement.lang, { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
  const rows = entries.map((entry) => {
    const row = document.createElement("li");
    const timestamp = document.createElement("time");
    const time = new Date(entry.time_ms);
    timestamp.dateTime = time.toISOString();
    timestamp.textContent = clock.format(time);
    const level = document.createElement("span");
    level.className = "log-level " + entry.level;
    level.textContent = t(levelLabels[entry.level]);
    const message = document.createElement("span");
    message.textContent = t(entry.message);
    row.append(timestamp, level, message);
    return row;
  });
  get("log-list").replaceChildren(...rows);
}

async function getOutputs(): Promise<void> {
  try {
    const devices = await invoke<AudioDevice[]>("audio_devices");
    const key = JSON.stringify(devices);
    if (key === outputKey) return;
    outputKey = key;
    outputDevices = devices;
    renderOutputs();
  } catch {
    outputKey = "";
  }
}

function renderOutputs(): void {
  const selected = snapshot?.config.output;
  output.replaceChildren(new Option(t("Windows 默认设备"), ""),
    ...outputDevices.map((device) => new Option(device.name, device.id)));
  if (selected) {
    if (!outputDevices.some((device) => device.id === selected)) {
      output.add(new Option(t("已选设备暂不可用"), selected));
    }
    output.value = selected;
  }
  pickers.get("output")!.refresh();
}

function screens(): { local: Monitor[]; remote: Monitor[] } {
  if (!snapshot) return { local: [], remote: [] };
  const local = snapshot.local_desktop.monitors;
  return {
    local: snapshot.config.role === "peer" ? [] : local,
    remote: snapshot.config.role === "peer" ? local : snapshot.remote_desktop.monitors,
  };
}

function renderLayout(offset = snapshot?.offset || { x: 0, y: 0 }, fixed?: View): void {
  const { local, remote } = screens();
  const host = snapshot?.config.role === "host";
  const other = snapshot?.config.role === "peer" ? { x: 0, y: 0 } : offset;
  const rectangles = [...local.map((m) => m.rect), ...remote.map((m) => ({ ...m.rect, x: m.rect.x + other.x, y: m.rect.y + other.y }))];
  show("empty-layout", rectangles.length === 0);
  get<HTMLButtonElement>("reset-layout").disabled = !host || remote.length === 0;
  remoteScreens.tabIndex = host && remote.length > 0 ? 0 : -1;
  if (!host || remote.length === 0 || !snapshot?.config.peer) closeScreenMenu();
  let note = host ? "配对后可编排副机" : snapshot?.config.role === "peer" ? "在主机上调整穿屏位置" : "选择主机后设置";
  if (host && remote.length > 0) {
    note = touches(local, remote, offset) ? "相接的整段外边可穿屏" : "贴靠屏幕边缘以穿屏";
  }
  setText("layout-note", t(note));
  canvas.classList.toggle("read-only", !host);
  if (rectangles.length === 0) {
    localScreens.replaceChildren();
    remoteScreens.replaceChildren();
    return;
  }
  const left = Math.min(...rectangles.map((r) => r.x));
  const top = Math.min(...rectangles.map((r) => r.y));
  const width = Math.max(...rectangles.map((r) => r.x + r.width)) - left;
  const height = Math.max(...rectangles.map((r) => r.y + r.height)) - top;
  const scale = Math.min(Math.max(1, canvas.clientWidth - 42) / width, Math.max(1, canvas.clientHeight - 42) / height, .15);
  view = fixed ?? { scale, x: (canvas.clientWidth - width * scale) / 2 - left * scale,
    y: (canvas.clientHeight - height * scale) / 2 - top * scale };
  draw(localScreens, local, { x: 0, y: 0 }, t("主机 1"), snapshot?.name);
  const ownScreens = snapshot?.config.role === "peer";
  draw(remoteScreens, remote, other, t("副机 1"),
    ownScreens ? snapshot?.name : snapshot?.config.peer?.name,
    ownScreens ? null : snapshot?.config.peer_alias);
}

function draw(group: HTMLElement, monitors: Monitor[], offset: Point, label: string,
  name?: string, alias?: string | null): void {
  if (group.children.length !== monitors.length) {
    group.replaceChildren(...monitors.map(() => {
      const card = document.createElement("div");
      card.className = "screen";
      const device = document.createElement("span");
      device.className = "screen-device";
      const remark = document.createElement("span");
      remark.className = "screen-device";
      card.append(document.createElement("strong"), remark, device, document.createElement("small"));
      return card;
    }));
  }
  monitors.forEach((monitor, index) => {
    const card = group.children[index] as HTMLElement;
    const rect = monitor.rect;
    card.style.left = view.x + (rect.x + offset.x) * view.scale + "px";
    card.style.top = view.y + (rect.y + offset.y) * view.scale + "px";
    const width = rect.width * view.scale;
    const height = rect.height * view.scale;
    card.style.width = width + "px";
    card.style.height = height + "px";
    const heading = monitors.length > 1 ? label + t(" · 屏幕 ") + (index + 1) : label;
    const resolution = rect.width + " × " + rect.height;
    card.children[0].textContent = heading;
    card.children[1].textContent = height >= 56 && alias !== name ? alias || "" : "";
    card.children[2].textContent = name || "";
    card.children[3].textContent = width > 60 && height >= 44 ? resolution : "";
    card.title = [heading + (monitor.primary ? t("（主显示器）") : ""), alias, name, resolution].filter(Boolean).join(" · ");
  });
}

function intervalsOverlap(a: number, length: number, b: number, otherLength: number): number {
  return Math.min(a + length, b + otherLength) - Math.max(a, b);
}

function touches(host: Monitor[], peer: Monitor[], offset: Point): boolean {
  let sharesEdge = false;
  for (const { rect: a } of host) {
    for (const { rect: b } of peer) {
      const x = b.x + offset.x;
      const y = b.y + offset.y;
      const horizontal = intervalsOverlap(a.x, a.width, x, b.width);
      const vertical = intervalsOverlap(a.y, a.height, y, b.height);
      if (horizontal > 0 && vertical > 0) return false;
      if ((horizontal >= 8 && vertical === 0) || (vertical >= 8 && horizontal === 0)) sharesEdge = true;
    }
  }
  return sharesEdge;
}

function snap(proposed: Point): Point {
  const { local, remote } = screens();
  const candidates: Point[] = [];
  for (const { rect: a } of local) {
    for (const { rect: b } of remote) {
      candidates.push(
        { x: a.x + a.width - b.x, y: proposed.y }, { x: a.x - b.width - b.x, y: proposed.y },
        { x: proposed.x, y: a.y + a.height - b.y }, { x: proposed.x, y: a.y - b.height - b.y },
      );
    }
  }
  const distance = (p: Point) => Math.hypot(p.x - proposed.x, p.y - proposed.y);
  return candidates.sort((a, b) => distance(a) - distance(b))
    .find((p) => distance(p) * view.scale <= 12 && touches(local, remote, p)) || proposed;
}

const tabs = document.querySelectorAll<HTMLButtonElement>("[data-section]");

function renderPageHeading(): void {
  let { title, detail } = pages[page];
  detail = t(detail);
  const transfer = snapshot?.sharing.transfer;
  if (page === "transfer" && !draftOpen && transfer && transfer.attempt.join(",") !== dismissedTransfer) {
    if (transfer.status === "offered") {
      title = receiveSettingsOpen ? "接收设置" : "接收文件";
      detail = "";
    } else {
      title = transfer.incoming ? "接收文件" : "发送文件";
      detail = snapshot?.config.peer_alias || snapshot?.config.peer?.name || "";
    }
  }
  setText("page-title", t(title));
  show("transfer-close-settings", page === "transfer" && title === "接收设置");
  setText("page-detail", detail);
  show("page-detail", !!detail);
}

function navigate(next: Page): void {
  closeScreenMenu();
  for (const picker of pickers.values()) picker.close();
  page = next;
  const isTransfer = page === "transfer";
  show("transfer", isTransfer);
  if (isTransfer) get("workspace").dataset.page = page;
  else delete get("workspace").dataset.page;
  const overview = page === "devices";
  show("devices", overview);
  show("device-help", overview);
  show("troubleshooting", page === "troubleshooting");
  show("quick-settings", overview || page === "layout" || page === "controls");
  get("quick-settings").classList.toggle("overview", overview);
  show("layout", overview || page === "layout");
  show("controls", overview || page === "controls");
  show("layout-detail", page === "layout");
  show("controls-detail", page === "controls");
  show("log-settings", page === "logs");
  show("logs", page === "logs");
  show("settings", page === "settings");
  if (page === "settings") void refreshFonts();
  for (const tab of tabs) {
    const active = tab.dataset.section === (page === "troubleshooting" ? "devices" : page);
    tab.classList.toggle("active", active);
    if (active) tab.setAttribute("aria-current", "page");
    else tab.removeAttribute("aria-current");
  }
  renderPageHeading();
  get("workspace").scrollTop = 0;
  renderMessage();
  if (overview || page === "layout") renderLayout();
  if (page === "logs") void refreshLogs();
  if (page === "settings") {
    void refreshStartup();
    void refreshAbout();
  }
}

for (const tab of tabs) {
  tab.addEventListener("click", () => navigate(tab.dataset.section as Page));
}

get("open-troubleshooting").addEventListener("click", () => {
  navigate("troubleshooting");
  get("troubleshooting-back").focus();
});
get("troubleshooting-back").addEventListener("click", () => {
  navigate("devices");
  get("open-troubleshooting").focus();
});

let readingStartup = false;
let readingAbout = false;

async function refreshAbout(): Promise<void> {
  if (readingAbout) return;
  readingAbout = true;
  try {
    const info = await invoke<AppInfo>("get_app_info");
    elevated = info.elevated;
    if (snapshot) {
      renderSharing(snapshot);
      renderInputHelper(snapshot);
    }
    setText("app-version", info.app_version);
    setText("app-platform", info.runtime_platform);
    show("about-error", false);
  } catch {
    show("about-error", true);
  } finally {
    readingAbout = false;
  }
}

showFingerprint.addEventListener("click", () => {
  if (!snapshot?.fingerprint || fingerprintDialog.open) return;
  setText("local-input-fingerprint", snapshot.fingerprint);
  fingerprintDialog.showModal();
});
fingerprintDialog.addEventListener("close", () => {
  setText("local-input-fingerprint", "");
  showFingerprint.focus();
});

async function setAdminControl(role: Role, enabled: boolean): Promise<void> {
  if (inputHelperBusy || !snapshot) return;
  inputHelperBusy = true;
  renderInputHelper(snapshot);
  try {
    await action("configure_input_helper", { role, enabled });
  } finally {
    inputHelperBusy = false;
    if (snapshot) renderInputHelper(snapshot);
    if (!adminSwitch.disabled) adminSwitch.focus();
  }
}

adminSwitch.addEventListener("change", () => {
  if (snapshot) void setAdminControl(snapshot.config.role, adminSwitch.checked);
});

get("input-helper-remove").addEventListener("click", () => {
  void setAdminControl("peer", false);
});

get("restart-standard").addEventListener("click", async () => {
  if (restartingAdmin || !elevated) return;
  restartingAdmin = true;
  if (snapshot) renderInputHelper(snapshot);
  try {
    if (await confirmAction({
      title: "以普通权限重启 yo-desk？",
      detail: "重启会中断连接并清空待发送草稿。",
      accept: "重启",
    })) {
      await action("restart_standard");
    }
  } finally {
    restartingAdmin = false;
    if (snapshot) renderInputHelper(snapshot);
  }
});

async function refreshStartup(): Promise<void> {
  if (readingStartup) return;
  readingStartup = true;
  autoStart.disabled = true;
  try {
    autoStart.checked = await invoke<boolean>("get_startup_enabled");
    autoStart.disabled = false;
  } catch (error) {
    localError = typeof error === "string" ? error : "无法读取开机自启动状态。";
    renderMessage();
  } finally {
    readingStartup = false;
  }
}

async function savePreference(control: HTMLInputElement | HTMLSelectElement | HTMLButtonElement, change: PreferenceChange): Promise<void> {
  const picker = pickers.get(control.id);
  const focused = picker && document.activeElement === picker.button;
  control.disabled = true;
  refreshPickers();
  try {
    await action("set_preference", { change });
  } finally {
    control.disabled = false;
    refreshPickers();
    if (focused && document.activeElement === document.body && picker.button.offsetParent !== null) {
      picker.button.focus({ preventScroll: true });
    }
  }
}

themePicker.source.addEventListener("change", () => {
  void savePreference(themePicker.source, { kind: "theme", value: themePicker.value as Theme });
});
fontPicker.source.addEventListener("change", () => {
  void savePreference(fontPicker.source, { kind: "font", value: fontPicker.value || null });
});
zoomPicker.source.addEventListener("change", () => {
  void savePreference(zoomPicker.source, { kind: "zoom", value: Number(zoomPicker.value) });
});
fileOfferTimeoutPicker.source.addEventListener("change", () => {
  void savePreference(fileOfferTimeoutPicker.source, {
    kind: "file_offer_timeout_secs", value: Number(fileOfferTimeoutPicker.value),
  });
});

for (const button of languageButtons) {
  button.addEventListener("click", async () => {
    const value = button.dataset.language as Language;
    if (preferences.language === value) return;
    for (const item of languageButtons) item.disabled = true;
    try {
      await action("set_preference", { change: { kind: "language", value } });
    } finally {
      for (const item of languageButtons) item.disabled = false;
    }
  });
}
for (const [control, kind] of [
  [clipboardSwitch, "clipboard"],
  [keepSendDraft, "keep_send_draft"],
  [autoSaveReceived, "auto_save_received"],
] as const) {
  control.addEventListener("change", () => {
    void savePreference(control, { kind, value: control.checked });
  });
}

for (const button of directoryButtons) {
  button.addEventListener("click", async () => {
    if (!snapshot || choosingReceiveDirectory) return;
    choosingReceiveDirectory = true;
    renderSharing(snapshot);
    try {
      await action(button.dataset.receiveDirectory === "choose" ? "choose_receive_directory" : "reset_receive_directory");
    } finally {
      choosingReceiveDirectory = false;
      if (snapshot) renderSharing(snapshot);
    }
  });
}

get("choose-transfer-directory").addEventListener("click", async () => {
  const transfer = snapshot?.sharing.transfer;
  if (!snapshot || transfer?.status !== "offered" || choosingReceiveDirectory) return;
  const id = transfer.attempt.join(",");
  const initialDirectory = (receiveOverride ? receiveOverride.path : transfer.destination) ?? snapshot.receive_directory ?? "";
  choosingReceiveDirectory = true;
  renderSharing(snapshot);
  try {
    await action<string | null>("choose_transfer_directory", { initialDirectory }, (path) => {
      const current = snapshot?.sharing.transfer;
      if (path && current?.status === "offered" && current.attempt.join(",") === id) {
        receiveOverride = { id, path };
      }
    });
  } finally {
    choosingReceiveDirectory = false;
    if (snapshot) renderSharing(snapshot);
    if (page === "transfer" && receiveSettingsOpen) get("choose-transfer-directory").focus();
  }
});
get("reset-transfer-directory").addEventListener("click", () => {
  const transfer = snapshot?.sharing.transfer;
  if (!snapshot || transfer?.status !== "offered") return;
  receiveOverride = { id: transfer.attempt.join(","), path: null };
  renderSharing(snapshot);
  get("choose-transfer-directory").focus();
});

for (const [id, open, focus] of [
  ["transfer-open-settings", true, "transfer-close-settings"],
  ["transfer-close-settings", false, "transfer-open-settings"],
] as const) {
  get(id).addEventListener("click", () => {
    if (snapshot?.sharing.transfer?.status !== "offered") return;
    receiveSettingsOpen = open;
    renderSharing(snapshot);
    get(focus).focus();
  });
}

async function runTransferAction(command: string, args: Record<string, unknown>): Promise<void> {
  if (!snapshot || transferActionPending) return;
  transferActionPending = true;
  renderSharing(snapshot);
  try {
    await action(command, args);
  } finally {
    transferActionPending = false;
    if (snapshot) renderSharing(snapshot);
  }
}

for (const [id, accepted] of [["transfer-accept", true], ["transfer-reject", false]] as const) {
  get(id).addEventListener("click", () => {
    const transfer = snapshot?.sharing.transfer;
    if (transfer?.status === "offered") {
      const directoryOverride = !accepted ? null
        : receiveOverride?.id === transfer.attempt.join(",") ? receiveOverride.path : transfer.destination;
      void runTransferAction("decide_file_transfer", { id: transfer.id, accepted, directoryOverride });
    }
  });
}
get("transfer-retry").addEventListener("click", () => {
  const id = snapshot?.sharing.transfer?.id;
  if (id) void runTransferAction("retry_file_transfer", { id });
});
get("transfer-cancel").addEventListener("click", () => {
  const id = snapshot?.sharing.transfer?.id;
  if (id) void runTransferAction("cancel_file_transfer", { id });
});
get("transfer-advanced").addEventListener("click", () => {
  setTransferAdvanced(get("transfer-advanced").getAttribute("aria-expanded") !== "true");
});
get("transfer-dismiss").addEventListener("click", () => {
  if (!snapshot) return;
  dismissedTransfer = snapshot.sharing.transfer?.attempt.join(",") ?? "";
  renderSharing(snapshot);
  if (!addDraftFiles.disabled) addDraftFiles.focus();
  else document.querySelector<HTMLButtonElement>('[data-section="transfer"]')?.focus();
});
async function chooseDraftItems(button: HTMLButtonElement, folders: boolean): Promise<void> {
  if (!snapshot || choosingTransferFiles) return;
  choosingTransferFiles = true;
  renderSharing(snapshot);
  try {
    await action("choose_files_to_send", { folders });
  } finally {
    choosingTransferFiles = false;
    if (snapshot) renderSharing(snapshot);
    if (page === "transfer" && !get("transfer-compose").hidden) button.focus();
  }
}
addDraftFiles.addEventListener("click", () => { void chooseDraftItems(addDraftFiles, false); });
addDraftFolders.addEventListener("click", () => { void chooseDraftItems(addDraftFolders, true); });
get("draft-show-transfer").addEventListener("click", () => {
  if (!snapshot) return;
  draftOpen = false;
  renderSharing(snapshot);
  get("transfer-show-draft").focus();
});
get("transfer-show-draft").addEventListener("click", () => {
  if (!snapshot) return;
  draftOpen = true;
  renderSharing(snapshot);
  get("draft-show-transfer").focus();
});
function renderTextEditor(): void {
  const tooLarge = editorTextBytes > TEXT_FILE_LIMIT;
  setText("draft-text-title", t(draftTextBytes ? "编辑" : "添加文本"));
  setText("draft-text-size", sizeLabel(editorTextBytes) + " / " + sizeLabel(TEXT_FILE_LIMIT));
  show("draft-text-error", tooLarge);
  draftText.setAttribute("aria-invalid", String(tooLarge));
  saveDraftText.disabled = !editorTextBytes || tooLarge;
}

function openTextEditor(trigger: HTMLButtonElement, text = draftTextBody): void {
  if (draftBusy || draftTextDialog.open) return;
  textEditorTrigger = trigger;
  draftText.value = text;
  editorTextBytes = textEncoder.encode(draftText.value).length;
  renderTextEditor();
  draftTextDialog.showModal();
  draftText.focus();
}

function clearTextDraft(): void {
  draftTextBody = "";
  draftTextName.value = draftTextName.defaultValue;
  draftTextBytes = 0;
}

addDraftText.addEventListener("click", () => openTextEditor(addDraftText));
editDraftText.addEventListener("click", () => openTextEditor(editDraftText));
addDraftClipboard.addEventListener("click", async () => {
  if (!snapshot || choosingTransferFiles) return;
  const imported: { text: string | null } = { text: null };
  choosingTransferFiles = true;
  renderSharing(snapshot);
  try {
    await action<string | null>("import_transfer_clipboard", undefined, (text) => { imported.text = text; });
  } finally {
    choosingTransferFiles = false;
    if (snapshot) renderSharing(snapshot);
  }
  if (page === "transfer" && !get("transfer-compose").hidden) {
    if (imported.text !== null) openTextEditor(addDraftClipboard, imported.text);
    else addDraftClipboard.focus();
  }
});
draftText.addEventListener("input", () => {
  editorTextBytes = textEncoder.encode(draftText.value).length;
  renderTextEditor();
});
get("draft-text-form").addEventListener("submit", (event) => {
  event.preventDefault();
  if (saveDraftText.disabled) return;
  draftTextBody = draftText.value;
  draftTextBytes = editorTextBytes;
  if (snapshot) renderSharing(snapshot);
  closeTextEditor();
});
get("draft-text-cancel").addEventListener("click", closeTextEditor);
draftTextDialog.addEventListener("cancel", (event) => {
  event.preventDefault();
  closeTextEditor();
});

function closeTextEditor(): void {
  draftTextDialog.close();
  draftText.value = "";
  if (page === "transfer" && !get("transfer-compose").hidden) {
    const trigger = textEditorTrigger === addDraftClipboard ? addDraftClipboard
      : draftTextBytes ? editDraftText : addDraftText;
    trigger.focus();
  } else {
    get("page-title").focus();
  }
  textEditorTrigger = null;
}
draftTextName.addEventListener("input", () => { if (snapshot) renderSharing(snapshot); });
get("draft-remove-text").addEventListener("click", () => {
  clearTextDraft();
  if (snapshot) renderSharing(snapshot);
  addDraftText.focus();
});
sendDraftButton.addEventListener("click", () => {
  if (!snapshot || sendDraftButton.disabled) return;
  const files = snapshot.send_draft.map(({ id, name }) => ({ id, name: editedNames.get(id) ?? name }));
  const text = draftTextBytes ? { name: draftTextName.value + ".txt", body: draftTextBody } : null;
  void runDraftAction<[number[], boolean]>("send_draft_files", { files, text }, ([id, kept]) => {
    if (text && !kept) {
      submittedText.set(id.join(","), text);
      if (submittedText.size > 13) {
        const oldest = submittedText.keys().next();
        if (!oldest.done) submittedText.delete(oldest.value);
      }
    }
  });
});
void listen("sharing-draft-added", () => {
  draftOpen = true;
  if (snapshot) renderSharing(snapshot);
  navigate("transfer");
  get("page-title").focus();
  void refresh();
}).catch(() => {});
void listen("sharing-update", () => { void refresh(); }).catch(() => {});
void listen<SharingDrag>("sharing-drag", ({ payload }) => {
  sharingDrag = payload;
  if (payload === "preparing") {
    localError = "";
    renderMessage();
  }
  if (snapshot) renderSharing(snapshot);
}).catch(() => {});
void listen<string>("sharing-drop-error", ({ payload }) => {
  localError = payload;
  dismissedMessage = "";
  renderMessage();
}).catch(() => {});

silentStart.addEventListener("change", () => {
  void savePreference(silentStart, { kind: "silent_start", value: silentStart.checked });
});
autoStart.addEventListener("change", async () => {
  if (readingStartup) return;
  readingStartup = true;
  autoStart.disabled = true;
  const enabled = autoStart.checked;
  try {
    if (!await action("set_startup_enabled", { enabled })) autoStart.checked = !enabled;
  } finally {
    autoStart.disabled = false;
    readingStartup = false;
  }
});

get("message-logs").addEventListener("click", () => navigate("logs"));
get("open-repository").addEventListener("click", () => { void action("open_repository"); });
get("message-dismiss").addEventListener("click", () => {
  dismissedMessage = displayedMessage;
  renderMessage();
});

for (const button of document.querySelectorAll<HTMLButtonElement>("[data-role]")) {
  button.addEventListener("click", () => {
    const role = button.dataset.role as Role;
    void guardedAction((state) => role === state.config.role ? undefined : ({
      command: "set_role", args: { role },
      confirmation: activeSession(state) ? {
        title: role === "host" ? "切换到主机？" : "切换到副机？",
        detail: state.connected ? "两台电脑已连接。切换角色将断开连接，并停止当前的音频与键鼠共享。" : "切换角色将结束当前配对。",
        accept: state.connected ? "断开并切换" : "切换角色",
      } : undefined,
    }));
  });
}

get("connect-form").addEventListener("submit", (event) => {
  event.preventDefault();
  void action("connect_to", { address: get<HTMLInputElement>("peer-ip").value.trim() });
});

function updateListener(enabled: boolean): void {
  void guardedAction((state) => state.config.role === "peer" ? ({
    command: "set_listener", args: { enabled },
    confirmation: activeSession(state) ? {
      title: enabled ? "重启监听？" : "停止监听？",
      detail: "当前连接或配对将结束。已保存的配对会保留。",
      accept: enabled ? "重启监听" : "停止监听",
    } : undefined,
  }) : undefined);
}

get("start-listener").addEventListener("click", () => updateListener(true));
get("stop-listener").addEventListener("click", () => updateListener(false));
networkForm.addEventListener("input", () => { networkDraft++; });
get("reset-network").addEventListener("click", () => {
  networkDraft++;
  fillNetwork(defaultNetwork);
});
networkForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const revision = networkDraft;
  const address = interfaceIp.value.trim() || null;
  const settings: NetworkSettings = {
    control_port: networkFields.control_port.valueAsNumber,
    audio_port: networkFields.audio_port.valueAsNumber,
    discovery_port: networkFields.discovery_port.valueAsNumber,
    discovery_timeout_ms: networkFields.discovery_timeout_ms.valueAsNumber,
  };
  if (settings.control_port === settings.audio_port) {
    localError = "配对与控制端口和音频端口必须不同。";
    dismissedMessage = "";
    renderMessage();
    return;
  }
  const saved = await guardedAction((state) => {
    const restartsNetwork = address !== state.config.interface
      || networkKeys.some((key) => key !== "discovery_timeout_ms" && settings[key] !== state.config.network[key]);
    return {
      command: "set_network", args: { address, settings },
      confirmation: restartsNetwork && activeSession(state) ? {
        title: "应用网络设置？", detail: "应用新设置会中断当前连接或配对，并重新启动网络连接。", accept: "中断并应用",
      } : undefined,
    };
  });
  if (saved && networkDraft === revision) {
    networkDraft = 0;
    interfaceIp.value = address ?? "";
    fillNetwork(settings);
  }
});

get("reconnect").addEventListener("click", () => {
  void guardedAction((state) => state.config.role === "host" && state.config.peer && !state.connected ? ({
    command: "connect_to", args: { address: state.config.peer.address },
  }) : undefined);
});
get("disconnect").addEventListener("click", () => {
  void guardedAction((state) => state.config.role === "host" && state.config.peer && state.connected ? ({
    command: "disconnect",
    confirmation: {
      title: "断开设备连接？",
      detail: "将停止两台电脑之间的音频与键鼠共享，并暂停本次运行中的自动重连。之后可点击「重新连接」恢复。",
      accept: "断开连接",
    },
  }) : undefined);
});
get("allow-pairing").addEventListener("click", () => { void action("allow_pairing"); });
function openAliasEditor(): void {
  if (!snapshot?.config.peer) return;
  setText("alias-original", t("设备原名 ") + snapshot.config.peer.name);
  aliasName.value = snapshot.config.peer_alias || "";
  aliasDialog.showModal();
}
get("rename-peer").addEventListener("click", openAliasEditor);
get("alias-cancel").addEventListener("click", () => aliasDialog.close());
get("alias-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const alias = aliasName.value.trim();
  aliasDialog.close();
  await action("set_peer_alias", { alias });
});
get("shortcuts-form").addEventListener("submit", (event) => {
  event.preventDefault();
  if (switchKey.value === homeKey.value) {
    setText("shortcut-hint", t("两个操作需要使用不同的功能键，请重新选择。"));
    return;
  }
  void action("set_shortcuts", { shortcuts: { switch: Number(switchKey.value), return_home: Number(homeKey.value) } });
});
get("reset-shortcuts").addEventListener("click", async () => {
  if (await action("set_shortcuts", { shortcuts: { switch: 11, return_home: 12 } })) {
    switchKey.value = "11";
    homeKey.value = "12";
    refreshPickers();
  }
});
get("logging-form").addEventListener("submit", (event) => {
  event.preventDefault();
  void action("set_logging", { settings: { level: logLevel.value, directory: logDirectory.value.trim() || null } });
});
const chooseLogDirectory = get<HTMLButtonElement>("choose-log-directory");
get("open-log-directory").addEventListener("click", () => {
  void action("open_log_directory");
});
chooseLogDirectory.addEventListener("click", async () => {
  chooseLogDirectory.disabled = true;
  localError = "";
  renderMessage();
  try {
    const directory = await invoke<string | null>("choose_log_directory", {
      initialDirectory: logDirectory.value.trim() || logPickerDirectory,
    });
    if (directory !== null) logDirectory.value = directory;
  } catch (error) {
    localError = typeof error === "string" ? error : "暂时无法打开目录选择窗口。请稍后重试。";
    renderMessage();
  } finally {
    chooseLogDirectory.disabled = false;
    if (page === "logs") chooseLogDirectory.focus();
  }
});
get("reset-log-directory").addEventListener("click", async () => {
  if (await action("set_logging", { settings: { level: logLevel.value, directory: null } })) logDirectory.value = "";
});
get("forget").addEventListener("click", () => {
  void guardedAction((state) => ({
    command: "forget",
    confirmation: {
      title: "解除设备配对？", accept: "解除配对", destructive: true,
      detail: state.connected ? "将同步解除两台电脑的配对，并停止音频与键鼠共享。再次使用时需要重新配对。" : "当前设备未连接，将清除本机配对记录。请在另一台电脑上也解除旧配对，再重新配对。",
    },
  }));
});
get("scan").addEventListener("click", async () => {
  const button = get<HTMLButtonElement>("scan");
  button.disabled = true;
  button.textContent = t("正在查找");
  const results = get("discovered");
  results.replaceChildren();
  try {
    const devices = await invoke<Device[]>("discover");
    for (const device of devices) {
      const entry = document.createElement("button");
      entry.type = "button";
      entry.className = "secondary";
      entry.textContent = device.name + " · " + device.address;
      entry.addEventListener("click", () => { void action("connect_to", { address: device.address }); });
      results.append(entry);
    }
    if (devices.length === 0) {
      const empty = document.createElement("p");
      empty.textContent = t("未发现副机，可输入副机显示的 IPv4 地址。");
      results.append(empty);
    }
  } catch (error) {
    localError = String(error);
    renderMessage();
  } finally {
    button.disabled = false;
    button.textContent = t("查找设备");
  }
});

get("pair-form").addEventListener("submit", (event) => {
  event.preventDefault();
  void action("confirm_pairing", { accepted: true });
});
get("pair-reject").addEventListener("click", () => { void action("confirm_pairing", { accepted: false }); });
dialog.addEventListener("cancel", (event) => {
  event.preventDefault();
  if (!snapshot?.pairing?.confirmed) void action("confirm_pairing", { accepted: false });
});

function audioChanged(): void {
  void action("set_audio", { volume: Number(volume.value), muted: !sound.checked, output: output.value || null });
}
volume.addEventListener("input", () => { setText("volume-value", volume.value + "%"); });
volume.addEventListener("change", audioChanged);
sound.addEventListener("change", audioChanged);
output.addEventListener("change", async () => {
  const device = output.value || null;
  const applied = await guardedAction((state) => device === state.config.output ? undefined : ({
    command: "set_audio", args: { volume: Number(volume.value), muted: !sound.checked, output: device },
    confirmation: state.audio === "streaming" && !state.config.muted ? {
      title: "切换播放设备？", detail: "切换设备时，远端音频会暂时中断。", accept: "切换设备",
    } : undefined,
  }));
  output.value = (applied ? device : snapshot?.config.output) || "";
  pickers.get("output")!.refresh();
});
output.addEventListener("focus", () => { void getOutputs(); });
input.addEventListener("change", () => { void action("pause_input", { paused: !input.checked }); });

function openScreenMenu(x: number, y: number): void {
  if (dragging || snapshot?.config.role !== "host" || !snapshot.config.peer) return;
  screenMenu.hidden = false;
  screenMenu.style.left = Math.max(6, Math.min(x, window.innerWidth - screenMenu.offsetWidth - 6)) + "px";
  screenMenu.style.top = Math.max(6, Math.min(y, window.innerHeight - screenMenu.offsetHeight - 6)) + "px";
  screenRename.focus({ preventScroll: true });
}

function closeScreenMenu(): void {
  screenMenu.hidden = true;
}

remoteScreens.addEventListener("contextmenu", (event) => {
  if (!(event.target instanceof Element) || !event.target.closest(".screen")) return;
  openScreenMenu(event.clientX, event.clientY);
});
screenRename.addEventListener("click", () => {
  closeScreenMenu();
  remoteScreens.focus({ preventScroll: true });
  openAliasEditor();
});
screenMenu.addEventListener("keydown", (event) => {
  if (event.key !== "Escape") return;
  event.preventDefault();
  closeScreenMenu();
  remoteScreens.focus({ preventScroll: true });
});
screenMenu.addEventListener("focusout", (event) => {
  if (!(event.relatedTarget instanceof Node) || !screenMenu.contains(event.relatedTarget)) closeScreenMenu();
});
document.addEventListener("pointerdown", (event) => {
  if (event.target instanceof Node && !screenMenu.contains(event.target)) closeScreenMenu();
});
get("workspace").addEventListener("scroll", closeScreenMenu);
window.addEventListener("resize", closeScreenMenu);

remoteScreens.addEventListener("pointerdown", (event) => {
  if (event.button !== 0 || snapshot?.config.role !== "host" || !(event.target as HTMLElement).closest(".screen")) return;
  event.preventDefault();
  remoteScreens.setPointerCapture(event.pointerId);
  remoteScreens.classList.add("dragging");
  dragging = {
    pointer: event.pointerId, start: { x: event.clientX, y: event.clientY }, offset: snapshot.offset,
    candidate: snapshot.offset, view,
  };
});
remoteScreens.addEventListener("pointermove", (event) => {
  if (!dragging || event.pointerId !== dragging.pointer) return;
  dragging.candidate = snap({
    x: dragging.offset.x + Math.round((event.clientX - dragging.start.x) / dragging.view.scale),
    y: dragging.offset.y + Math.round((event.clientY - dragging.start.y) / dragging.view.scale),
  });
  renderLayout(dragging.candidate, dragging.view);
});
function finishDrag(event: PointerEvent, save: boolean): void {
  if (!dragging || dragging.pointer !== event.pointerId) return;
  const offset = dragging.candidate;
  dragging = undefined;
  remoteScreens.classList.remove("dragging");
  if (save) {
    renderLayout(offset);
    void action("set_offset", { offset });
  } else renderLayout();
}
remoteScreens.addEventListener("pointerup", (event) => finishDrag(event, true));
remoteScreens.addEventListener("pointercancel", (event) => finishDrag(event, false));
remoteScreens.addEventListener("keydown", (event) => {
  if (snapshot?.config.role !== "host") return;
  if (event.key === "ContextMenu" || (event.shiftKey && event.key === "F10")) {
    const screen = remoteScreens.firstElementChild?.getBoundingClientRect();
    if (!screen) return;
    event.preventDefault();
    openScreenMenu(screen.left + screen.width / 2, screen.top + screen.height / 2);
    return;
  }
  const distance = event.shiftKey ? 1 : Math.max(1, Math.round(14 / view.scale));
  const vectors: Record<string, Point> = {
    ArrowLeft: { x: -distance, y: 0 }, ArrowRight: { x: distance, y: 0 },
    ArrowUp: { x: 0, y: -distance }, ArrowDown: { x: 0, y: distance },
  };
  const vector = vectors[event.key];
  if (!vector) return;
  event.preventDefault();
  const next = { x: snapshot.offset.x + vector.x, y: snapshot.offset.y + vector.y };
  void action("set_offset", { offset: event.shiftKey ? next : snap(next) });
});
get("reset-layout").addEventListener("click", () => { void action("set_offset", { offset: null }); });
new ResizeObserver(() => { if (!dragging) renderLayout(); }).observe(canvas);

void refresh();
void refreshFonts();
void refreshAbout();
void getOutputs();
window.setInterval(() => { void refresh(); }, 500);
window.setInterval(() => { if (snapshot?.config.role === "host") void getOutputs(); }, 3500);
