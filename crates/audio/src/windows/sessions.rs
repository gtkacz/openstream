//! WASAPI session and Win32 process discovery for per-application capture.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;

use brp_proto::constants::AUDIO_SOURCE_LIST_TIMEOUT;
use wasapi::{Device, DeviceEnumerator, Direction, SessionState, initialize_mta};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

use crate::error::AudioError;
use crate::process_tree::{self, CapturePlan, ProcessInfo, ProcessMap, capture_plan};
use crate::selection::{AppKey, AudioSource};

#[derive(Debug)]
struct SessionProcess {
    pid: u32,
    key: AppKey,
    label: String,
}

pub(super) fn list_sources(process_id: u32) -> Result<Vec<AudioSource>, AudioError> {
    let (tx, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("brp-audio-wasapi-list".into())
        .spawn(move || {
            let result = initialize_mta()
                .ok()
                .map_err(|error| AudioError::Windows(format!("CoInitializeEx: {error}")))
                .and_then(|_| {
                    let own_key = current_executable_key()?;
                    let sessions = enumerate_sessions()?;
                    Ok(collapse_sources(
                        sessions
                            .into_iter()
                            .filter(|session| session.pid != process_id && session.key != own_key)
                            .collect(),
                    ))
                });
            let _ = tx.send(result);
        })
        .map_err(|error| {
            AudioError::Windows(format!(
                "failed to spawn the WASAPI listing thread: {error}"
            ))
        })?;

    match rx.recv_timeout(AUDIO_SOURCE_LIST_TIMEOUT) {
        Ok(result) => {
            let _ = thread.join();
            result
        }
        Err(RecvTimeoutError::Timeout) => Err(AudioError::Windows(format!(
            "application enumeration did not finish within {AUDIO_SOURCE_LIST_TIMEOUT:?}"
        ))),
        Err(RecvTimeoutError::Disconnected) => {
            let _ = thread.join();
            Err(AudioError::Windows(
                "WASAPI application enumeration exited before reporting".into(),
            ))
        }
    }
}

/// What to capture for `selected`. Every session counts, OpenStream's own included: another window
/// living under a selected application must hold that application back, even though it is never
/// offered or captured itself.
pub(super) fn selected_roots(
    process_id: u32,
    selected: &BTreeSet<AppKey>,
) -> Result<CapturePlan, AudioError> {
    let own_key = current_executable_key()?;
    let selected: BTreeSet<AppKey> = selected
        .iter()
        .filter(|key| **key != own_key)
        .cloned()
        .collect();
    let sessions: Vec<(u32, AppKey)> = enumerate_sessions()?
        .into_iter()
        .map(|session| (session.pid, session.key))
        .collect();
    let processes = process_snapshot()?;
    Ok(capture_plan(&sessions, process_id, &selected, &processes))
}

/// Whether another OpenStream window has an audio session right now.
pub(super) fn another_window_audible(process_id: u32) -> Result<bool, AudioError> {
    let own_key = current_executable_key()?;
    let sessions: Vec<(u32, AppKey)> = enumerate_sessions()?
        .into_iter()
        .map(|session| (session.pid, session.key))
        .collect();
    Ok(process_tree::another_window_audible(
        &sessions, process_id, &own_key,
    ))
}

fn enumerate_sessions() -> Result<Vec<SessionProcess>, AudioError> {
    let enumerator = DeviceEnumerator::new()
        .map_err(|error| windows_error("create device enumerator", error))?;
    // Session managers are per endpoint. Process loopback can capture an app on any output,
    // including one assigned to it through the Windows volume mixer.
    let outputs = enumerator
        .get_device_collection(&Direction::Render)
        .map_err(|error| windows_error("enumerate active render devices", error))?;
    let count = outputs
        .get_nbr_devices()
        .map_err(|error| windows_error("count active render devices", error))?;
    let mut found = Vec::new();
    let mut scanned_output = false;
    let mut first_error = None;
    for index in 0..count {
        let sessions = outputs
            .get_device_at_index(index)
            .map_err(|error| windows_error("get render device", error))
            .and_then(|device| enumerate_device_sessions(&device));
        match sessions {
            Ok(sessions) => {
                scanned_output = true;
                found.extend(sessions);
            }
            Err(error) => {
                // A device can disappear while opening it. Keep the sessions from other outputs.
                tracing::debug!(index, %error, "could not enumerate sessions on render device");
                first_error.get_or_insert(error);
            }
        }
    }
    if !scanned_output && let Some(error) = first_error {
        return Err(error);
    }
    Ok(found)
}

fn enumerate_device_sessions(device: &Device) -> Result<Vec<SessionProcess>, AudioError> {
    let manager = device
        .get_iaudiosessionmanager()
        .map_err(|error| windows_error("get audio session manager", error))?;
    let sessions = manager
        .get_audiosessionenumerator()
        .map_err(|error| windows_error("enumerate audio sessions", error))?;
    let count = sessions
        .get_count()
        .map_err(|error| windows_error("count audio sessions", error))?;

    let mut found = Vec::new();
    for index in 0..count {
        let control = match sessions.get_session(index) {
            Ok(control) => control,
            Err(error) => {
                tracing::debug!(index, %error, "audio session disappeared during enumeration");
                continue;
            }
        };
        let state = match control.get_state() {
            Ok(state) => state,
            Err(error) => {
                tracing::debug!(index, %error, "could not read audio session state");
                continue;
            }
        };
        if state == SessionState::Expired {
            continue;
        }
        let pid = match control.get_process_id() {
            Ok(pid) if pid != 0 => pid,
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(index, %error, "could not resolve audio session process");
                continue;
            }
        };
        let path = match process_executable(pid) {
            Ok(path) => path,
            Err(error) => {
                tracing::debug!(pid, %error, "audio session process identity is unavailable");
                continue;
            }
        };
        let key = AppKey::new(&path);
        let reported_label = control.get_display_name().unwrap_or_default();
        let label = if reported_label.trim().is_empty() {
            key.as_str().to_string()
        } else {
            reported_label
        };
        found.push(SessionProcess { pid, key, label });
    }
    Ok(found)
}

