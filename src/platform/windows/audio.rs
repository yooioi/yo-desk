use std::{
    ops::ControlFlow,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use windows::{
    core::{GUID, PCWSTR, PWSTR},
    Win32::{
        Foundation::PROPERTYKEY,
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Media::Audio::{
            eMultimedia, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
            IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
            AUDCLNT_STREAMFLAGS_NOPERSIST, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            DEVICE_STATE_ACTIVE, WAVEFORMATEX,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
                CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
};

use crate::{
    audio::{Playback, CHANNELS},
    platform::{AudioDevice, AudioGuard, AudioSink},
};

const PCM: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: 1,
    nChannels: CHANNELS as u16,
    nSamplesPerSec: 48_000,
    nAvgBytesPerSec: 192_000,
    nBlockAlign: 4,
    wBitsPerSample: 16,
    cbSize: 0,
};

struct Com;

impl Com {
    fn init() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self> {
        Ok(Self(unsafe {
            CreateEventW(None, false, false, PCWSTR::null())?
        }))
    }
    fn wait(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 35) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? })
}

fn pwstr(value: PWSTR) -> Result<String> {
    let result = unsafe { value.to_string() };
    unsafe {
        CoTaskMemFree(Some(value.0.cast()));
    }
    Ok(result?)
}

fn endpoint(enumerator: &IMMDeviceEnumerator, selected: Option<&str>) -> Result<IMMDevice> {
    if let Some(selected) = selected {
        let wide: Vec<_> = selected.encode_utf16().chain([0]).collect();
        return Ok(unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr()))? });
    }
    Ok(unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)? })
}

fn id(device: &IMMDevice) -> Result<String> {
    pwstr(unsafe { device.GetId()? })
}

fn friendly(device: &IMMDevice) -> Result<String> {
    const FRIENDLY: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        let mut value = store.GetValue(&FRIENDLY)?;
        let name = PropVariantToStringAlloc(&value);
        let _ = PropVariantClear(&mut value);
        pwstr(name?)
    }
}

pub(super) fn outputs() -> Result<Vec<AudioDevice>> {
    thread::spawn(|| {
        let _com = Com::init()?;
        let enumerator = enumerator()?;
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { devices.GetCount()? };
        let mut result = Vec::new();
        for index in 0..count {
            let device = unsafe { devices.Item(index)? };
            let id = id(&device)?;
            let name = friendly(&device).unwrap_or_else(|_| id.clone());
            result.push(AudioDevice { id, name });
        }
        Ok(result)
    })
    .join()
    .map_err(|_| anyhow!("枚举音频设备失败"))?
}

struct Stream {
    client: IAudioClient,
    event: Event,
    id: String,
}

impl Stream {
    fn open(device: &IMMDevice, capture: bool) -> Result<Self> {
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let event = Event::new()?;
            let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | AUDCLNT_STREAMFLAGS_NOPERSIST;
            if capture {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &PCM, None)?;
            client.SetEventHandle(event.0)?;
            Ok(Self {
                client,
                event,
                id: id(device)?,
            })
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

struct Worker {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}
impl AudioGuard for Worker {}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Device events are bounded. The thread owns its COM interfaces until it observes stop.
        self.join.take();
    }
}

enum Job {
    Capture(AudioSink),
    Play(Option<String>, Arc<Playback>),
}

fn worker(mut job: Job) -> Result<Box<dyn AudioGuard>> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (ready, started) = mpsc::sync_channel(1);
    let join = thread::Builder::new()
        .name("ms-v-wasapi".into())
        .spawn(move || {
            let mut initial = Some(ready);
            let setup =
                Com::init().and_then(|com| enumerator().map(|enumerator| (com, enumerator)));
            let (_com, enumerator) = match setup {
                Ok(setup) => setup,
                Err(error) => {
                    let _ = initial.take().unwrap().send(Err(error));
                    return;
                }
            };
            while !flag.load(Ordering::Relaxed) {
                let result = run(&mut job, &enumerator, &flag, &mut initial);
                if let Some(ready) = initial.take() {
                    let _ = ready.send(result.context("WASAPI 播放设备初始化失败"));
                    return;
                }
                for _ in 0..5 {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(60));
                }
            }
        })?;
    let guard = Worker {
        stop,
        join: Some(join),
    };
    started
        .recv_timeout(Duration::from_millis(800))
        .context("等待音频设备超时")??;
    Ok(Box::new(guard))
}

pub(super) fn capture(sink: AudioSink) -> Result<Box<dyn AudioGuard>> {
    worker(Job::Capture(sink))
}
pub(super) fn play(output: Option<String>, playback: Arc<Playback>) -> Result<Box<dyn AudioGuard>> {
    worker(Job::Play(output, playback))
}

fn run(
    job: &mut Job,
    enumerator: &IMMDeviceEnumerator,
    stop: &AtomicBool,
    ready: &mut Option<mpsc::SyncSender<Result<()>>>,
) -> Result<()> {
    let selected = match job {
        Job::Capture(_) => None,
        Job::Play(output, _) => output.clone(),
    };
    let device = endpoint(enumerator, selected.as_deref())?;
    let stream = Stream::open(&device, matches!(job, Job::Capture(_)))?;
    let mut recheck = Instant::now();
    let mut should_stop = || {
        if stop.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
        if selected.is_none() && recheck.elapsed() >= Duration::from_millis(650) {
            recheck = Instant::now();
            if endpoint(enumerator, None)
                .and_then(|current| id(&current))
                .ok()
                .as_ref()
                != Some(&stream.id)
            {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    };
    unsafe {
        match job {
            Job::Capture(sink) => {
                let client: IAudioCaptureClient = stream.client.GetService()?;
                stream.client.Start()?;
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
                let mut silence = Vec::new();
                while should_stop().is_continue() {
                    stream.event.wait();
                    while client.GetNextPacketSize()? > 0 {
                        let mut data = ptr::null_mut();
                        let mut frames = 0;
                        let mut flags = 0;
                        client.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                        let samples = frames as usize * CHANNELS;
                        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            silence.resize(samples, 0);
                            sink(&silence);
                        } else {
                            sink(std::slice::from_raw_parts(data.cast::<i16>(), samples));
                        }
                        client.ReleaseBuffer(frames)?;
                    }
                }
            }
            Job::Play(_, playback) => {
                let render: IAudioRenderClient = stream.client.GetService()?;
                let desired = stream.client.GetBufferSize()?.min(960);
                let _ = render.GetBuffer(desired)?;
                render.ReleaseBuffer(desired, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
                stream.client.Start()?;
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
                while should_stop().is_continue() {
                    stream.event.wait();
                    let frames = desired.saturating_sub(stream.client.GetCurrentPadding()?);
                    if frames == 0 {
                        continue;
                    }
                    let data = render.GetBuffer(frames)?;
                    if data.is_null() {
                        render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
                        continue;
                    }
                    playback.render(std::slice::from_raw_parts_mut(
                        data.cast::<i16>(),
                        frames as usize * CHANNELS,
                    ));
                    render.ReleaseBuffer(frames, 0)?;
                }
            }
        }
    }
    Ok(())
}
