use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

const MAX_ENTRIES: usize = 200;
pub(crate) const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024;
const DAILY_PREFIX: &str = "yo-desk.";
const LEGACY_DAILY_PREFIX: &str = "ms-v-tool.";
const LEGACY_ACTIVE_FILE: &str = "ms-v-tool.jsonl";
const LEGACY_BACKUP_FILE: &str = "ms-v-tool.previous.jsonl";

// Sort by date, then prefer the current prefix within the same day.
type DailyFile = (String, bool, u32, OsString);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogSettings {
    pub level: LogLevel,
    pub directory: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEntry {
    pub time_ms: u64,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Serialize)]
pub struct LogView {
    pub settings: LogSettings,
    pub default_directory: PathBuf,
    pub effective_directory: Option<PathBuf>,
    pub storage_warning: Option<String>,
    pub entries: Vec<LogEntry>,
}

#[derive(Default)]
pub(crate) struct LogStore {
    level: LogLevel,
    directory: PathBuf,
    active: Option<(String, u32)>,
    entries: VecDeque<LogEntry>,
    storage_warning: Option<String>,
}

impl LogStore {
    pub fn start(default: &Path, settings: &LogSettings) -> Self {
        let desired = settings.directory.as_deref().unwrap_or(default);
        match Self::open(desired, settings.level) {
            Ok(store) => store,
            Err(error) => {
                let fallback = (desired != default)
                    .then(|| Self::open(default, settings.level).ok())
                    .flatten();
                let mut store = if let Some(mut store) = fallback {
                    store.storage_warning = Some("自定义日志目录不可用，当前使用默认目录。".into());
                    store
                } else {
                    Self {
                        level: settings.level,
                        storage_warning: Some(
                            "日志目录不可写。当前记录仅在运行期间可查看，请选择一个可写目录。"
                                .into(),
                        ),
                        ..Self::default()
                    }
                };
                store.record(LogLevel::Error, format!("打开日志目录失败：{error}"));
                store
            }
        }
    }

