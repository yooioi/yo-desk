mod audio;
mod host_capture;
mod input;

use std::{
    ffi::c_void,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Arc, OnceLock},
};

use anyhow::Result;
use windows::{
    core::BOOL,
    Win32::{
        Foundation::{HANDLE, LPARAM, POINT, RECT},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
        },
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        },
        System::StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
            DESKTOP_READOBJECTS, UOI_NAME,
        },
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::{
            HiDpi::{
                SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            },
            WindowsAndMessaging::{
                GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, MONITORINFOF_PRIMARY,
            },
        },
    },
};

use super::{AudioDevice, AudioGuard, AudioSink, Capture, Input, InputGuard, Platform};
use crate::{
    audio::Playback,
    routing::{Desktop, Monitor, Point, Rect},
};

pub struct Windows;

impl Windows {
    pub fn is_elevated() -> bool {
        // SECURITY_MANDATORY_HIGH_RID
        own_integrity().is_some_and(|level| level >= 0x3000)
    }

    pub fn host_capture_enabled() -> bool {
        host_capture::enabled()
    }

    pub async fn set_host_capture(owner: usize, enabled: bool) -> Result<()> {
        host_capture::configure(owner, enabled).await
    }

    pub fn serve_host_capture(parent: u32, ticket: &str) -> Result<()> {
        host_capture::serve(parent, ticket)
    }
}

pub(crate) fn process_diagnostics() -> (Option<u32>, Option<u32>, Option<u64>) {
    use windows::Win32::{
        Foundation::FILETIME,
        System::{RemoteDesktop::ProcessIdToSessionId, Threading::GetProcessTimes},
    };
    let mut session = 0;
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default(),
    );
    unsafe {
        let session = ProcessIdToSessionId(std::process::id(), &mut session).ok().map(|()| session);
        let started = GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user)
            .ok()
            .and_then(|()| {
                let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
                ticks.checked_sub(116_444_736_000_000_000).map(|ticks| ticks / 10_000)
            });
        (own_integrity(), session, started)
    }
}

fn own_integrity() -> Option<u32> {
    static OWN_INTEGRITY: OnceLock<Option<u32>> = OnceLock::new();
    *OWN_INTEGRITY.get_or_init(|| integrity_level(unsafe { GetCurrentProcess() }))
}

fn integrity_level(process: HANDLE) -> Option<u32> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let token = OwnedHandle::from_raw_handle(token.0);
        let token = HANDLE(token.as_raw_handle());
        let mut bytes = 0;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut bytes);
        if (bytes as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
            return None;
        }
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )
        .ok()?;
        // The label and its SID both refer to this aligned buffer.
        let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        let last = count.checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last.into()))
    }
}

fn foreground_integrity() -> Option<u32> {
    unsafe {
        let window = GetForegroundWindow();
        if window.0.is_null() {
            return None;
        }
        let mut pid = 0;
        if GetWindowThreadProcessId(window, Some(&mut pid)) == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let process = OwnedHandle::from_raw_handle(process.0);
        integrity_level(HANDLE(process.as_raw_handle()))
    }
}

struct Dpi(DPI_AWARENESS_CONTEXT);

impl Dpi {
    fn physical() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for Dpi {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

unsafe extern "system" fn visit_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO) }.as_bool() {
        let end = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let rect = info.monitorInfo.rcMonitor;
        let monitors = unsafe { &mut *(data.0 as *mut Vec<Monitor>) };
        monitors.push(Monitor {
            id: String::from_utf16_lossy(&info.szDevice[..end]),
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            rect: Rect {
                x: rect.left,
                y: rect.top,
                width: rect.right - rect.left,
                height: rect.bottom - rect.top,
            },
        });
    }
    BOOL(1)
}