fn collapse_sources(sessions: Vec<SessionProcess>) -> Vec<AudioSource> {
    let mut sources = BTreeMap::<AppKey, String>::new();
    for session in sessions {
        let fallback = session.key.as_str();
        sources
            .entry(session.key.clone())
            .and_modify(|label| {
                if label == fallback && session.label != fallback {
                    *label = session.label.clone();
                }
            })
            .or_insert(session.label);
    }
    sources
        .into_iter()
        .map(|(key, label)| AudioSource { key, label })
        .collect()
}

fn current_executable_key() -> Result<AppKey, AudioError> {
    let executable = std::env::current_exe()
        .map_err(|error| AudioError::Windows(format!("resolve brp executable: {error}")))?;
    Ok(AppKey::new(&executable.to_string_lossy()))
}

fn process_executable(pid: u32) -> Result<String, AudioError> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(last_windows_error("OpenProcess"));
    }
    let handle = OwnedHandle(handle);
    let mut path = vec![0_u16; 32_768];
    let mut length = path.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, path.as_mut_ptr(), &mut length) };
    if ok == 0 {
        return Err(last_windows_error("QueryFullProcessImageNameW"));
    }
    Ok(String::from_utf16_lossy(&path[..length as usize]))
}

fn process_snapshot() -> Result<ProcessMap, AudioError> {
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(last_windows_error("CreateToolhelp32Snapshot"));
    }
    let handle = OwnedHandle(handle);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(handle.0, &mut entry) } == 0 {
        return Err(last_windows_error("Process32FirstW"));
    }

    let mut processes = ProcessMap::new();
    loop {
        let end = entry
            .szExeFile
            .iter()
            .position(|character| *character == 0)
            .unwrap_or(entry.szExeFile.len());
        let executable = String::from_utf16_lossy(&entry.szExeFile[..end]);
        processes.insert(
            entry.th32ProcessID,
            ProcessInfo {
                parent: entry.th32ParentProcessID,
                key: AppKey::new(&executable),
            },
        );

        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if unsafe { Process32NextW(handle.0, &mut entry) } == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(AudioError::Windows(format!("Process32NextW: {error}")));
        }
    }
    Ok(processes)
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn windows_error(call: &str, error: impl std::fmt::Display) -> AudioError {
    AudioError::Windows(format!("{call}: {error}"))
}

fn last_windows_error(call: &str) -> AudioError {
    AudioError::Windows(format!("{call}: {}", std::io::Error::last_os_error()))
}