    pub fn open(directory: &Path, level: LogLevel) -> io::Result<Self> {
        if !directory.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "日志目录必须是完整路径",
            ));
        }
        fs::create_dir_all(directory)?;
        let mut store = Self {
            directory: directory.into(),
            level,
            ..Self::default()
        };
        let files = store.daily_files()?;
        let today = log_day(now_ms());
        let segment = daily_segment(&files, &today);
        let _ = store.file(&today, segment)?;
        store.active = Some((today, segment));
        let mut history = Vec::new();
        let recent = files.into_iter().rev().map(|(_, _, _, name)| name);
        for name in recent.chain([LEGACY_ACTIVE_FILE.into(), LEGACY_BACKUP_FILE.into()]) {
            if let Ok(file) = File::open(directory.join(name)) {
                let entries = BufReader::new(file.take(MAX_FILE_SIZE + 16_384))
                    .lines()
                    .map_while(Result::ok)
                    .filter_map(|line| serde_json::from_str(&line).ok())
                    .collect::<Vec<_>>();
                history.extend(entries.into_iter().rev().take(MAX_ENTRIES - history.len()));
                if history.len() == MAX_ENTRIES {
                    break;
                }
            }
        }
        store.entries.extend(history.into_iter().rev());
        Ok(store)
    }

    fn daily_files(&self) -> io::Result<Vec<DailyFile>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some((day, current, segment)) = name.to_str().and_then(parse_daily_name) {
                if entry.file_type()?.is_file() {
                    files.push((day, current, segment, name));
                }
            }
        }
        files.sort_unstable();
        Ok(files)
    }

    fn file(&self, day: &str, segment: u32) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.directory.join(daily_name(day, segment)))
    }

    fn write(&mut self, entry: &LogEntry, day: String) -> io::Result<()> {
        let mut segment = match &self.active {
            Some((current_day, segment)) if current_day == &day => *segment,
            _ => daily_segment(&self.daily_files()?, &day),
        };
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        loop {
            let mut file = self.file(&day, segment)?;
            if file.metadata()?.len().saturating_add(line.len() as u64) <= MAX_FILE_SIZE {
                file.write_all(&line)?;
                self.active = Some((day, segment));
                return Ok(());
            }
            segment = segment
                .checked_add(1)
                .ok_or_else(|| io::Error::other("Too many daily log files"))?;
        }
    }

    fn remember(&mut self, entry: LogEntry) {
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub fn record(&mut self, level: LogLevel, message: impl Into<String>) {
        if level < self.level {
            return;
        }
        let message: String = message.into().chars().take(2048).collect();
        let time_ms = now_ms();
        if level >= LogLevel::Warn
            && self
                .entries
                .iter()
                .rev()
                .take_while(|entry| time_ms.saturating_sub(entry.time_ms) < 15_000)
                .any(|entry| entry.level == level && entry.message == message)
        {
            return;
        }
        let entry = LogEntry {
            time_ms,
            level,
            message,
        };
        if !self.directory.as_os_str().is_empty() && self.write(&entry, log_day(time_ms)).is_err() {
            self.storage_warning = Some("日志无法写入磁盘。请检查目录权限和剩余空间。".into());
        }
        self.remember(entry);
    }

    pub fn view(&self, settings: LogSettings, default_directory: PathBuf) -> LogView {
        LogView {
            settings,
            default_directory,
            effective_directory: (!self.directory.as_os_str().is_empty())
                .then(|| self.directory.clone()),
            storage_warning: self.storage_warning.clone(),
            entries: self.entries.iter().rev().cloned().collect(),
        }
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn daily_name(day: &str, segment: u32) -> String {
    format!("{DAILY_PREFIX}{day}.{segment:04}.jsonl")
}

fn daily_segment(files: &[DailyFile], day: &str) -> u32 {
    files.iter().rev()
        .find(|(date, current, _, _)| date == day && *current)
        .map_or(1, |(_, _, segment, _)| *segment)
}

fn parse_daily_name(name: &str) -> Option<(String, bool, u32)> {
    let current = name.starts_with(DAILY_PREFIX);
    let prefix = if current { DAILY_PREFIX } else { LEGACY_DAILY_PREFIX };
    let (day, segment) = name.strip_prefix(prefix)?.strip_suffix(".jsonl")?.split_once('.')?;
    if day.len() != 10
        || !day.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
        || segment.len() < 4
        || !segment.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let number = segment.parse().ok()?;
    (number > 0 && format!("{number:04}") == segment).then(|| (day.to_owned(), current, number))
}

fn log_day(time_ms: u64) -> String {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{
            FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx,
        };
        let ticks = time_ms
            .saturating_mul(10_000)
            .saturating_add(116_444_736_000_000_000);
        let file_time = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        unsafe {
            if FileTimeToSystemTime(&file_time, &mut utc).is_ok()
                && SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).is_ok()
            {
                return format!("{:04}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay);
            }
        }
    }
    // Gregorian UTC fallback for the non-Windows core and API failures.
    let mut days = time_ms / 86_400_000 + 719_468;
    let era = days / 146_097;
    days %= 146_097;
    let year_of_era = (days - days / 1460 + days / 36_524 - days / 146_096) / 365;
    let day_of_year = days - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let month = (month_index + 2) % 12 + 1;
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_logs_roll_over_and_read_legacy_history() {
        let directory =
            std::env::temp_dir().join(format!("msv-log-days-{}-{}", std::process::id(), now_ms(),));
        let mut store = LogStore::open(&directory, LogLevel::Info).unwrap();
        let entry = |time_ms, message: &str| LogEntry {
            time_ms,
            level: LogLevel::Info,
            message: message.into(),
        };
        let older = entry(1, "legacy");
        fs::write(
            directory.join(LEGACY_BACKUP_FILE),
            serde_json::to_vec(&older).unwrap(),
        )
        .unwrap();
        let day = "2024-02-29";
        let next = "2024-03-01";
        let legacy_daily = directory.join("ms-v-tool.2024-02-29.0099.jsonl");
        let legacy_entry = serde_json::to_vec(&entry(2, "legacy daily")).unwrap();
        fs::write(&legacy_daily, &legacy_entry).unwrap();
        store.write(&entry(2, "first"), day.into()).unwrap();
        OpenOptions::new()
            .write(true)
            .open(directory.join(daily_name(day, 1)))
            .unwrap()
            .set_len(MAX_FILE_SIZE)
            .unwrap();
        store.write(&entry(3, "continuation"), day.into()).unwrap();
        store.write(&entry(4, "new day"), next.into()).unwrap();
        assert!(directory.join("yo-desk.2024-02-29.0001.jsonl").is_file());
        assert_eq!(fs::read(legacy_daily).unwrap(), legacy_entry);
        assert!(directory.join(daily_name(day, 2)).is_file());
        assert!(directory.join(daily_name(next, 1)).is_file());
        let reopened = LogStore::open(&directory, LogLevel::Info).unwrap();
        let messages: Vec<_> = reopened
            .entries
            .iter()
            .map(|entry| entry.message.as_str())
            .collect();
        assert_eq!(messages, ["legacy", "legacy daily", "first", "continuation", "new day"]);
        drop((store, reopened));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn selected_directory_and_level_survive_reopening() {
        let directory = std::env::temp_dir().join(format!(
            "msv-diagnostics-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let settings = LogSettings {
            level: LogLevel::Warn,
            directory: Some(directory.join("custom")),
        };
        let default = directory.join("default");
        let mut store = LogStore::start(&default, &settings);
        store.record(LogLevel::Info, "below the configured threshold");
        store.record(
            LogLevel::Warn,
            "peer closed connection without sending TLS close_notify",
        );
        store.record(LogLevel::Error, "write failed");
        drop(store);

        let settings_view =
            LogStore::start(&default, &settings).view(settings.clone(), default.clone());
        assert_eq!(settings_view.effective_directory, settings.directory);
        assert_eq!(settings_view.entries.len(), 2);
        assert_eq!(settings_view.entries[0].level, LogLevel::Error);
        assert!(settings_view.entries[1]
            .message
            .contains("TLS close_notify"));
        let invalid = LogSettings {
            level: LogLevel::Info,
            directory: Some(PathBuf::from("relative")),
        };
        let fallback = LogStore::start(&default, &invalid).view(invalid, default.clone());
        assert_eq!(fallback.effective_directory, Some(default));
        assert!(fallback.storage_warning.is_some());
        let blocked = directory.join("custom").join(LEGACY_ACTIVE_FILE);
        fs::write(&blocked, b"legacy log").unwrap();
        let memory = LogStore::start(&blocked, &LogSettings::default())
            .view(LogSettings::default(), blocked.clone());
        assert_eq!(memory.default_directory, blocked);
        assert!(memory.effective_directory.is_none());
        assert!(memory.storage_warning.is_some());
        assert_eq!(memory.entries[0].level, LogLevel::Error);
        fs::remove_dir_all(directory).unwrap();
    }
}
