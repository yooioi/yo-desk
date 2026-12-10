# yo-desk

[English](README.md) | [简体中文](README.zh-CN.md)

Author: **Yooioi**

Hear audio from two computers through one headset and control both with one keyboard and mouse over your local network. Connect the headset and input devices to the host; each computer keeps its own displays.

The current desktop backend targets **Windows 10 and Windows 11 (x64)**, with one host and one secondary PC per pairing. macOS and Linux backends are planned and are not included in this version.

## Interface preview

*Screenshots show the yo-desk interface with sample devices and files.*

### Devices & Pairing

![Devices & Pairing showing a paired laptop, three displays across two PCs, and remote audio controls](docs/screenshots/overview-en.webp)

### File transfer

![File transfer page with a PDF and a folder ready to send](docs/screenshots/file-transfer-en.webp)

### Settings

![Settings page with appearance, startup, and text clipboard options](docs/screenshots/settings-en.webp)

### Dark mode

![Devices & Pairing in dark mode](docs/screenshots/dark-mode-en.webp)

## Contents

- [Interface preview](#interface-preview)
- [Features](#features)
- [Technology](#technology)
- [Requirements](#requirements)
- [Getting started](#getting-started)
- [Everyday use](#everyday-use)
- [Architecture](#architecture)
- [Configuration and data](#configuration-and-data)
- [Commands](#commands)
- [Testing](#testing)
- [Build and distribution](#build-and-distribution)
- [Troubleshooting](#troubleshooting)
- [Reporting issues and licensing](#reporting-issues-and-licensing)

## Features

- Listen to local and secondary-PC audio together, with independent volume and mute for remote audio.
- Choose the host output device or follow the Windows default device.
- Switch input focus through joined display edges or configurable keyboard shortcuts, while audio continues playing.
- Arrange multiple displays as computer groups, preserving each computer's internal display arrangement.
- Discover secondary PCs on the LAN, or connect by IPv4 address; confirm pairing on both computers.
- Reconnect automatically after an unexpected disconnection, or explicitly disconnect while keeping the pairing.
- Sync copied plain text between PCs and send files, folders, text drafts, or clipboard images. Retry interrupted transfers with resume support.
- Add device nicknames while retaining the original device name in the layout.
- Use Chinese or English, system/light/dark themes, and interface scaling from 80% to 150%.
- Control sharing from the system tray; optionally enable startup at sign-in and silent startup.
- Review recent logs and choose the logging level and save folder.

## Technology

| Layer | Implementation |
| --- | --- |
| Desktop shell | Tauri 2 and the system WebView2 Runtime |
| Interface | TypeScript 5.9, Vite 6, HTML and CSS |
| Core | Rust, Tokio and Serde |
| Connections | UDP discovery and separate TCP/TLS 1.3 connections for control, audio, clipboard and file data using rustls |
| Windows integration | `windows` crate, WASAPI, Windows input hooks and `SendInput` |
| Audio stream | 48 kHz, stereo, 16-bit PCM; bounded playback buffer with clock correction |
| Persistence | Local JSON settings, device identity file and JSONL logs |
| Distribution | Windows x64 portable ZIP |

## Requirements

### Running the portable application

- Two PCs running Windows 10 or Windows 11 (x64), with network access to each other.
- Microsoft Edge WebView2 Runtime on both PCs. The ZIP uses the installed runtime and does not bundle it.
- A headset or other playback device connected to the host, and a keyboard and mouse for controlling both PCs.
- A LAN that permits peer-to-peer traffic. Guest Wi-Fi or client isolation can prevent connections.

### Building from source

Use Windows with the Rust MSVC toolchain, Visual C++ Build Tools with the **Desktop development with C++** workload and Windows SDK, Node.js 22 or newer compatible with the lockfile, and npm. WebView2 is also required for running the desktop app. See the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/#windows) for installation details.

Windows 10 22H2 is the original compatibility target, not a version lock. Earlier Windows 10 builds and individual Windows 11 releases have not all been tested. The current DPI path uses [Per-Monitor V2](https://learn.microsoft.com/windows/win32/hidpi/dpi-awareness-context), available from Windows 10 1703; API availability alone does not establish the application's minimum supported build. Use a system with an available WebView2 Runtime.

No database, cloud account or application API credentials are required.

## Getting started

### Use a portable ZIP

1. Extract `yo-desk-win-x64.zip` into a writable folder on each PC and run `yo-desk.exe`. Use the same application version on both PCs.
2. On the PC with your headset, keyboard and mouse, choose **Host**. Choose **Secondary** on the other PC.
3. On the secondary PC, select **Enable Pairing**. On the host, use **Find Devices** or enter the IPv4 address shown on the secondary PC.
4. Compare the pairing code displayed on both PCs and confirm on both. Device fingerprints are available in the pairing dialog.
5. On the host, choose your headset under **Remote Audio → Output Device**. The secondary PC shares its Windows default playback device; local audio remains under Windows control.
6. In **Screen Layout**, drag the secondary display group next to the host group so the desired edges touch. Move the pointer across a joined edge to switch computers.

When Windows asks for network access, allow **yo-desk** on the network profile used by your trusted LAN. Only mark a network Private if you trust it. Cancelling or denying the prompt can create persistent block rules; restarting the app does not remove them. Keep the executable in a stable folder: firewall application rules refer to its full path, and rules for an older executable do not cover a moved or renamed copy. See [Firewall and one-way connection failures](#firewall-and-one-way-connection-failures) if discovery or connection fails.

Default shortcuts:

| Action | Shortcut |
| --- | --- |
| Switch computers | `Ctrl+Alt+F11` |
| Return to host | `Ctrl+Alt+F12` |

### Start a development instance

Clone the repository and open PowerShell in its root directory:

```powershell
git clone https://github.com/yooioi/yo-desk.git
cd yo-desk
rustup target add x86_64-pc-windows-msvc
npm.cmd ci
npm.cmd run desktop -- dev
```

The Tauri development command starts Vite automatically. To preview the frontend alone, run `npm.cmd run dev` and open `http://127.0.0.1:5173`; application commands require the Tauri host, so a browser-only preview cannot perform pairing, audio or input sharing.

## Everyday use

### Displays and input

**Devices & Pairing** includes quick access to display layout, audio and input controls. **Screen Layout** provides the layout canvas and usage guidance. Drag a secondary group, or focus it and use the arrow keys; hold Shift for fine adjustments.

Different display resolutions map crossings proportionally along joined external edges. The displays belonging to each PC retain their system arrangement. Configure the layout on the host.

In **Audio & Input**, choose two different function keys from F1–F12 and select **Save Shortcuts**. The `Ctrl+Alt` modifiers are fixed. To identify a paired PC, use **Edit Nickname**, or right-click its secondary display in the host's canvas.

Input forwarding operates on the regular Windows desktop. Windows can block input to an elevated foreground window, such as administrator PowerShell, or to a locked desktop. When the app detects the restriction or an input error, it returns keyboard and mouse control to the host. On the secondary PC, unlock Windows or switch to a regular window, then cross the edge again. Use the return-to-host shortcut if you need to recover local focus manually.

### Audio

Select the output device actually connected to your headset. **Windows Default Device** follows the host's default output. The remote volume and mute controls affect the secondary stream; adjust host application audio through Windows or the application itself.

The secondary PC can keep playing through its own speakers. Switching input focus does not stop the audio stream. Changing the remote playback device can briefly interrupt remote audio and requires confirmation while it is playing.

### Administrator window control

To control elevated windows on the secondary PC, pair both PCs, then turn on **Settings → System → Administrator window control** on the secondary PC. Approve the Windows prompt locally and compare the displayed host fingerprint with the one under **Settings → System** on the host. Once the helper connects, the approved host can control windows such as Task Manager and an elevated terminal on the secondary PC’s signed-in desktop.

The secondary PC’s authorization is tied to the approved host and persists across sign-ins. Turn off **Administrator window control** to revoke it. If you change the pairing, authorize the new host or use **Revoke authorization** to remove the previous grant.

On the host, turn on **Administrator window control** if the screen-switch and Return to Host shortcuts need to work while a local elevated window has focus. Host authorization lasts until yo-desk exits. On either PC, the setting elevates the input helper and the main window can still receive files and folders dragged from File Explorer.

### Clipboard and file transfer

- **Text clipboard.** While connected, turn on **Settings → Clipboard → Share text clipboard** on both PCs. Newly copied plain text up to 256 KiB is synced in either direction. Paste in the destination app as usual. The setting is off by default. Existing clipboard contents are kept when you enable sharing or reconnect.
- **Transfer.** In **File transfer**, click **Enter text** to type or paste text, then **Save draft**. Use **Choose files** or **Choose folders**, or drop files and folders anywhere in the yo-desk main window. Choose **Edit** to reopen a draft, or remove items before clicking **Send**. Typed text becomes a UTF-8 TXT file named `text.txt` by default. Edit the name in the send list. A batch can contain up to 64 top-level items, including one generated TXT of up to 256 KiB. Files, folders and the generated TXT can share a batch. **Settings → Sending files** can retain the draft after a successful transfer. In **Settings → Sending files → Send request timeout**, choose how long the receiving PC has to accept or decline a new request. The default is 1 minute, with choices of 2, 5, 10 or 30 minutes. Both PCs must support custom timeouts to use them. Older compatible versions use 1 minute. Turn on **Auto-save** under **Settings → Receiving files** to accept transfers from the paired PC automatically. Auto-save is off by default. Files are saved to the chosen folder, which defaults to the yo-desk folder in Windows Downloads. In **Receive settings**, you can choose a folder for that request. Change the default under **Settings → Receiving files**. yo-desk fixes the folder at acceptance and numbers duplicate names. Either PC can cancel the batch, and completed items are kept. **Advanced** shows item counts, byte totals, and average speed.
- **File Explorer.** Start yo-desk once with standard permissions. Right-click files or folders and choose **Send to → yo-desk** (under **Show more options** on Windows 11). This opens the send list for review. After moving the portable app, launch it once from its new location to update the shortcut. Use standard permissions for both Explorer and yo-desk.
- **Paste clipboard.** Click **Paste clipboard** to add a copied image or screenshot as a PNG, open copied text in the draft editor, or add files and folders copied from File Explorer. Click **Send** when the draft is ready.
- **Folders.** Subfolders and empty folders are preserved. A batch supports up to 4,096 nested entries across its folders. A folder appears in the destination after all its files pass verification. Both PCs need a version with folder support. Older versions with sharing support can still transfer individual files.
- **Retry and history.** While yo-desk is running, Transfer History keeps recent batches through reconnects. After a failure, the sender can select **Retry Transfer** for the same batch. When both PCs support resuming and the receive directory is unchanged, yo-desk skips saved items and verifies partial data before continuing. If the peer does not support resuming or the checkpoint is unavailable, retry starts from the beginning. Failed sends keep the send list. Successful sends clear submitted items unless **Keep the send list after sending** is enabled.
- For file drops, start yo-desk normally and enable **Administrator window control** from Settings if needed. If you launched yo-desk as administrator from Windows, use **Settings → System → Restart with standard permissions** before dragging from File Explorer. Automatic clipboard sharing covers plain text. To send an image, add it with **Paste clipboard** and send it as a file.

### Disconnecting, reconnecting and unpairing

| Action | Result |
| --- | --- |
| Close the main window | Hide it in the tray; sharing continues |
| Unexpected loss of connection | Retry with increasing intervals; reconnect when the other PC is available |
| Host selects **Disconnect** | Stop sharing on both PCs and pause automatic reconnection for this run; keep the pairing |
| Host selects **Reconnect** | Resume connection to the paired PC |
| Select **Unpair** while connected | Remove the pairing on both PCs after confirmation |
| Unpair while the other PC is offline | Clear the local pairing; also remove the old pairing on the other PC before pairing again |
| Select **Quit** in the tray | Stop the application and sharing |

The manual-disconnect pause is not saved across application restarts. Paired devices normally reconnect when started again. After 30 seconds without reaching the paired secondary PC, the host labels it **Offline** and keeps retrying. The label reflects reachability from the host and can also appear after a prolonged network outage.

### Appearance and startup

**Settings** offers Chinese/English, system/light/dark themes, and 80%, 90%, 100%, 110%, 125% or 150% scaling. The default is Simplified Chinese, system theme, default font and 100% scaling. Under **Appearance → Font**, choose the default font or a font family installed in Windows. The list refreshes when you open Settings. If a saved font is removed, the application shows a note and uses the default font until the saved font is available again or you choose another one. Startup at sign-in and silent startup are disabled by default and can be enabled independently.

With silent startup enabled, use the tray icon or **Show Main Window** to open the interface. If you move the executable after enabling startup at sign-in, disable and re-enable that setting to update its registered path. Tray menus also provide language, theme, and host sharing controls.

## Architecture

The frontend sends settings commands to Tauri and reads application snapshots. Rust handles discovery, authenticated sessions, audio buffering and input routing; streaming audio and input events do not pass through the WebView.

```text
TypeScript UI → Tauri commands → Rust application core
                                  ├─ TLS control connection ↔ paired PC
                                  ├─ TLS PCM audio connection ↔ paired PC
                                  ├─ TLS sharing and file connections ↔ paired PC
                                  └─ Windows audio, input and display APIs
```

| Path | Responsibility |
| --- | --- |
| `src/service.rs` | Configuration, pairing, session lifecycle and reconnection |
| `src/network.rs`, `src/identity.rs` | Discovery, wire messages, TLS and device identity |
| `src/audio.rs` | Bounded playback buffer, volume and clock correction |
| `src/control.rs`, `src/routing.rs` | Input focus, forwarded keys and display-edge routing |
| `src/sharing.rs`, `src/sharing_windows.rs` | Clipboard synchronization, file transfers and Windows clipboard integration |
| `src/platform/` | Platform interface and Windows implementation |
| `src/diagnostics.rs`, `src/preferences.rs` | Logging and user preferences |
| `src-tauri/` | Desktop commands, startup registration and tray integration |
| `web/`, `index.html`, `tray.html` | Main UI, shared controls, translations and tray UI |
| `scripts/package-portable.ps1` | Windows portable packaging |

After pairing, the control, audio and sharing connections verify the stored device identity. Discovery is a separate LAN mechanism; verify the pairing code rather than relying only on a discovered device name.

## Configuration and data

There is no required `.env` file or application-specific environment-variable setup. Configure the application through its interface.

| Data | Default location |
| --- | --- |
| Settings and pairing | `%LOCALAPPDATA%\local.msv.link\settings.json` |
| Device identity | `%LOCALAPPDATA%\local.msv.link\identity.pk8` |
| Logs | `logs` beside `yo-desk.exe`, or the folder saved in **Logs** |
| Startup registration, when enabled | Current user's Windows `Run` registry entry |

The executable is portable; settings and identity are stored per Windows user and do not move with the ZIP. Keep the identity file private. Do not copy a device's identity to another PC.

**Logs** displays the latest 200 entries in a scrollable list. The default level is Info; Debug, Info, Warn and Error are available. Choose a folder and save the settings to change the destination. **Open Log Folder** opens the active folder in File Explorer. If the custom folder becomes unavailable, yo-desk tries the default folder. Logs are grouped by local date in files such as `yo-desk.2026-11-24.0001.jsonl`. A busy day gets another numbered file when the current one reaches 2 MiB. The log view can also read existing logs from older versions. If no log folder can be written, the UI reports the problem and recent entries remain available in memory during that run.

The secondary PC listens on these ports by default:

| Protocol | Port | Purpose |
| --- | --- | --- |
| TCP | 24860 | Pairing and input/control connection |
| TCP | 24861 | Audio and sharing connections (clipboard and file transfer) |
| UDP | 24862 | Device discovery |

Allow the application through Windows Firewall on your private LAN. **Settings → Network** shows the local IPv4 address and lets you choose the local adapter, change the three ports, and set the discovery timeout from 100 to 10,000 ms (default 700 ms). Save matching ports on both PCs and update the secondary PC’s firewall rules. The two TCP ports must differ. The discovery timeout is local to each PC and does not change the manual connection timeout. **Restore Defaults** fills in the default ports and timeout for review before saving.

On the secondary PC, **Restart Listener** reopens the listeners, and **Stop Listening** suspends discovery and incoming connections until you select **Start Listening**, re-enter the secondary role, or relaunch the app. Restarting or stopping the listener ends any active session or pairing attempt and keeps saved pairings. Manual connection uses the secondary PC's LAN IPv4 address.

## Commands

Run these commands from the repository root:

| Command | Purpose |
| --- | --- |
| `npm.cmd ci` | Install frontend dependencies from the lockfile |
| `npm.cmd run dev` | Start the Vite frontend preview |
| `npm.cmd run desktop -- dev` | Run the desktop app in development mode |
| `npm.cmd run build` | Type-check TypeScript and build frontend assets |
| `cargo test --locked` | Run Rust core tests |
| `cargo clippy --locked --all-targets -- -D warnings` | Check Rust core code with Clippy |
| `npm.cmd run portable` | Build the frontend and Windows release executable, then create the ZIP |

## Testing

Rust tests live alongside their modules and cover audio buffering, routing, preferences, logs, identity checks and simulated session behavior. The root Cargo package is the core library; the Tauri desktop app has a separate manifest at `src-tauri/Cargo.toml`.

```powershell
npm.cmd run build
cargo test --locked
```

A native audio/input smoke test is ignored by default because it requires an active Windows desktop and default audio output. Automated tests do not establish real-world latency or replace checks on two physical PCs.

## Build and distribution

On a Windows build machine with the prerequisites installed:

```powershell
npm.cmd ci
npm.cmd run portable
```

The script builds `x86_64-pc-windows-msvc` with the Tauri `custom-protocol` feature and prints the archive SHA-256. Output is `release/yo-desk-win-x64.zip`, containing:

```text
yo-desk.exe
README.md
README.zh-CN.md
LICENSE
docs/screenshots/
```

Extract and run the same build on both PCs. There is no server to deploy. WebView2 must already be installed on each PC; it is not included in the ZIP. To update, quit the existing application through the tray before replacing its executable. Existing settings remain in the user's application data directory.

## Troubleshooting

Open **Troubleshooting** at the bottom of **Devices & Pairing** for checks you can follow in the app.

| Symptom | What to check |
| --- | --- |
| No devices found | Check LAN connectivity, Windows Firewall and guest-network/client-isolation settings; try the secondary PC's displayed IPv4 address |
| Paired device does not reconnect | Confirm both apps are running and versions match. Select **Reconnect** on the host to retry immediately. |
| No remote sound | Check both PCs are connected, remote audio is enabled, the secondary application uses its default output, and the host selected the correct headset |
| Pointer cannot cross | Enable input sharing, join the correct display edges and check the layout on the host; try the switch shortcut |
| Secondary window ignores input | Unlock that PC and try a regular window. See [Administrator windows and input](#administrator-windows-and-input) if input stops when an elevated window takes focus |
| Logs cannot be saved | Choose a writable folder under **Logs**, save, and check available disk space |
| Closing the window does not stop sharing | Closing hides the window; use **Quit** in the tray to stop the app |
| Window does not appear at startup | Check silent startup and open the main window from the tray |
| Frontend preview shows status errors | Use the Tauri development command for native functionality |
| Windows build cannot find the linker or SDK | Verify the C++ workload, Windows SDK and MSVC Rust toolchain; follow the Tauri prerequisites linked above |

If the log reports a connection timeout, check network reachability and the firewall before resetting pairing. If the connection reaches pairing but the code cannot be confirmed or pairing records disagree, remove stale pairing records on both PCs, enable pairing on the secondary PC, and confirm the new code on both ends. Error banners can be dismissed; technical details remain in the log.

### Firewall and one-way connection failures

The commands below use the default ports. If you changed them, substitute the values from **Settings → Network**.

**Symptoms:** Find Devices shows no secondary PC; manual IPv4 connection times out; swapping host and secondary roles works. Older builds may show “Pairing did not finish” even when the log says the connection timed out. These symptoms suggest a directional network problem, but do not alone prove a firewall fault.

**Common cause:** the secondary PC's Wi-Fi/Ethernet profile is Public, while yo-desk is allowed only on Private and explicitly blocked on Public. Windows gives explicit block rules priority over conflicting allow rules, so adding port exceptions alone does not fix this. Denying or cancelling the first network-access prompt can leave block rules behind. See [Microsoft's firewall rule guidance](https://learn.microsoft.com/windows/security/operating-system-security/network-security/windows-firewall/rules).

1. Keep the intended secondary PC in **Secondary** mode. In PowerShell on that PC, check its active network profile and listening addresses:

   ```powershell
   Get-NetConnectionProfile | Select-Object InterfaceAlias, NetworkCategory
   Get-NetTCPConnection -State Listen -LocalPort 24860,24861 |
     Select-Object LocalAddress, LocalPort, OwningProcess
   ```

   Both TCP ports should listen on the LAN IPv4 address shown by yo-desk. If they do not, check the role, app log and **Network Settings** first. A missing listener is not fixed by a firewall exception.

2. On the host, test the address shown by the secondary PC (replace the example):

   ```powershell
   Test-NetConnection -ComputerName 192.168.1.20 -Port 24860
   ```

   `TcpTestSucceeded: False` despite a correct listener warrants checking inbound filtering on the secondary PC. A successful TCP test does not verify UDP discovery, TLS pairing or audio.

3. On the secondary PC, run `wf.msc` and inspect **Inbound Rules** for the full path of the currently running `yo-desk.exe`. Check each rule's action and profiles against the active LAN profile. Disable conflicting block rules for that executable only. Allow it on the active trusted LAN profile. Leave the firewall enabled. Rules for an older executable path do not apply to the current copy.

   Alternatively, on a trusted LAN, use **administrator PowerShell** below. Enter the actual executable path without surrounding quotes. Review the listed rules, then run the repair block in the same session. It disables only enabled inbound block rules for that exact program and adds program-and-port exceptions restricted to `LocalSubnet` on any profile, including Public. Use this only on a LAN where you intend to share; it is not limited to one paired PC. On managed PCs, ask the administrator if policy prevents changes.

   ```powershell
   $program = (Resolve-Path -LiteralPath (Read-Host 'Full path to yo-desk.exe')).ProviderPath
   if (-not (Test-Path -LiteralPath $program -PathType Leaf) -or
       [IO.Path]::GetFileName($program) -ne 'yo-desk.exe') { throw 'Select yo-desk.exe' }
   $blocks = @(Get-NetFirewallRule -Enabled True -Direction Inbound -Action Block |
     Where-Object { ($_ | Get-NetFirewallApplicationFilter).Program -eq $program })
   $blocks | Format-Table Name, DisplayName, Profile, Action
   ```

   ```powershell
   $blocks | Disable-NetFirewallRule
   New-NetFirewallRule -DisplayName 'yo-desk scoped LAN TCP' -Direction Inbound -Action Allow -Program $program -Protocol TCP -LocalPort 24860,24861 -RemoteAddress LocalSubnet -Profile Any
   New-NetFirewallRule -DisplayName 'yo-desk scoped LAN Discovery' -Direction Inbound -Action Allow -Program $program -Protocol UDP -LocalPort 24862 -RemoteAddress LocalSubnet -Profile Any
   ```

4. Enable pairing on the secondary PC again, then retry discovery and manual connection from the host. Compare and confirm the code on both PCs. If TCP works but discovery does not, check the UDP discovery port, the selected adapter and Wi-Fi broadcast/client-isolation settings. If TCP still fails, check third-party security software, VPN/proxy adapters, router isolation and administrator policy; do not repeatedly reset pairing or add duplicate firewall rules.

The current app does not inspect or repair firewall rules automatically. Include the active LAN profile, listener addresses, TCP test result and relevant rule actions/profiles when reporting this issue; redact personal paths and device details.

### Administrator windows and input

If the secondary PC stops responding to keyboard or mouse input when administrator PowerShell takes focus, switch to a regular window on that PC and cross the screen edge again. Windows restricts input from a process with a lower integrity level, including clicks on the elevated window’s title bar and its minimize, maximize and close buttons. [Microsoft SendInput documentation](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput)

Enable [Administrator window control](#administrator-window-control) on the secondary PC. This authorization is sufficient for the host to control that PC’s elevated windows. Operate the lock screen and UAC secure desktop locally. [Microsoft UAC documentation](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works)

If input stops in a regular window too, use **Return to Host** (`Ctrl+Alt+F12` by default), retry after switching to a regular window on the secondary PC, and save the incident time and logs from both PCs for troubleshooting.

## Reporting issues and licensing

Include the app version from **Settings → About**, Windows version, both PC roles, relevant display/audio setup, reproduction steps and log entries around the incident. Review logs before sharing them because they can contain device names, IP addresses and local paths. Report issues at the [GitHub repository](https://github.com/yooioi/yo-desk).

This project is licensed under the GNU General Public License v3.0 only (**GPL-3.0-only**). See [LICENSE](LICENSE) for the full terms. Dependencies retain their respective licenses.