impl Platform for Windows {
    fn desktop(&self) -> Desktop {
        let _dpi = Dpi::physical();
        let mut monitors = Vec::<Monitor>::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(visit_monitor),
                LPARAM(&mut monitors as *mut _ as isize),
            );
        }
        monitors.sort_by(|a, b| b.primary.cmp(&a.primary).then(a.id.cmp(&b.id)));
        Desktop { monitors }
    }

    fn interactive(&self) -> bool {
        unsafe {
            let Ok(desk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
            else {
                return false;
            };
            let mut name = [0u16; 128];
            let result = GetUserObjectInformationW(
                HANDLE(desk.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast::<c_void>()),
                size_of::<[u16; 128]>() as u32,
                None,
            );
            let _ = CloseDesktop(desk);
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let is_default = result.is_ok() && String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default");
            crate::input_diagnostics::note(|trace| {
                trace.desktop_state = Some(if result.is_err() {
                    "query_failed"
                } else if is_default {
                    "default"
                } else {
                    "other"
                });
            });
            is_default
        }
    }

    fn hook(&self, callback: Capture) -> Result<Box<dyn InputGuard>> {
        host_capture::install(callback)
    }

    fn input_ready(&self) -> bool {
        self.interactive()
            && own_integrity()
                .zip({
                    let foreground = foreground_integrity();
                    crate::input_diagnostics::note(|trace| trace.foreground_integrity = foreground);
                    foreground
                })
                .is_none_or(|(own, foreground)| own >= foreground)
    }

    fn inject(&self, input: Input, desktop: &Desktop) -> Result<()> {
        input::inject(input, desktop)
    }

    fn position(&self) -> Option<Point> {
        let _dpi = Dpi::physical();
        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point).ok()?;
        }
        Some(Point {
            x: point.x,
            y: point.y,
        })
    }

    fn place(&self, point: Point) -> Result<()> {
        input::place(point)
    }

    fn outputs(&self) -> Result<Vec<AudioDevice>> {
        audio::outputs()
    }

    fn capture(&self, sink: AudioSink) -> Result<Box<dyn AudioGuard>> {
        audio::capture(sink)
    }

    fn play(&self, output: Option<String>, playback: Arc<Playback>) -> Result<Box<dyn AudioGuard>> {
        audio::play(output, playback)
    }
}

pub(crate) fn lan_interfaces() -> Vec<(std::net::Ipv4Addr, u8)> {
    use std::net::Ipv4Addr;
    use windows::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
        NetworkManagement::{
            IpHelper::{
                GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
                GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_ETHERNET_CSMACD,
                IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{IpDadStatePreferred, AF_INET, SOCKADDR_IN},
    };

    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16_384;
    for _ in 0..3 {
        // The adapter chain and its socket addresses reference this aligned allocation.
        let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        let first = storage.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let status = unsafe {
            GetAdaptersAddresses(u32::from(AF_INET.0), flags, None, Some(first), &mut size)
        };
        if status == ERROR_BUFFER_OVERFLOW.0 && size <= 1024 * 1024 {
            continue;
        }
        if status != NO_ERROR.0 {
            return Vec::new();
        }

        let mut networks = Vec::new();
        let mut next = first;
        while let Some(adapter) = unsafe { next.as_ref() } {
            next = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp
                || !matches!(adapter.IfType, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
            {
                continue;
            }
            let mut address = adapter.FirstUnicastAddress;
            while let Some(unicast) = unsafe { address.as_ref() } {
                address = unicast.Next;
                if unicast.DadState != IpDadStatePreferred
                    || !(1..32).contains(&unicast.OnLinkPrefixLength)
                    || unicast.Address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32
                {
                    continue;
                }
                let socket = unsafe { unicast.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref() };
                let Some(socket) = socket.filter(|socket| socket.sin_family == AF_INET) else {
                    continue;
                };
                let ip = Ipv4Addr::from(unsafe { socket.sin_addr.S_un.S_addr }.to_ne_bytes());
                if ip.is_private() || ip.is_link_local() {
                    let rank = (
                        ip.is_link_local(),
                        adapter.FirstGatewayAddress.is_null(),
                        adapter.Ipv4Metric,
                    );
                    networks.push((rank, ip, unicast.OnLinkPrefixLength));
                }
            }
        }
        networks.sort_by_key(|network| network.0);
        return networks
            .into_iter()
            .map(|(_, ip, prefix)| (ip, prefix))
            .collect();
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a Windows desktop with an active default playback device"]
    fn opens_native_audio_and_input_workers() {
        let platform = Windows;
        assert!(!platform.desktop().monitors.is_empty());
        assert!(!platform.outputs().unwrap().is_empty());
        let _hook = platform.hook(Arc::new(|_| false)).unwrap();
        let _capture = platform.capture(Box::new(|_| {})).unwrap();
        let _play = platform.play(None, Arc::new(Playback::default())).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
}
